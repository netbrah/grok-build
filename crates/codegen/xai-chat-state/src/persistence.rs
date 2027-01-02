//! Chat persistence trait and mock implementation.
//!
//! The actor owns persistence exclusively (`Box<dyn ChatPersistence>`), so the
//! trait uses `&mut self` — no locks, no atomics, no shared state.
//! The mock uses a channel to report records to the test, keeping everything
//! in the actor / message-passing paradigm.

use std::io;

use tokio::sync::{mpsc, oneshot};
use xai_grok_sampling_types::ConversationItem;

use crate::commands::{StrictAppendAck, StrictAppendError};

/// Abstraction over chat-specific persistence. The actor owns this exclusively via `Box<dyn ChatPersistence>`.
/// Methods take `&mut self` — no interior mutability. The real impl wraps a sender the actor solely owns.
pub trait ChatPersistence: Send + 'static {
    /// Persist a single conversation item (append to chat_history.jsonl).
    fn persist_message(&mut self, item: &ConversationItem);

    /// Persist one working-directory switch generation and report commit status.
    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> oneshot::Receiver<Result<StrictAppendAck, StrictAppendError>>;

    /// Replace the entire chat history (compaction / rewind).
    fn replace_history(&mut self, items: &[ConversationItem]);

    /// Destructive image-strip rewrite: back up on-disk history, then replace it, acking the disk outcome.
    /// A failed backup gates off the rewrite so recoverability never silently evaporates.
    /// Backends without a recoverable store may no-op the backup but must ack the write.
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> oneshot::Receiver<io::Result<()>>;

    /// Flush pending writes to disk.
    fn flush(&mut self);

    fn read_native_history(
        &mut self,
    ) -> oneshot::Receiver<
        Result<
            native::NativeRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
        rx
    }

    fn persist_native_generation_and_ack(
        &mut self,
        _write: native::NativeWrite,
    ) -> oneshot::Receiver<
        Result<
            native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
        rx
    }
    fn persist_native_projection_and_ack(
        &mut self,
        _write: native::NativeProjectionWrite,
    ) -> oneshot::Receiver<
        Result<
            xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (reply, response) = oneshot::channel();
        let _ = reply.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
        response
    }
    /// Commit a prefix rewrite of the ordinary history (n15, RECON=split). With a checkpoint
    /// write this is one native compound: CAS on the authority `write` was built on, the new
    /// checkpoint and after image, the authority rename as the commit point, then
    /// materialization. Without one the chat file is replaced only while no native authority
    /// exists and it still holds `before`. Queued chat writes are flushed first. A backend
    /// without native history refuses, and the caller keeps memory as it is.
    /// kp-wedge item 1 (c_raw): the fingerprint of the raw chat bytes the load read, handed to
    /// the actor once at spawn. `None` when the backend has none (the actor then encodes
    /// `before` canonically, as before).
    fn take_loaded_history_pin(&mut self) -> Option<native::LoadedHistoryPin> {
        None
    }

    /// Whether history rewrites (compaction, prune, repair) go through the acked guarded
    /// replace (`persist_native_rewrite_and_ack`) on the plain path too (n15 split).
    fn acked_history_rewrites(&self) -> bool {
        false
    }

    fn persist_native_rewrite_and_ack(
        &mut self,
        _rewrite: native::NativeHistoryRewrite,
    ) -> oneshot::Receiver<
        Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
        rx
    }

    /// Flush queued chat writes, then read the raw authority record and the chat file under one
    /// lock. Reconcile uses it when memory moved past a pending projection's `before`. A failed
    /// flush (a prior append that never reached the chat file) answers Persistence.
    fn read_native_reconcile(
        &mut self,
    ) -> oneshot::Receiver<
        Result<
            native::NativeReconcileRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
        rx
    }

    fn persist_native_checkpoint_and_ack(
        &mut self,
        write: native::NativeWrite,
        _pending: native::NativePendingProtection,
    ) -> oneshot::Receiver<
        Result<
            native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        self.persist_native_generation_and_ack(write)
    }

    /// Read any durably persisted native content-latch metadata for this session (`Ok(None)` when
    /// absent, e.g. clean or older sessions). Default returns `Ok(None)` for in-memory/mock
    /// persistence implementations without durable latch storage.
    fn read_native_content_latch(
        &mut self,
    ) -> oneshot::Receiver<
        Result<
            Option<native::NativePersistedContentLatch>,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Ok(None));
        rx
    }

    /// Durably persist (`Some`) or remove (`None`) the session's native content-latch metadata.
    /// Default is a no-op ack for backends without durable latch storage.
    fn persist_native_content_latch_and_ack(
        &mut self,
        _latch: Option<native::NativePersistedContentLatch>,
    ) -> oneshot::Receiver<
        Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Ok(()));
        rx
    }
}
/// Host-only native generations; ordinary chat snapshots do not carry this authority.
pub mod native {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};
    use xai_grok_sampling_types::ConversationItem;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    #[derive(Clone)]
    pub struct NativeCheckpoint {
        pub record: NativeSearchHistoryV1,
        pub source: NativeSource,
        pub active: NativeActive,
        pub ledger: NativeLedger,
        pub identity: NativeIdentityExtension,
        pub messages_metadata: NativeMessagesMetadataState,
        pub bytes: Arc<[u8]>,
        pub blobs: BTreeMap<String, Arc<[u8]>>,
        pub blob_kinds: BTreeMap<String, String>,
        pub compound_proof: Option<Arc<ValidatedCompoundProof>>,
        /// The validated `Rewrite` commit that wrote this checkpoint (n15 split): it licenses the
        /// view-link remap a prefix rewrite makes, and nothing else, in `extends`.
        pub rewrite_proof: Option<Arc<NativeCompoundCommit>>,
        pub authority_digest: Option<String>,
        /// kp-wedge (formal's B_anchor): the digest of the legacy head (the
        /// `NativeGenerationAuthority` an ordinary commit publishes) of this non-compound
        /// checkpoint, the CAS anchor of its first compound. Set by the storage at load and by the
        /// actor for its own ordinary commits; a successor or a compound never carries it.
        pub legacy_anchor: Option<String>,
        pub compound_lineage: bool,
    }

    impl std::fmt::Debug for NativeCheckpoint {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("NativeCheckpoint")
                .field("generation", &self.record.generation)
                .field("responses", &self.source.responses.len())
                .field("blocks", &self.source.ordered_blocks.len())
                .finish_non_exhaustive()
        }
    }

    #[derive(Debug, Clone)]
    pub struct NativeRead {
        pub lineage: String,
        pub checkpoint: Option<Arc<NativeCheckpoint>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum NativeAppendAck {
        Applied { generation: u64, digest: String },
        Unchanged,
        Released,
    }

    #[derive(Debug, Clone)]
    pub struct NativeWrite {
        pub previous_generation: u64,
        pub transaction: String,
        pub checkpoint: Arc<NativeCheckpoint>,
    }

    /// kp-port-b cancel transition (add30 A, øp item 1): whether a user cancel
    /// or harness halt writes the LivePending -> AbandonedPending checkpoint
    /// transition when the cancelled turn's bound build was Inactive.
    /// øp, 2026-12-01 14:16 ET: Q1 "flip NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE
    /// to true" and Q2 "stamp load-repaired cancel results in every mode".
    /// `true`: the cancel write (`write_native_cancel`), the integrity-repair
    /// stamp and the load stamp (`ChatState::new`) no longer depend on the
    /// bound requirement.
    pub const NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE: bool = true;

    /// Pending acknowledgement of a cancel-transition write (settled before the next command).
    pub(crate) struct NativeCancelAck {
        pub receiver: tokio::sync::oneshot::Receiver<Result<NativeAppendAck, NativeUnavailable>>,
        pub generation: u64,
        pub digest: String,
        /// The transaction of an ordinary (non-compound) cancel write, to anchor memory's
        /// checkpoint on its legacy head once the write is acknowledged (kp-wedge).
        pub legacy_transaction: Option<String>,
    }

    #[derive(Default)]
    pub(crate) struct NativeActorState {
        /// Requirement of the most recent bound build (read by the cancel transition gate).
        pub last_bound_requirement: Option<NativeHistoryRequirement>,
        /// Ids `ChatState::new` synthesized at load; the only ids the load-time cancel pass reads.
        pub load_repaired: Vec<String>,
        /// Subset of `load_repaired` that `ChatState::new` newly synthesized in memory (not present
        /// on disk at load). Distinguishes load-synthesized results from real tool results persisted
        /// by an Inactive row that continued past a never-landed commit.
        pub load_synthesized_tool_call_ids: std::collections::BTreeSet<String>,
        /// When `ChatState::new` repaired the initial conversation in memory without writing to
        /// disk, this records what `chat_history.jsonl` actually holds (initial items + any later
        /// appends, plus the optional `LoadedHistoryPin`) so a compound rewrite's `before` matches
        /// disk bytes. Cleared on any whole-file write or installed rewrite.
        pub load_disk_baseline: Option<(Vec<ConversationItem>, Option<LoadedHistoryPin>)>,
        /// n17: the `Pending` primary keys found on disk at bootstrap (owner-less by construction:
        /// `leases` is empty then). Only this snapshot is ever rejected; it is never re-scanned.
        pub orphan_primaries: Vec<(String, u64, u64)>,
        /// q2 (v_reloadAfterTimeout): a boot reject write timed out and may still land, so memory
        /// may lag the disk. Set by the pass's failure arm; cleared once a later command has
        /// re-read the disk. While set, reads and captures refuse transiently and the load
        /// cancel is held.
        pub reload_after_reject: bool,
        pub cancel_ack: Vec<NativeCancelAck>,
        #[cfg(test)]
        pub cancel_writes_in_inactive_override: Option<bool>,
        pub lineage: Option<String>,
        pub checkpoint: Option<Arc<NativeCheckpoint>>,
        pub unavailable: Option<NativeUnavailable>,
        /// Monotonic count of transitions into native unavailability (both clearable and
        /// known-bad). Allows owning-turn hold latches to observe that native continuity degraded
        /// during the turn even after round 2's FIFO reload clears `unavailable = None`.
        pub unavailable_epoch: u64,
        /// True only when `unavailable` was set from `None` by a clearable unknown-outcome
        /// failure (`Indeterminate`, see `is_clearable_io_reason`), never by a known-bad reason
        /// (including pre-publish `Persistence`) or post-ack install failure. Decouples disk
        /// reload (which always runs when `reload_after_reject` is set) from clearing
        /// `unavailable` (formal C6).
        pub unavailable_clearable: bool,
        /// Highest checkpoint generation confirmed on disk by this actor. Optimistic cancel writes
        /// (`write_native_cancel`) do not advance this until acknowledged in
        /// `settle_native_cancel_ack`, so monotonicity allows reloading gen N if an optimistic
        /// gen N+1 cancel write never landed.
        pub confirmed_generation: u64,
        pub leases: BTreeMap<u64, NativeActorLease>,
        pub next_lease: u64,
        pub issuer: NativeHistoryAuthorityIssuer,
        pub owner: Option<crate::NativeHistoryOwnerToken>,
        pub owner_target: Option<NativeReplayDomain>,
        pub run_active: Option<Arc<std::sync::atomic::AtomicBool>>,
        pub issued: Option<NativeBoundPreparation>,
        pub history_revision: u64,
        pub install_generation: u64,
        pub binding_generation: u64,
        pub next_run: u64,
        pub loaded: NativeLoadedAuthority,
        pub pending_projection: Option<NativePendingProjection>,
        /// A prefix rewrite computed but not yet committed (n15, RECON=split). Memory keeps its
        /// history until the native compound is acknowledged.
        pub pending_rewrite: Option<NativeRewriteIntent>,
        /// C3 (formal fleet-compaction fix): a compaction/prefix rewrite whose outcome was unknown
        /// after both deadlines. Kept until the FIFO-barriered reload decides whether it landed
        /// (adopt it) or did not (discard it).
        pub timed_out_rewrite: Option<NativeTimedOutRewrite>,
        /// Most recent native-history timeout site recorded by this actor (observability only).
        pub last_timeout_site: Option<&'static str>,
        /// kp-wedge item 1 (c_raw): the raw bytes the load read, as len + digest state. Cleared by
        /// every whole-file write and every installed rewrite; checked against memory's prefix at
        /// use.
        pub loaded_pin: Option<LoadedHistoryPin>,
        /// Committed primary resolutions whose persistence outcome failed or timed out after the
        /// response's ordinary items were pushed into `state.conversation`. Kept until FIFO
        /// settlement confirms whether the commit landed (`Committed`, discard) or did not
        /// (`Rejected`, roll back the uncommitted ordinary slice).
        pub unsettled_primary_commits: Vec<UnsettledPrimaryCommit>,
        /// Count of items appended to the conversation (model output, tool results, user messages).
        /// Bounds the unsettled-primary rollback to items that existed when the entry was built.
        pub append_seq: u64,
        /// Set to `true` when `reconcile_rejected_primary_slices_from_disk` actually settled a
        /// rollback of an uncommitted rejected primary slice. Used by shell spawn bring-up
        /// (`GetBootstrapReconciledConversation`) so resumed sessions only sync from the actor
        /// when bootstrap mutated disk, preserving load-time-only in-memory repairs from
        /// `ChatState::new` on normal resumed sessions.
        pub rejected_primary_slice_reconciled: bool,
        /// Set to `true` when `reconcile_rejected_primary_slices_from_disk` deferred a partly
        /// answered rejected primary slice because a sibling tool call had no `ToolResult` yet.
        /// Cleared once resolved (repaired with a stamped synthetic result and stripped) before
        /// the next `Selected` plan (`bound_build` or `project_native_switch_history`).
        pub deferred_dangling_rejected_slice: bool,
        /// Turn/response cause tracking for `Content`-class native-history latches (and N2
        /// relation-masked `capture_build` latches whose response content was never checked) so
        /// manual `/compact` recovery clears only when every latched response/turn is proven absent
        /// from both the post-compaction conversation and retained native checkpoint sources.
        /// Cleared whenever `unavailable` clears.
        pub content_latch: NativeContentLatchState,
        /// Per-lease snapshot of SHA-256 `history_boundary` digests of `CodexRawInput` items that
        /// were already present in `conversation` BEFORE `begin_native_capture` issued the lease.
        pub lease_prior_codex_digests: BTreeMap<u64, BTreeSet<String>>,
        /// Per-cause `(request, lease, turn)` -> SHA-256 `history_boundary` digests of
        /// `CodexRawInput` items proven to predate that latched turn. Any cause absent from this
        /// map defaults to an empty set (fail closed on any `CodexRawInput`). Cleared whenever
        /// `content_latch` clears or promotes to `Unknown`.
        pub content_latch_prior_codex_digests: BTreeMap<(String, u64, u64), BTreeSet<String>>,
        /// True while the current in-memory content latch has unpersisted changes that must be
        /// flushed durably via `persist_native_content_latch_and_ack`.
        pub persisted_content_latch_dirty: bool,
        /// True when a durable content-latch record is known (or suspected) to exist on disk so
        /// manual recovery removes it before clearing the in-memory latch.
        pub persisted_content_latch_present: bool,
    }

    pub const NATIVE_CONTENT_LATCH_SCHEMA_VERSION: u32 = 1;

    /// Concrete response/turn cause recorded when a `Content`-class (or N2 unchecked-response)
    /// native-history latch is raised. Metadata only: ids and SHA-256 digests.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct NativeContentLatchCause {
        /// Producing request id of the latched capture lease (`lease.request()`).
        pub request: String,
        /// Ordinal of the latched capture lease (`lease.ordinal()`).
        pub lease: u64,
        /// Turn number of the latched capture lease (`lease.turn()`).
        pub turn: u64,
        /// Per-item digests (`history_boundary(&[item]).digest`) of the latched response's
        /// ordinary `ConversationItem`s (`attempt.view_digests`). Must be non-empty to prove
        /// absence from the post-compaction conversation image.
        pub item_digests: std::collections::BTreeSet<String>,
        /// Any tool or discovery call ids observed in the latched attempt's blocks.
        pub call_ids: std::collections::BTreeSet<String>,
    }

    /// Monotonic latch-cause state for `Content`-class (and N2 unchecked-response) native-history
    /// failures (`None` < `Causes` < `Unknown`).
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub enum NativeContentLatchState {
        /// No content-checked latch cause has been recorded since the last clear.
        #[default]
        None,
        /// One or more latches were raised with concrete turn/response causes.
        /// Manual `/compact` recovery may clear only when every recorded cause is proven absent
        /// from the post-compaction conversation and from all retained native checkpoint sources.
        Causes(Vec<NativeContentLatchCause>),
        /// At least one latch was raised without a provably removable turn/response cause (e.g.,
        /// `Capacity`, `UnsupportedVersion`, direct latch with no cause, empty response item
        /// digests, or in-place mutation). Manual `/compact` recovery must fail closed.
        Unknown,
        /// Persisted wire-only form for a clearable `Indeterminate` latch carrying concrete
        /// unchecked-response causes (G3-L2). Never stored in `NativeActorState.content_latch`
        /// (which restores `Causes` with `unavailable_clearable = true` only when the persisted
        /// reason is `Indeterminate` and no known-bad state is already active).
        ClearableCauses(Vec<NativeContentLatchCause>),
        /// Persisted wire-only form for a clearable `Indeterminate` latch whose unchecked-response
        /// cause could not be built (G3-L2). Never stored in `NativeActorState.content_latch`
        /// (which restores `Unknown` with `unavailable_clearable = true` only when the persisted
        /// reason is `Indeterminate` and no known-bad state is already active).
        ClearableUnknown,
    }

    /// Persisted pre-latch `CodexRawInput` digest witness for one cause `(request, lease, turn)`.
    /// Metadata only: ids and SHA-256 hex digests.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct NativePersistedPriorCodexDigests {
        pub request: String,
        pub lease: u64,
        pub turn: u64,
        pub digests: std::collections::BTreeSet<String>,
    }

    /// Durable sidecar record for N1: ensures content latches (and N2 relation-masked unchecked
    /// response latches) survive process restart and in-process reload. Metadata only: schema
    /// version, lineage id, reason enum name, cause digests/call ids, and prior `CodexRawInput`
    /// digests.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct NativePersistedContentLatch {
        pub schema_version: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lineage: Option<String>,
        pub reason: NativeUnavailable,
        pub state: NativeContentLatchState,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub prior_codex_digests: Vec<NativePersistedPriorCodexDigests>,
    }

    /// Result of settling a `Committed` primary resolution behind the FIFO barrier.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NativePrimaryCommitSettlement {
        /// The primary commit landed on disk and is installed in memory (`primary_resolution == "Committed"`).
        Committed,
        /// No primary was expected or created for this response (clean non-Discovery response).
        NoPrimary,
        /// The primary commit did NOT land (`primary_resolution == "Rejected"` or absent), and any
        /// pushed uncommitted response items have been reconciled out of conversation history.
        NotCommitted,
    }

    /// Metadata for a `Rejected` primary record reconstructed purely from disk checkpoint state,
    /// used at boot and reload to verify and roll back an uncommitted ordinary response slice.
    #[derive(Debug, Clone)]
    pub(crate) struct RejectedPrimarySliceCandidate {
        pub request: String,
        pub lease: u64,
        pub history_start: u64,
        pub ordinary_items: u64,
        pub ordinary_digest: String,
    }

    /// Recomputes `NativePrimaryRecord::ordinary_digest` from per-item `history_boundary` digests.
    pub(crate) fn ordinary_slice_digest(
        item_digests: &[String],
    ) -> Result<String, NativeUnavailable> {
        Ok(digest(&encode_native(&item_digests, NATIVE_LEDGER_BYTES)?))
    }

    /// Metadata for a `Committed` primary resolution whose outcome was not confirmed on the initial
    /// write, used to roll back the uncommitted ordinary response items if settlement confirms the
    /// commit did not land.
    #[derive(Debug, Clone)]
    pub(crate) struct UnsettledPrimaryCommit {
        pub request: String,
        pub lease: u64,
        pub attempt: u64,
        pub history_start: u64,
        pub ordinary_digests: Vec<String>,
        pub tool_call_ids: Vec<String>,
        /// End of the attempt's slice: the conversation length when this entry was built (the
        /// slice is already in memory), carried through every later rewrite that removes or
        /// inserts items before it (formal item 6, harness-lab 3d9031f, ASB_tracked_live__Bound).
        /// Items past it belong to later turns and are never rolled back. An append_seq bound
        /// undershot after live removals that do not touch append_seq.
        pub history_end: u64,
        /// Committed floor: the trusted committed boundary when this entry was built, capped at
        /// history_start, carried through every later rewrite like history_end (formal Q3,
        /// harness-lab 5093801). The rollback gate uses min(trusted boundary, committed_floor):
        /// a settled rewrite writes a checkpoint whose boundary covers the whole rewritten
        /// history, this entry's still-pending rejected slice included, and must not move the
        /// gate over it.
        pub committed_floor: u64,
    }

    /// Snapshot of an unacknowledged rewrite retained for C3 late-landing adoption (compound or plain).
    #[derive(Debug, Clone)]
    pub(crate) struct NativeTimedOutRewrite {
        pub intent: NativeRewriteIntent,
        pub before_len: usize,
        pub before_boundary: Option<NativeHistoryBoundary>,
        pub after: Vec<ConversationItem>,
        pub rewrite: NativeHistoryRewrite,
    }

    /// A rewrite of memory's first `base_len` items into `image`, waiting for its compound.
    /// Items appended after `base_len` meanwhile are kept after the image.
    #[derive(Debug, Clone)]
    pub(crate) struct NativeRewriteIntent {
        pub kind: &'static str,
        pub base_len: usize,
        pub base_boundary: NativeHistoryBoundary,
        pub image: Vec<ConversationItem>,
        pub compaction: bool,
        /// Re-base token totals on install (a compaction or a full replace).
        pub reseed: bool,
        /// A strip-flavor intent: the settle asks the storage for the durable pre-strip copy
        /// of the chat file (`NativeHistoryRewrite::pre_strip_backup`).
        pub strip_backup: bool,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct NativePendingProjection {
        pub preparation: NativeBoundPreparation,
        pub stage: NativePreparedProjection,
    }

    #[derive(Debug, Clone)]
    pub struct NativeProjectionCompletion {
        pub preparation: NativeBoundPreparation,
        pub certificate: NativeHistoryCommitCertificate,
        pub send_record: NativeSearchHistoryV1,
        pub send_ledger_bytes: Arc<[u8]>,
        pub send_before: Arc<[u8]>,
        pub send_after: Vec<ConversationItem>,
        pub core: NativeHistoryCore,
    }

    #[derive(Debug, Clone)]
    pub struct NativeCompoundProofInput {
        pub commit: NativeCompoundCommit,
        pub authority_bytes: Arc<[u8]>,
        pub metadata_bytes: Arc<[u8]>,
        pub image_bytes: Arc<[u8]>,
    }

    #[derive(Debug, Clone)]
    pub struct ValidatedCompoundProof {
        metadata: NativeProjectionMetadata,
        commit: NativeCompoundCommit,
        image_bytes: Arc<[u8]>,
    }

    impl ValidatedCompoundProof {
        pub fn metadata(&self) -> &NativeProjectionMetadata {
            &self.metadata
        }
        pub fn commit(&self) -> &NativeCompoundCommit {
            &self.commit
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct NativePendingProtection {
        pub transaction: Option<String>,
        pub dependencies: std::collections::BTreeSet<String>,
        pub temporaries: std::collections::BTreeSet<String>,
    }

    #[derive(Debug, Clone)]
    pub struct NativeProjectionWrite {
        pub commit: NativeCompoundCommit,
        pub authority_bytes: Arc<[u8]>,
        pub checkpoint: Arc<NativeCheckpoint>,
        pub metadata_bytes: Arc<[u8]>,
        pub image_bytes: Arc<[u8]>,
        pub pending: NativePendingProtection,
    }

    #[derive(Debug, Clone)]
    pub struct NativePreparedProjection {
        pub write: NativeProjectionWrite,
        pub send_record: NativeSearchHistoryV1,
        pub send_ledger_bytes: Arc<[u8]>,
        pub send_before: Arc<[u8]>,
        pub send_after: Vec<ConversationItem>,
        pub send_core: NativeHistoryCore,
        pub durable_after: Vec<ConversationItem>,
    }

    /// Reconcile defects: guard 3 (memory's `before` prefix rewritten while a landed projection
    /// is pending) is unreachable once prefix rewrites are compounds that CAS on the authority
    /// memory knows. Reconcile still refuses there and counts it; tests assert it stays zero.
    pub static DEFECT_LOG_COUNT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// The disk state a pending projection is reconciled against once memory moved past its
    /// `before`: the raw `authority.json` bytes (`None` when absent) and the chat file bytes.
    #[derive(Debug, Clone)]
    pub struct NativeReconcileRead {
        pub authority: Option<Arc<[u8]>>,
        pub chat: Arc<[u8]>,
    }

    /// A `Rewrite` compound: the rewritten checkpoint and history, committed by the authority
    /// rename.
    #[derive(Debug, Clone)]
    pub struct NativeRewriteWrite {
        pub commit: NativeCompoundCommit,
        pub authority_bytes: Arc<[u8]>,
        pub checkpoint: Arc<NativeCheckpoint>,
        pub image_bytes: Arc<[u8]>,
        pub pending: NativePendingProtection,
    }

    /// A prefix rewrite of the ordinary history, as the persistence worker commits it. `before`
    /// is the chat file the rewrite was computed against, `image_bytes` the rewritten history.
    /// `write` is the native compound when memory knows a checkpoint; without one the chat file
    /// is replaced only while no native authority exists.
    #[derive(Debug, Clone)]
    pub struct NativeHistoryRewrite {
        pub before: NativeHistoryBefore,
        pub image_bytes: Arc<[u8]>,
        pub write: Option<NativeRewriteWrite>,
        /// A strip-flavor rewrite (kp-wedge item 6, harness-lead ruling A): the storage writes the
        /// pre-strip copy of the chat file durably, under the history lock and after the `before`
        /// check, before it writes anything else; a copy it cannot make durable refuses the
        /// rewrite. Set by the settle for a strip intent; it is not a belief about the disk.
        pub pre_strip_backup: bool,
    }

    impl NativeHistoryRewrite {
        pub fn new(
            before: &[ConversationItem],
            after: &[ConversationItem],
            write: Option<NativeRewriteWrite>,
        ) -> Result<Self, NativeUnavailable> {
            let before_bytes = history_jsonl(before)?;
            Ok(Self {
                before: NativeHistoryBefore {
                    boundary: history_boundary(before)?,
                    byte_len: before_bytes.len() as u64,
                    raw_digest: digest(&before_bytes),
                },
                image_bytes: history_jsonl(after)?.into(),
                write,
                pre_strip_backup: false,
            })
        }

        /// Ask the storage for the durable pre-strip copy of the chat file.
        pub fn with_pre_strip_backup(mut self, backup: bool) -> Self {
            self.pre_strip_backup = backup;
            self
        }
    }

    impl NativeHistoryRewrite {
        /// kp-wedge item 1 (c_raw): a rewrite whose `before` is the given fingerprint (the raw
        /// bytes the load read plus the canonical lines appended since) instead of memory's
        /// canonical encoding. The boundary is still memory's.
        pub fn with_before(
            before: NativeHistoryBefore,
            after: &[ConversationItem],
            write: Option<NativeRewriteWrite>,
        ) -> Result<Self, NativeUnavailable> {
            Ok(Self {
                before,
                image_bytes: history_jsonl(after)?.into(),
                write,
                pre_strip_backup: false,
            })
        }
    }

    /// Memory's canonical encoding of `before` as the chat file it expects.
    pub fn canonical_before(before: &[ConversationItem]) -> Result<NativeHistoryBefore, NativeUnavailable> {
        let bytes = history_jsonl(before)?;
        Ok(NativeHistoryBefore {
            boundary: history_boundary(before)?,
            byte_len: bytes.len() as u64,
            raw_digest: digest(&bytes),
        })
    }

    /// kp-wedge item 1 (formal's ruling c_raw, HANDOFF-formal-kpwedge-normalize.md): the load
    /// is not injective (legacy reasoning, dropped or stripped lines, other serializers), so a
    /// resumed file's bytes need not be memory's encoding of what it loaded. Memory pins the raw
    /// bytes the load read under its lock: their length and digest (kept as the SHA-256 state so
    /// the canonical lines appended since extend it). A rewrite's `before` is that fingerprint,
    /// the storage's CAS stays a byte compare and recovery is unchanged.
    #[derive(Clone)]
    pub struct LoadedHistoryPin {
        pub byte_len: u64,
        pub items: usize,
        pub prefix: NativeHistoryBoundary,
        state: Sha256,
    }

    impl std::fmt::Debug for LoadedHistoryPin {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("LoadedHistoryPin")
                .field("byte_len", &self.byte_len)
                .field("items", &self.items)
                .field("raw_digest", &self.raw_digest())
                .finish()
        }
    }

    impl LoadedHistoryPin {
        /// `raw`: the bytes the load read; `loaded`: what it loaded them to. `None` for a file
        /// that does not end in a newline (an append would not extend it line by line).
        pub fn new(raw: &[u8], loaded: &[ConversationItem]) -> Option<Self> {
            if raw.last().is_some_and(|byte| *byte != b'\n') {
                return None;
            }
            let mut state = Sha256::new();
            state.update(raw);
            Some(Self {
                byte_len: raw.len() as u64,
                items: loaded.len(),
                prefix: history_boundary(loaded).ok()?,
                state,
            })
        }

        pub fn raw_digest(&self) -> String {
            format!("{:x}", self.state.clone().finalize())
        }

        /// The chat file memory expects for `before`: the pinned raw bytes plus the canonical
        /// lines of the items after them. `None` when `before` does not start with the pinned
        /// load (memory changed it in place), so the caller falls back to the canonical encoding.
        pub fn before(&self, before: &[ConversationItem]) -> Option<NativeHistoryBefore> {
            let prefix = before.get(..self.items)?;
            if history_boundary(prefix).ok()? != self.prefix {
                return None;
            }
            let tail = history_jsonl(&before[self.items..]).ok()?;
            let mut state = self.state.clone();
            state.update(&tail);
            Some(NativeHistoryBefore {
                boundary: history_boundary(before).ok()?,
                byte_len: self.byte_len + tail.len() as u64,
                raw_digest: format!("{:x}", state.finalize()),
            })
        }
    }

    impl NativeRewriteWrite {
        pub fn validate(&self) -> Result<(), NativeUnavailable> {
            self.commit.validate()?;
            let image = self
                .commit
                .after_image
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            if self.commit.operation != NativeCompoundOperation::Rewrite
                || self.commit.projection.is_some()
                || serde_json::from_slice::<NativeCompoundCommit>(&self.authority_bytes)
                    .map_err(|_| NativeUnavailable::InvalidReference)?
                    != self.commit
                || digest(&self.checkpoint.bytes) != self.commit.checkpoint.digest
                || self.checkpoint.bytes.len() as u64 != self.commit.checkpoint.byte_len
                || digest(&self.image_bytes) != image.blob.digest
                || self.image_bytes.len() as u64 != image.blob.byte_len
                || history_boundary(&strict_history_jsonl(&self.image_bytes)?)? != image.boundary
                || self.checkpoint.record.history_boundary != image.boundary
                || self.pending.transaction.as_deref() != Some(self.commit.transaction.as_str())
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            self.checkpoint.validate()
        }
    }

    pub fn history_jsonl(items: &[ConversationItem]) -> Result<Vec<u8>, NativeUnavailable> {
        let mut bytes = Vec::new();
        for item in items {
            serde_json::to_writer(&mut bytes, item).map_err(|_| NativeUnavailable::Fidelity)?;
            bytes.push(b'\n');
        }
        Ok(bytes)
    }

    pub fn strict_history_jsonl(bytes: &[u8]) -> Result<Vec<ConversationItem>, NativeUnavailable> {
        if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
            return Err(NativeUnavailable::Fidelity);
        }
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        bytes[..bytes.len() - 1]
            .split(|byte| *byte == b'\n')
            .map(|line| serde_json::from_slice(line).map_err(|_| NativeUnavailable::Fidelity))
            .collect()
    }

    impl NativeProjectionWrite {
        pub fn validate(&self) -> Result<(), NativeUnavailable> {
            self.commit.validate()?;
            let metadata: NativeProjectionMetadata =
                serde_json::from_slice(&self.metadata_bytes)
                    .map_err(|_| NativeUnavailable::InvalidReference)?;
            let history = strict_history_jsonl(&self.image_bytes)?;
            let image = self
                .commit
                .after_image
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            let projection = self
                .commit
                .projection
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            if serde_json::from_slice::<NativeCompoundCommit>(&self.authority_bytes)
                .map_err(|_| NativeUnavailable::InvalidReference)?
                != self.commit
                || digest(&self.checkpoint.bytes) != self.commit.checkpoint.digest
                || self.checkpoint.bytes.len() as u64 != self.commit.checkpoint.byte_len
                || digest(&self.metadata_bytes) != projection.digest
                || self.metadata_bytes.len() as u64 != projection.byte_len
                || digest(&self.image_bytes) != image.blob.digest
                || self.image_bytes.len() as u64 != image.blob.byte_len
                || history_boundary(&history)? != image.boundary
                || metadata.input_history != self.commit.before.boundary
                || metadata.post_history != image.boundary
                || self.pending.transaction.as_deref() != Some(self.commit.transaction.as_str())
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            metadata.validate_namespace(
                &self.checkpoint.record,
                &self.checkpoint.ledger,
                &self.checkpoint.identity,
            )?;
            self.checkpoint.validate()
        }
    }

    impl NativeCheckpoint {
        pub(crate) fn qualification_for(
            &self,
            group: &NativeGroupRecord,
            route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
            domain: &NativeReplayDomain,
            unadmitted_boundary: xai_grok_sampling_types::conversation::projection::Boundary,
        ) -> (
            xai_grok_sampling_types::conversation::projection::DiscoveryOrigin,
            NativeQualification,
        ) {
            use xai_grok_sampling_types::conversation::projection::DiscoveryOrigin;
            let admitted = self.source.producing_bindings.iter().any(|binding| {
                binding.origin_ref == group.origin_ref
                    && binding
                        .origin
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        == Some("Known")
                    && binding.receipt.as_deref() == Some("offline-approved")
            });
            let shape = NativeReplayShape {
                family: if group.family == "Messages" {
                    NativeReplayFamily::MessagesServer
                } else {
                    NativeReplayFamily::ResponsesClient
                },
                keyless_server: group.keyless_server_fifo,
                output_id_present: false,
                completed: group.state == "Completed",
                result_error: false,
                referenced_members: 0,
            };
            // add35 (ruling on #36 blocker 2): an admitted, Completed Messages
            // server group qualifies on the live path with a request-local
            // source, owner and live receipt. Nothing is written onto
            // producing_bindings; discovery_tier still runs every k1 check.
            let live_messages = group.family == "Messages"
                && group.state == "Completed"
                && route.admission().admitted();
            let receipt_id = if admitted {
                Some("offline-approved")
            } else if live_messages {
                Some(xai_grok_sampling_types::conversation::projection::NATIVE_LIVE_MESSAGES_RECEIPT_ID)
            } else {
                None
            };
            let (boundary, owner_model_id, source, receipt) = if let Some(receipt_id) = receipt_id {
                (
                    route.boundary(),
                    Some(domain.model.clone()),
                    Some(domain.clone()),
                    Some(xai_grok_sampling_types::conversation::projection::NativeShapeReceipt {
                        target: domain.clone(),
                        shape: shape.clone(),
                        receipt_id: receipt_id.into(),
                    }),
                )
            } else {
                (unadmitted_boundary, None, None, None)
            };
            (
                DiscoveryOrigin {
                    boundary,
                    owner_model_id,
                },
                NativeQualification {
                    source,
                    target: Some(domain.clone()),
                    request: Some(domain.clone()),
                    original_admission: route.admission(),
                    shape,
                    receipt,
                    intact_membership: true,
                    current_backing: false,
                    faithful_identity: false,
                },
            )
        }

        pub(crate) fn qualified_group_actions(
            &self,
            request: &xai_grok_sampling_types::ConversationRequest,
            route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
            domain: &NativeReplayDomain,
        ) -> Result<Vec<xai_grok_sampling_types::conversation::projection::NativeHistoryAction>, NativeUnavailable>
        {
            let core = self.core_for_request(
                request,
                route,
                domain,
                &NativePendingContext::default(),
            )?;
            Ok(core.decision.groups.into_iter().map(|group| group.action).collect())
        }

        /// Test hook (not a production entry): the OwningPrimary plan for
        /// `request.items`, through the same `native_pending_context` and
        /// `core_for_request` that `prepare_projection` uses, plus the send view.
        #[cfg(test)]
        pub(crate) fn owning_primary_plan(
            &self,
            request: &xai_grok_sampling_types::ConversationRequest,
            route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
            domain: &NativeReplayDomain,
        ) -> Result<
            (
                Vec<xai_grok_sampling_types::conversation::projection::NativeHistoryAction>,
                Vec<ConversationItem>,
            ),
            NativeUnavailable,
        > {
            let pending = native_pending_context(&self.source, &self.ledger, &request.items);
            let core = self.core_for_request(request, route, domain, &pending)?;
            let after = self.native_postimage(&request.items, &core)?.0;
            Ok((
                core.decision.groups.iter().map(|group| group.action.clone()).collect(),
                after,
            ))
        }

        /// Like [`Self::owning_primary_plan`], also running `NativeFinalizationEvidence::checked_native_messages`
        /// so any unlinked `ConversationItem::Discovery` in the post-image surfaces `InvalidHistory`.
        #[cfg(test)]
        pub(crate) fn owning_primary_plan_checked(
            &self,
            request: &xai_grok_sampling_types::ConversationRequest,
            route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
            domain: &NativeReplayDomain,
        ) -> Result<
            (
                Vec<xai_grok_sampling_types::conversation::projection::NativeHistoryAction>,
                Vec<ConversationItem>,
            ),
            String,
        > {
            let pending = native_pending_context(&self.source, &self.ledger, &request.items);
            let core = self
                .core_for_request(request, route, domain, &pending)
                .map_err(|reason| format!("core:{reason:?}"))?;
            let after = self
                .native_postimage(&request.items, &core)
                .map_err(|reason| format!("postimage:{reason:?}"))?
                .0;
            let admission = xai_grok_sampling_types::SearchAdmission::for_row(
                true,
                &[] as &[xai_grok_sampling_types::ToolSpec],
            );
            let mut projected = xai_grok_sampling_types::ConversationRequest {
                items: after.clone(),
                model: Some(domain.model.clone()),
                max_output_tokens: Some(4096),
                search_admission: Some(admission),
                ..Default::default()
            };
            projected.native_history = Some(
                xai_grok_sampling_types::request_validation::NativeHistoryRequest::new(
                    NativeHistoryRequestContext::captured(
                        NativeHistoryRequirement::Selected,
                        NativeHistoryCapture {
                            history: self.record.history_boundary.clone(),
                            history_revision: 0,
                            lineage: self.record.lineage.clone(),
                            native_generation: self.record.generation,
                            high_water: self.record.high_water,
                            projection_revision: 0,
                            strict_append_sequence: 0,
                            binding_generation: 0,
                            install_generation: 0,
                            issued_request: "checked-plan".into(),
                            target: domain.clone(),
                            execution: NativeHistoryExecution::Server,
                            original_admission: admission,
                            versions: NativeHistoryVersions {
                                schema: self.record.schema_version,
                                policy: self.record.policy_revision,
                                projection: 1,
                                reader: self.record.reader_floor,
                                limits: self.record.limits_revision,
                            },
                        },
                        NativeHistoryWriteAuthority::SendOnly,
                    ),
                    None,
                ),
            );
            let body_bytes = serde_json::to_vec(
                &xai_grok_sampling_types::build_messages_request(&projected),
            )
            .map_err(|_| "encode".to_string())?;
            let carrier = NativeFinalCarrier::capture(body_bytes.into())
                .map_err(|reason| format!("carrier:{reason:?}"))?;
            NativeFinalizationEvidence::checked_native_messages(&projected, &core, carrier)
                .map_err(|refusal| format!("plan:{refusal:?}"))?;
            Ok((
                core.decision
                    .groups
                    .iter()
                    .map(|group| group.action.clone())
                    .collect(),
                after,
            ))
        }

        /// Source coordinates whose ledger accounting links still point into the ordinary history
        /// view (not `SourceOnly`). Per-request derivation uses this so a Discovery group dropped
        /// by compaction is not derived as `Keep` (kp-disc, formal hybrid).
        fn selected_view_coordinates(&self) -> Vec<NativeSourceCoordinate> {
            self.source
                .ordered_blocks
                .iter()
                .filter(|block| {
                    self.ledger.accounting.iter().any(|link| {
                        link.source == block.coordinates
                            && link.view_item.is_some()
                            && link.role != "SourceOnly"
                    })
                })
                .map(|block| block.coordinates.clone())
                .collect()
        }

        /// Whether `group` is a live pending Discovery group (`AwaitResults` / `ContinueOriginal`
        /// / `AwaitClient`) whose response has not reached a terminal/cancelled state.
        fn group_is_live_pending(&self, group: &NativeGroupRecord) -> bool {
            if group.state != "LivePending" {
                return false;
            }
            let Some(call) = group.members.first() else {
                return false;
            };
            let Some(response) = self
                .source
                .responses
                .iter()
                .find(|response| response.occurrence == call.response)
            else {
                return true;
            };
            !self
                .ledger
                .lifecycle
                .terminal
                .contains_key(&format!("{}:{}", response.request, response.attempt))
        }

        /// Whether `source` belongs to any live pending Discovery group.
        fn is_live_pending_member(&self, source: &NativeSourceCoordinate) -> bool {
            self.ledger
                .groups
                .iter()
                .any(|group| self.group_is_live_pending(group) && group.members.contains(source))
        }

        /// Sorted view indices of live pending Discovery group items, plus any waiting client
        /// tool call IDs bound to those groups' exchanges (kp-disc, formal hybrid).
        pub fn live_pending_view_protection(&self) -> (Vec<usize>, Vec<String>) {
            let mut indices = Vec::new();
            let mut bindings = std::collections::BTreeSet::new();
            for group in &self.ledger.groups {
                if !self.group_is_live_pending(group) {
                    continue;
                }
                for member in &group.members {
                    bindings.insert(member.producing_binding.as_str());
                    if let Some(link) = self
                        .ledger
                        .accounting
                        .iter()
                        .find(|link| &link.source == member)
                        && let Some(index) = link.view_item
                        && let Ok(index) = usize::try_from(index)
                    {
                        indices.push(index);
                    }
                }
            }
            indices.sort_unstable();
            indices.dedup();
            let waiting_clients = self
                .ledger
                .lifecycle
                .waiting_clients
                .iter()
                .filter(|client| {
                    client.delivery == "Waiting"
                        && bindings.contains(client.source.producing_binding.as_str())
                })
                .map(|client| client.client_id.clone())
                .collect();
            (indices, waiting_clients)
        }

        fn core_for_request(
            &self,
            request: &xai_grok_sampling_types::ConversationRequest,
            route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
            domain: &NativeReplayDomain,
            pending: &NativePendingContext,
        ) -> Result<NativeHistoryCore, NativeUnavailable> {
            let selected = self.selected_view_coordinates();
            let authorship = self
                .source
                .ordered_blocks
                .iter()
                .map(|block| (block.coordinates.occurrence, NativeIdAuthorship::Provider))
                .collect();
            let history = NativePureHistory {
                record: &self.record,
                source: &self.source,
                ledger: &self.ledger,
                identity: &self.identity,
                blobs: &self.blobs,
                authorship: &authorship,
            };
            let messages_replay_declarations =
                NativeMessagesReplayDeclarations::for_request(request, route);
            prepare_native_history_core(
                &history,
                &NativeProjectionInputs {
                    messages_replay_declarations: &messages_replay_declarations,
                    target_model_id: &domain.model,
                    target: route,
                    tools: &request.tools,
                    current: request.native_eligible_inputs.as_deref(),
                    selected: &selected,
                    origin_domains: &BTreeMap::new(),
                    pending,
                    prior_f: None,
                },
                |group| {
                    self.qualification_for(
                        group,
                        route,
                        domain,
                        xai_grok_sampling_types::conversation::projection::Boundary::Vertex,
                    )
                },
            )
            .map_err(|refusal| refusal.reason)
        }

        fn native_postimage(
            &self,
            before: &[ConversationItem],
            core: &NativeHistoryCore,
        ) -> Result<(Vec<ConversationItem>, NativeActive, NativeLedger), NativeUnavailable>
        {
            let mut replacements = BTreeMap::new();
            for member in &core.decision.members {
                let link = self
                    .ledger
                    .accounting
                    .iter()
                    .find(|link| link.source == member.source)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                let Some(index) = link.view_item else {
                    continue;
                };
                let index =
                    usize::try_from(index).map_err(|_| NativeUnavailable::InvalidReference)?;
                if before.get(index).is_none() {
                    return Err(NativeUnavailable::StaleHistory);
                }
                let output = if let Some(neutral) = &member.neutral {
                    Some(ConversationItem::assistant(neutral.text.clone()))
                } else if let Some(raw) = &member.raw {
                    Some(ConversationItem::Discovery { item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(raw.clone()).map_err(|_| NativeUnavailable::Fidelity)? })
                } else if matches!(
                    member.action,
                    NativeHistoryAction::AwaitClient
                        | NativeHistoryAction::AwaitResults
                        | NativeHistoryAction::ContinueOriginal
                ) {
                    Some(before[index].clone())
                } else {
                    None
                };
                if replacements
                    .insert(index, (output, member.action))
                    .is_some()
                    && member.duplicate_of.is_none()
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            let mut positions = Vec::with_capacity(before.len());
            let mut after = Vec::new();
            for (index, item) in before.iter().enumerate() {
                match replacements.get(&index) {
                    Some((None, _)) => positions.push(None),
                    Some((Some(output), _)) => {
                        positions.push(Some(after.len() as u64));
                        after.push(output.clone());
                    }
                    None => {
                        positions.push(Some(after.len() as u64));
                        after.push(item.clone());
                    }
                }
            }
            let mut ledger = self.ledger.clone();
            for link in &mut ledger.accounting {
                let Some(old_index) = link.view_item else {
                    continue;
                };
                let old_index =
                    usize::try_from(old_index).map_err(|_| NativeUnavailable::InvalidReference)?;
                let new_index = *positions
                    .get(old_index)
                    .ok_or(NativeUnavailable::StaleHistory)?;
                link.view_item = new_index;
                link.view_digest = new_index
                    .map(|index| {
                        history_boundary(&after[index as usize..index as usize + 1])
                            .map(|boundary| boundary.digest)
                    })
                    .transpose()?;
                if replacements
                    .get(&old_index)
                    .is_some_and(|(_, action)| *action == NativeHistoryAction::F)
                {
                    link.role = "ProjectedText".into();
                }
                if new_index.is_none() {
                    link.role = "SourceOnly".into();
                }
            }
            let mut active = self.active.clone();
            active.projection_revision = active
                .projection_revision
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            active.view_links = self
                .active
                .view_links
                .iter()
                .map(|old| {
                    ledger
                        .accounting
                        .iter()
                        .find(|new| new.source == old.source)
                        .cloned()
                        .ok_or(NativeUnavailable::InvalidReference)
                })
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|link| link.view_item.is_some())
                .collect();
            for group in &core.decision.groups {
                let disposition = match group.action {
                    NativeHistoryAction::Keep => Some("KEEP"),
                    NativeHistoryAction::F => Some("F"),
                    NativeHistoryAction::Strip => Some("strip"),
                    _ => None,
                };
                if let Some(disposition) = disposition {
                    active
                        .dispositions
                        .insert(group.key.clone(), disposition.into());
                    if disposition != "KEEP" && !active.loaded_invalidations.contains(&group.key) {
                        active.loaded_invalidations.push(group.key.clone());
                    }
                }
            }
            Ok((after, active, ledger))
        }

        fn replace_partitions(
            &mut self,
            active: NativeActive,
            mut ledger: NativeLedger,
            history: &[ConversationItem],
        ) -> Result<(), NativeUnavailable> {
            self.record.active = add_json(
                &mut self.blobs,
                &mut self.blob_kinds,
                "active",
                &active,
                NATIVE_ACTIVE_BYTES,
            )?;
            ledger.active_digest = self.record.active.digest.clone();
            self.record.ledger = add_blob(
                &mut self.blobs,
                &mut self.blob_kinds,
                "ledger",
                ledger_profile_encoding(&ledger, &self.identity, &self.messages_metadata)?,
            )?;
            self.active = active;
            self.ledger = ledger;
            self.record.history_boundary = history_boundary(history)?;
            self.bytes = encode_native(&self.record, NATIVE_CONTROL_BYTES)?.into();
            self.seal_capacity()?;
            Ok(())
        }
    }

    impl NativeCheckpoint {
        /// Binds this checkpoint to the `Rewrite` commit whose `checkpoint` names it.
        fn install_rewrite_proof(
            &mut self,
            authority_bytes: &[u8],
            image_bytes: &[u8],
        ) -> Result<(), NativeUnavailable> {
            let commit: NativeCompoundCommit = serde_json::from_slice(authority_bytes)
                .map_err(|_| NativeUnavailable::InvalidReference)?;
            commit.validate()?;
            let image = commit
                .after_image
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            if commit.operation != NativeCompoundOperation::Rewrite
                || commit.projection.is_some()
                || digest(&self.bytes) != commit.checkpoint.digest
                || self.bytes.len() as u64 != commit.checkpoint.byte_len
                || self.record.lineage.id != commit.lineage
                || self.record.high_water != commit.high_water
                || self.record.generation != commit.high_water
                || self.record.previous_checkpoint != commit.previous_checkpoint
                || digest(image_bytes) != image.blob.digest
                || image_bytes.len() as u64 != image.blob.byte_len
                || history_boundary(&strict_history_jsonl(image_bytes)?)? != image.boundary
                || image.boundary != self.record.history_boundary
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            self.authority_digest = Some(digest(authority_bytes));
            self.compound_lineage = true;
            self.compound_proof = None;
            self.legacy_anchor = None;
            self.rewrite_proof = Some(Arc::new(commit));
            Ok(())
        }

        /// A prefix rewrite changes only where accounting links point into ordinary history:
        /// each link keeps its item (order preserved) or becomes source-only, and the active view
        /// links are the previous ones, remapped, without the source-only ones.
        fn rewrite_extends(&self, previous: &Self) -> Result<(), NativeUnavailable> {
            let commit = self
                .rewrite_proof
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            if self.source != previous.source
                || self.identity != previous.identity
                || self.messages_metadata != previous.messages_metadata
                || self.record.source != previous.record.source
                || self.ledger.groups != previous.ledger.groups
                || self.ledger.lifecycle != previous.ledger.lifecycle
                || self.ledger.usage != previous.ledger.usage
                || self.ledger.observations != previous.ledger.observations
                || self.ledger.transitions != previous.ledger.transitions
                || self.ledger.accounting.len() != previous.ledger.accounting.len()
                || commit.previous_generation != previous.record.generation
                || commit.previous_checkpoint.as_ref().map(|r| r.digest.as_str())
                    != Some(digest(&previous.bytes).as_str())
                || commit.before.boundary.items < previous.record.history_boundary.items
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut moved: Vec<(u64, Option<u64>)> = Vec::new();
            for (old, new) in previous.ledger.accounting.iter().zip(&self.ledger.accounting) {
                let mut unmoved = new.clone();
                unmoved.view_item = old.view_item;
                unmoved.view_digest = old.view_digest.clone();
                unmoved.role = old.role.clone();
                if unmoved != *old
                    || (new.role != old.role
                        && !(new.view_item.is_none() && new.role == "SourceOnly"))
                    || (old.view_item.is_none() && new.view_item.is_some())
                    || (old.view_item.is_some()
                        && new.view_item.is_none()
                        && previous.is_live_pending_member(&old.source))
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                if let Some(at) = old.view_item {
                    moved.push((at, new.view_item));
                }
            }
            moved.sort();
            moved.dedup();
            let mut last: Option<(u64, u64)> = None;
            for (at, to) in moved {
                let Some(to) = to else { continue };
                if let Some((was_at, was_to)) = last
                    && (was_at == at || was_to >= to)
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                last = Some((at, to));
            }
            let mut expected = previous.active.clone();
            expected.view_links = previous
                .active
                .view_links
                .iter()
                .map(|old| {
                    self.ledger
                        .accounting
                        .iter()
                        .find(|new| new.source == old.source)
                        .cloned()
                        .ok_or(NativeUnavailable::InvalidReference)
                })
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|link| link.view_item.is_some())
                .collect();
            if expected != self.active {
                return Err(NativeUnavailable::InvalidReference);
            }
            Ok(())
        }

        fn verify_compound_policy(
            &self,
            previous: &Self,
            metadata: &NativeProjectionMetadata,
            post: &[ConversationItem],
        ) -> Result<(), NativeUnavailable> {
            use xai_grok_sampling_types::conversation::projection::{TargetRoute, model_boundary_class};
            let mut record = previous.record.clone();
            record.history_boundary = metadata.input_history.clone();
            let selected = previous.selected_view_coordinates();
            let authorship = previous
                .source
                .ordered_blocks
                .iter()
                .map(|block| (block.coordinates.occurrence, NativeIdAuthorship::Provider))
                .collect();
            let history = NativePureHistory {
                record: &record,
                source: &previous.source,
                ledger: &previous.ledger,
                identity: &previous.identity,
                blobs: &self.blobs,
                authorship: &authorship,
            };
            let admission = xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: metadata.original_admission.supports_search_tool,
                has_searchable_tools: metadata.original_admission.has_searchable_tools,
            };
            let domain = metadata.target.domain();
            let route = TargetRoute::new(
                domain.backend.clone(),
                model_boundary_class(&domain.model),
                admission,
            );
            let checked = prepare_native_history_core(
                &history,
                &NativeProjectionInputs {
                    messages_replay_declarations: &xai_grok_sampling_types::conversation::native_search_history::NativeMessagesReplayDeclarations::default(),
                    target_model_id: &domain.model,
                    target: &route,
                    tools: &[],
                    current: None,
                    selected: &selected,
                    origin_domains: &BTreeMap::new(),
                    pending: &native_pending_context(&previous.source, &previous.ledger, post),
                    prior_f: None,
                },
                |group| {
                    previous.qualification_for(group, &route, &domain, route.boundary())
                },
            )
            .map_err(|reason| reason.reason)?;
            for transition in &metadata.groups {
                let group = &self.ledger.groups[transition.key as usize];
                let qualification = metadata
                    .qualification
                    .iter()
                    .find(|qualification| qualification.group == transition.key)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                let shape = checked
                    .accounting
                    .qualification
                    .iter()
                    .find(|qualification| qualification.group == group.key)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                let stored_shape = qualification.shape.shape()?;
                if stored_shape != shape.shape {
                    return Err(NativeUnavailable::InvalidReference);
                }
                if transition.to == "KEEP" {
                    let messages_server_keep = admission.admitted()
                        && domain.backend == xai_grok_sampling_types::ApiBackend::Messages
                        && stored_shape.family
                            == xai_grok_sampling_types::conversation::native_search_history::NativeReplayFamily::MessagesServer
                        && stored_shape.completed;
                    if !messages_server_keep
                        && (!admission.admitted()
                            || qualification.source.as_ref() != Some(&qualification.target)
                            || qualification.receipt.as_ref().is_none_or(|receipt| {
                                receipt.target != qualification.target
                                    || receipt.shape != qualification.shape
                                    || receipt.receipt_id.is_empty()
                            }))
                    {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    let origin = self
                        .source
                        .producing_bindings
                        .iter()
                        .find(|binding| binding.origin_ref == group.origin_ref)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    if !messages_server_keep
                        && origin
                            .origin
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            != Some("Known")
                    {
                        return Err(NativeUnavailable::UnknownIdentity);
                    }
                    for source in &group.members {
                        let link = self
                            .ledger
                            .accounting
                            .iter()
                            .find(|link| &link.source == source)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        if let Some(index) = link.view_item {
                            let original = self
                                .source
                                .ordered_blocks
                                .iter()
                                .find(|block| &block.coordinates == source)
                                .ok_or(NativeUnavailable::InvalidReference)?;
                            let raw: serde_json::Value = serde_json::from_slice(
                                self.blobs
                                    .get(&original.block.digest)
                                    .ok_or(NativeUnavailable::InvalidReference)?,
                            )
                            .map_err(|_| NativeUnavailable::Fidelity)?;
                            if !matches!(post.get(index as usize), Some(ConversationItem::Discovery { item }) if item.raw() == &raw)
                            {
                                return Err(NativeUnavailable::Fidelity);
                            }
                        }
                    }
                } else {
                    let expected = checked
                        .decision
                        .groups
                        .iter()
                        .find(|expected| expected.key == group.key)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    let to = match expected.action {
                        NativeHistoryAction::F => "F",
                        NativeHistoryAction::Strip => "strip",
                        _ => return Err(NativeUnavailable::InvalidReference),
                    };
                    if transition.to != to {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    for expected in checked
                        .decision
                        .members
                        .iter()
                        .filter(|member| group.members.contains(&member.source))
                    {
                        let link = self
                            .ledger
                            .accounting
                            .iter()
                            .find(|link| link.source == expected.source)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        match (link.view_item, expected.neutral.as_ref(), expected.action) {
                            (Some(index), Some(neutral), NativeHistoryAction::F)
                                if expected.duplicate_of.is_none() =>
                            {
                                if !matches!(post.get(index as usize), Some(ConversationItem::Assistant(item)) if item.content.as_ref() == neutral.text && item.tool_calls.is_empty())
                                {
                                    return Err(NativeUnavailable::Fidelity);
                                }
                            }
                            (None, _, _) => {}
                            _ => return Err(NativeUnavailable::InvalidReference),
                        }
                    }
                }
            }
            Ok(())
        }
    }

    fn projection_metadata(
        preparation: &NativeBoundPreparation,
        previous: &NativeCheckpoint,
        checkpoint: &NativeCheckpoint,
        core: &NativeHistoryCore,
        post: &[ConversationItem],
    ) -> Result<NativeProjectionMetadata, NativeUnavailable> {
        let context = preparation.context().ok_or(NativeUnavailable::Incomplete)?;
        let group_ordinal = |key: &str| -> Result<u32, NativeUnavailable> {
            checkpoint
                .ledger
                .groups
                .iter()
                .position(|group| group.key == key)
                .ok_or(NativeUnavailable::InvalidReference)
                .and_then(|index| u32::try_from(index).map_err(|_| NativeUnavailable::Capacity))
        };
        let mut members = Vec::new();
        for (index, link) in checkpoint.ledger.accounting.iter().enumerate() {
            let facts = core
                .accounting
                .raw_members
                .iter()
                .find(|member| member.source == link.source)
                .ok_or(NativeUnavailable::InvalidReference)?;
            let group = facts.group.as_deref().map(group_ordinal).transpose()?;
            let output_items: Vec<_> = link.view_item.into_iter().collect();
            let output_digests = output_items
                .iter()
                .map(|index| {
                    let item = post
                        .get(*index as usize)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    Ok(digest(
                        &serde_json::to_vec(item).map_err(|_| NativeUnavailable::Fidelity)?,
                    ))
                })
                .collect::<Result<Vec<_>, NativeUnavailable>>()?;
            members.push(NativeProjectionMember {
                source: u32::try_from(index).map_err(|_| NativeUnavailable::Capacity)?,
                source_digest: facts.source_digest.clone(),
                group,
                action: format!("{:?}", facts.action),
                output_items,
                output_digests,
                loss: facts.lost,
            });
            if let NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            } = &checkpoint.identity
            {
                for (reference_index, reference) in eligible_member_accounting.iter().enumerate() {
                    let mut parent = reference.source.clone();
                    parent.submember = None;
                    if parent != link.source {
                        continue;
                    }
                    let facts = core
                        .accounting
                        .references
                        .iter()
                        .find(|member| member.source == reference.source)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    let output_items: Vec<_> = if facts.action == NativeHistoryAction::Keep {
                        link.view_item.into_iter().collect()
                    } else {
                        Vec::new()
                    };
                    let output_digests = output_items
                        .iter()
                        .map(|index| {
                            let item = post
                                .get(*index as usize)
                                .ok_or(NativeUnavailable::InvalidReference)?;
                            Ok(digest(
                                &serde_json::to_vec(item)
                                    .map_err(|_| NativeUnavailable::Fidelity)?,
                            ))
                        })
                        .collect::<Result<Vec<_>, NativeUnavailable>>()?;
                    members.push(NativeProjectionMember {
                        source: u32::try_from(checkpoint.ledger.accounting.len() + reference_index)
                            .map_err(|_| NativeUnavailable::Capacity)?,
                        source_digest: facts.source_digest.clone(),
                        group: facts.group.as_deref().map(group_ordinal).transpose()?,
                        action: format!("{:?}", facts.action),
                        output_items,
                        output_digests,
                        loss: facts.lost,
                    });
                }
            }
        }
        let reason = |reason: NativeHistoryReason| match reason {
            NativeHistoryReason::Kept => "kept",
            NativeHistoryReason::Unqualified => "unqualified",
            NativeHistoryReason::MissingView => "missing_view",
            NativeHistoryReason::PriorDisposition => "prior_disposition",
            NativeHistoryReason::FBudget => "f_budget",
            NativeHistoryReason::Pending => "pending",
            NativeHistoryReason::Abandoned => "abandoned",
        };
        let groups = core
            .decision
            .groups
            .iter()
            .filter_map(|group| {
                let to = match group.action {
                    NativeHistoryAction::Keep => "KEEP",
                    NativeHistoryAction::F => "F",
                    NativeHistoryAction::Strip => "strip",
                    _ => return None,
                };
                Some((group, to))
            })
            .map(|(group, to)| {
                let facts = core
                    .accounting
                    .raw_members
                    .iter()
                    .find(|member| member.group.as_deref() == Some(group.key.as_str()))
                    .ok_or(NativeUnavailable::InvalidReference)?;
                Ok(NativeProjectionGroup {
                    key: group_ordinal(&group.key)?,
                    from: previous
                        .active
                        .dispositions
                        .get(&group.key)
                        .map_or("Unrecorded", String::as_str)
                        .into(),
                    to: to.into(),
                    reason: reason(facts.reason).into(),
                })
            })
            .collect::<Result<Vec<_>, NativeUnavailable>>()?;
        let qualification = core
            .accounting
            .qualification
            .iter()
            .map(|qualification| {
                Ok(NativeProjectionQualification {
                    group: group_ordinal(&qualification.group)?,
                    source: qualification
                        .source
                        .as_ref()
                        .map(NativeProjectionDomain::from),
                    target: NativeProjectionDomain::from(&qualification.target),
                    shape: NativeProjectionShape::from_shape(&qualification.shape),
                    receipt: qualification.receipt.as_ref().map(|receipt| {
                        NativeProjectionReceipt {
                            target: NativeProjectionDomain::from(&receipt.target),
                            shape: NativeProjectionShape::from_shape(&receipt.shape),
                            receipt_id: receipt.receipt_id.clone(),
                        }
                    }),
                })
            })
            .collect::<Result<Vec<_>, NativeUnavailable>>()?;
        let raw_ordinal = |source: &NativeSourceCoordinate| -> Result<u32, NativeUnavailable> {
            checkpoint
                .ledger
                .accounting
                .iter()
                .position(|member| member.source == *source)
                .ok_or(NativeUnavailable::InvalidReference)
                .and_then(|index| u32::try_from(index).map_err(|_| NativeUnavailable::Capacity))
        };
        let f_provenance = NativeProjectionFProvenance {
            version: 1,
            groups: core
                .decision
                .f_provenance
                .groups
                .iter()
                .map(|group| {
                    Ok(NativeProjectionFGroup {
                        key: group_ordinal(&group.key)?,
                        call: raw_ordinal(&group.call)?,
                        call_digest: group.call_digest.clone(),
                        result: raw_ordinal(&group.result)?,
                        result_digest: group.result_digest.clone(),
                        disposition: match group.disposition {
                            NativeFDisposition::F => "F",
                            NativeFDisposition::Strip => "Strip",
                        }
                        .into(),
                    })
                })
                .collect::<Result<Vec<_>, NativeUnavailable>>()?,
        };
        let metadata = NativeProjectionMetadata {
            record_kind: "native_projection_metadata".into(),
            format_version: 1,
            owner_class: match preparation.grant() {
                NativePreparationGrant::OwningPrimary => NativeProjectionOwner::OwningPrimary,
                NativePreparationGrant::SwitchStore => NativeProjectionOwner::SwitchStore,
                NativePreparationGrant::SendOnly => return Err(NativeUnavailable::Incomplete),
            },
            issued_request: preparation.issued_request().into(),
            binding_generation: context.capture().binding_generation,
            original_admission: NativeProjectionAdmission {
                supports_search_tool: context.capture().original_admission.supports_search_tool,
                has_searchable_tools: context.capture().original_admission.has_searchable_tools,
            },
            target: NativeProjectionDomain::from(&context.capture().target),
            versions: NativeProjectionVersions {
                schema: checkpoint.record.schema_version,
                policy: 1,
                projection: 1,
                reader: checkpoint.record.reader_floor,
                limits: checkpoint.record.limits_revision,
            },
            qualification,
            input_history: preparation.history().clone(),
            post_history: checkpoint.record.history_boundary.clone(),
            groups,
            members,
            f_provenance,
            loaded_invalidations: checkpoint
                .active
                .loaded_invalidations
                .iter()
                .map(|key| group_ordinal(key))
                .collect::<Result<Vec<_>, _>>()?,
        };
        metadata.validate_namespace(
            &checkpoint.record,
            &checkpoint.ledger,
            &checkpoint.identity,
        )?;
        Ok(metadata)
    }

    impl NativeCheckpoint {
        fn projection_extends(&self, previous: &Self) -> Result<(), NativeUnavailable> {
            let proof = self
                .compound_proof
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            let metadata = &proof.metadata;
            metadata.validate_namespace(&self.record, &self.ledger, &self.identity)?;
            if self.source != previous.source
                || self.identity != previous.identity
                || self.record.source != previous.record.source
                || self.ledger.groups != previous.ledger.groups
                || self.ledger.lifecycle != previous.ledger.lifecycle
                || self.ledger.usage != previous.ledger.usage
                || self.ledger.observations != previous.ledger.observations
                || self.ledger.transitions != previous.ledger.transitions
                || self.ledger.accounting.len() != previous.ledger.accounting.len()
                || self.record.previous_checkpoint != proof.commit.previous_checkpoint
                || self.record.generation != proof.commit.high_water
                || metadata.input_history != proof.commit.before.boundary
                || proof
                    .commit
                    .after_image
                    .as_ref()
                    .map(|image| &image.boundary)
                    != Some(&self.record.history_boundary)
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let post = strict_history_jsonl(&proof.image_bytes)?;
            self.verify_compound_policy(previous, metadata, &post)?;
            if history_boundary(&post)? != self.record.history_boundary {
                return Err(NativeUnavailable::InvalidReference);
            }
            for (before, after) in previous
                .ledger
                .accounting
                .iter()
                .zip(&self.ledger.accounting)
            {
                if before.source != after.source
                    || before.source_digest != after.source_digest
                    || before.source_subrange != after.source_subrange
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            for transition in &metadata.groups {
                let group = self
                    .ledger
                    .groups
                    .get(transition.key as usize)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                if transition.from
                    != previous
                        .active
                        .dispositions
                        .get(&group.key)
                        .map_or("Unrecorded", String::as_str)
                    || self.active.dispositions.get(&group.key) != Some(&transition.to)
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            for group in &metadata.f_provenance.groups {
                for (ordinal, expected) in [
                    (group.call, &group.call_digest),
                    (group.result, &group.result_digest),
                ] {
                    let member = self
                        .ledger
                        .accounting
                        .get(ordinal as usize)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    let raw = self
                        .source
                        .ordered_blocks
                        .iter()
                        .find(|raw| raw.coordinates == member.source)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    if &raw.block.digest != expected {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                }
            }
            for member in &metadata.members {
                if member.source as usize >= self.ledger.accounting.len() {
                    continue;
                }
                let link = &self.ledger.accounting[member.source as usize];
                if member.output_items != link.view_item.into_iter().collect::<Vec<_>>() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                for (index, expected) in member.output_items.iter().zip(&member.output_digests) {
                    let item = post
                        .get(*index as usize)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    if &digest(&serde_json::to_vec(item).map_err(|_| NativeUnavailable::Fidelity)?)
                        != expected
                        || link.view_digest.as_ref()
                            != Some(&history_boundary(std::slice::from_ref(item))?.digest)
                    {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                }
            }
            let expected_invalidations: Vec<_> = metadata
                .loaded_invalidations
                .iter()
                .map(|index| {
                    self.ledger
                        .groups
                        .get(*index as usize)
                        .map(|group| group.key.clone())
                        .ok_or(NativeUnavailable::InvalidReference)
                })
                .collect::<Result<_, _>>()?;
            if expected_invalidations != self.active.loaded_invalidations {
                return Err(NativeUnavailable::InvalidReference);
            }
            Ok(())
        }

        fn install_compound_proof(
            &mut self,
            input: NativeCompoundProofInput,
        ) -> Result<(), NativeUnavailable> {
            input.commit.validate()?;
            let image = input
                .commit
                .after_image
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            let metadata_ref = input
                .commit
                .projection
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            let metadata: NativeProjectionMetadata = serde_json::from_slice(&input.metadata_bytes)
                .map_err(|_| NativeUnavailable::InvalidReference)?;
            if input.commit.operation != NativeCompoundOperation::Projection
                || serde_json::from_slice::<NativeCompoundCommit>(&input.authority_bytes)
                    .map_err(|_| NativeUnavailable::InvalidReference)?
                    != input.commit
                || digest(&self.bytes) != input.commit.checkpoint.digest
                || self.bytes.len() as u64 != input.commit.checkpoint.byte_len
                || self.record.lineage.id != input.commit.lineage
                || self.record.high_water != input.commit.high_water
                || self.record.previous_checkpoint != input.commit.previous_checkpoint
                || digest(&input.metadata_bytes) != metadata_ref.digest
                || input.metadata_bytes.len() as u64 != metadata_ref.byte_len
                || digest(&input.image_bytes) != image.blob.digest
                || input.image_bytes.len() as u64 != image.blob.byte_len
                || history_boundary(&strict_history_jsonl(&input.image_bytes)?)? != image.boundary
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            self.authority_digest = Some(digest(&input.authority_bytes));
            self.compound_lineage = true;
            self.legacy_anchor = None;
            self.compound_proof = Some(Arc::new(ValidatedCompoundProof {
                metadata,
                commit: input.commit,
                image_bytes: input.image_bytes,
            }));
            Ok(())
        }
    }

    impl NativeCheckpoint {
        pub fn prepare_projection(
            &self,
            preparation: &NativeBoundPreparation,
            request: &xai_grok_sampling_types::ConversationRequest,
            route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
        ) -> Result<NativePreparedProjection, NativeUnavailable> {
            if !self.is_empty_projection_input() {
                self.validate()?;
            }
            let context = preparation.context().ok_or(NativeUnavailable::Incomplete)?;
            if preparation.grant() == NativePreparationGrant::SendOnly
                || !preparation
                    .seal()
                    .is_some_and(NativeHistoryIssuedSeal::is_live)
            {
                return Err(NativeUnavailable::Incomplete);
            }
            let durable: Vec<ConversationItem> = serde_json::from_slice(
                preparation
                    .durable_history_bytes()
                    .ok_or(NativeUnavailable::Incomplete)?,
            )
            .map_err(|_| NativeUnavailable::Fidelity)?;
            if history_boundary(&durable)? != *preparation.history() {
                // The preparation's own durable bytes do not match the seal.
                // Rebuilding from actor memory does not repair that blob.
                return Err(NativeUnavailable::StaleHistory);
            }
            if history_boundary(&request.items)? != *preparation.mapping().send() {
                // A post-seal rewrite is a pure function of the mode, the
                // admission, and the history. Rebuilding repeats it, so this
                // is a defect, not a race (R2-2, u3a).
                tracing::error!(
                    "native history defect: request items were rewritten after the sealed mapping"
                );
                return Err(NativeUnavailable::StaleHistory);
            }
            let mut durable_view = self.clone();
            let mut policy_input = durable.clone();
            if let Some(switch) = preparation.switch_projection() {
                let ordinary = switch.project(&durable);
                let drops: std::collections::BTreeSet<_> =
                    ordinary.drops.iter().map(|drop| drop.index).collect();
                if drops.len() != ordinary.drops.len()
                    || ordinary.items.len() + drops.len() != durable.len()
                    || drops.iter().any(|index| *index >= durable.len())
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                let mut positions = Vec::with_capacity(durable.len());
                let mut survivor = 0u64;
                for index in 0..durable.len() {
                    if drops.contains(&index) {
                        positions.push(None);
                    } else {
                        positions.push(Some(survivor));
                        survivor += 1;
                    }
                }
                let mut ledger = durable_view.ledger.clone();
                for link in &mut ledger.accounting {
                    if let Some(index) = link.view_item {
                        let new = *positions
                            .get(index as usize)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        link.view_item = new;
                        link.view_digest = new
                            .map(|index| {
                                history_boundary(
                                    &ordinary.items[index as usize..index as usize + 1],
                                )
                                .map(|boundary| boundary.digest)
                            })
                            .transpose()?;
                        if new.is_none() {
                            link.role = "SourceOnly".into();
                        }
                    }
                }
                let mut active = durable_view.active.clone();
                active.view_links = active
                    .view_links
                    .iter()
                    .map(|old| {
                        ledger
                            .accounting
                            .iter()
                            .find(|new| new.source == old.source)
                            .cloned()
                            .ok_or(NativeUnavailable::InvalidReference)
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .filter(|link| link.view_item.is_some())
                    .collect();
                policy_input = ordinary.items;
                durable_view.replace_partitions(active, ledger, &policy_input)?;
            } else {
                durable_view.record.history_boundary = preparation.history().clone();
            }
            let pending = if preparation.grant() == NativePreparationGrant::OwningPrimary {
                native_pending_context(&self.source, &self.ledger, &request.items)
            } else {
                NativePendingContext::default()
            };
            let core = durable_view.core_for_request(
                request,
                route,
                &context.capture().target,
                &pending,
            )?;
            let (durable_after, active, ledger) =
                durable_view.native_postimage(&policy_input, &core)?;
            let mut checkpoint = self.clone();
            if self.is_empty_projection_input() {
                // Synthetic genesis inputs have no retained native predecessor.
                for digest in [&self.record.active.digest, &self.record.ledger.digest] {
                    checkpoint.blobs.remove(digest);
                    checkpoint.blob_kinds.remove(digest);
                }
            }
            checkpoint.record.generation = checkpoint
                .record
                .generation
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            checkpoint.record.high_water = checkpoint.record.generation;
            checkpoint.record.previous_checkpoint = if self.record.generation == 0 {
                None
            } else {
                Some(add_raw_blob(
                    &mut checkpoint.blobs,
                    &mut checkpoint.blob_kinds,
                    "checkpoint",
                    &self.bytes,
                )?)
            };
            checkpoint.replace_partitions(active, ledger, &durable_after)?;
            let metadata =
                projection_metadata(preparation, self, &checkpoint, &core, &durable_after)?;
            let metadata_bytes: Arc<[u8]> = encode_native(&metadata, NATIVE_LEDGER_BYTES)?.into();
            let image_bytes: Arc<[u8]> = history_jsonl(&durable_after)?.into();
            NativeResource::CurrentBytes.admit(image_bytes.len() as u64, 0)?;
            let before_bytes = history_jsonl(&durable)?;
            let previous_authority_digest = if self.record.generation == 0 {
                None
            } else {
                Some(
                    self.authority_digest
                        .clone()
                        .ok_or(NativeUnavailable::Incomplete)?,
                )
            };
            let mut commit = NativeCompoundCommit {
                record_kind: "native_compound_commit".into(),
                schema_version: 3,
                policy_revision: 1,
                reader_floor: 3,
                limits_revision: 2,
                lineage: checkpoint.record.lineage.id.clone(),
                high_water: checkpoint.record.high_water,
                checkpoint: NativeBlobRef {
                    kind: "checkpoint".into(),
                    byte_len: checkpoint.bytes.len() as u64,
                    digest: digest(&checkpoint.bytes),
                },
                transaction: String::new(),
                operation: NativeCompoundOperation::Projection,
                previous_generation: self.record.generation,
                previous_checkpoint: checkpoint.record.previous_checkpoint.clone(),
                previous_authority_digest,
                before: NativeHistoryBefore {
                    boundary: preparation.history().clone(),
                    byte_len: before_bytes.len() as u64,
                    raw_digest: digest(&before_bytes),
                },
                after_image: Some(NativeHistoryAfterImage {
                    format_version: 1,
                    blob: NativeBlobRef {
                        kind: "ordinary_history_jsonl".into(),
                        byte_len: image_bytes.len() as u64,
                        digest: digest(&image_bytes),
                    },
                    boundary: checkpoint.record.history_boundary.clone(),
                }),
                projection: Some(NativeBlobRef {
                    kind: "projection_metadata".into(),
                    byte_len: metadata_bytes.len() as u64,
                    digest: digest(&metadata_bytes),
                }),
            };
            commit.transaction = commit.projection_transaction()?;
            commit.validate()?;
            let authority_bytes: Arc<[u8]> = encode_native(&commit, NATIVE_CONTROL_BYTES)?.into();
            checkpoint.rewrite_proof = None;
            checkpoint.compound_proof = Some(Arc::new(ValidatedCompoundProof {
                metadata,
                commit: commit.clone(),
                image_bytes: image_bytes.clone(),
            }));
            checkpoint.authority_digest = Some(digest(&authority_bytes));
            checkpoint.compound_lineage = true;
            checkpoint.legacy_anchor = None;
            checkpoint.validate()?;
            let mut send_view = self.clone();
            let mut ledger = send_view.ledger.clone();
            for link in &mut ledger.accounting {
                if let Some(index) = link.view_item {
                    let mapped = preparation
                        .mapping()
                        .send_for_durable(
                            u32::try_from(index)
                                .map_err(|_| NativeUnavailable::InvalidReference)?,
                        )
                        .ok_or(NativeUnavailable::Incomplete)?;
                    link.view_item = Some(mapped as u64);
                    link.view_digest = Some(digest(
                        &serde_json::to_vec(
                            request
                                .items
                                .get(mapped as usize)
                                .ok_or(NativeUnavailable::Incomplete)?,
                        )
                        .map_err(|_| NativeUnavailable::Fidelity)?,
                    ));
                }
            }
            let mut active = send_view.active.clone();
            active.view_links = active
                .view_links
                .iter()
                .map(|old| {
                    ledger
                        .accounting
                        .iter()
                        .find(|link| link.source == old.source)
                        .cloned()
                        .ok_or(NativeUnavailable::InvalidReference)
                })
                .collect::<Result<Vec<_>, _>>()?;
            send_view.replace_partitions(active, ledger, &request.items)?;
            let send_core = if preparation.grant() == NativePreparationGrant::SwitchStore {
                core.clone()
            } else {
                send_view.core_for_request(request, route, &context.capture().target, &pending)?
            };
            if preparation.grant() != NativePreparationGrant::SwitchStore
                && send_core.decision != core.decision
            {
                return Err(NativeUnavailable::Fidelity);
            }
            let send_after = if preparation.grant() == NativePreparationGrant::SwitchStore {
                durable_after.clone()
            } else {
                send_view.native_postimage(&request.items, &send_core)?.0
            };
            let mut pending = NativePendingProtection {
                transaction: Some(commit.transaction.clone()),
                ..Default::default()
            };
            pending
                .dependencies
                .extend(checkpoint.blobs.keys().cloned());
            pending.dependencies.extend([
                digest(&checkpoint.bytes),
                digest(&metadata_bytes),
                digest(&image_bytes),
                digest(&authority_bytes),
            ]);
            let write = NativeProjectionWrite {
                commit,
                authority_bytes,
                checkpoint: Arc::new(checkpoint),
                metadata_bytes,
                image_bytes,
                pending,
            };
            write.validate()?;
            Ok(NativePreparedProjection {
                write,
                send_record: send_view.record.clone(),
                send_ledger_bytes: send_view.blobs[&send_view.record.ledger.digest].clone(),
                send_before: serde_json::to_vec(&request.items)
                    .map_err(|_| NativeUnavailable::Fidelity)?
                    .into(),
                send_after,
                send_core,
                durable_after,
            })
        }
    }

    impl NativeCheckpoint {
        /// kp-wedge (B_anchor): the legacy head a first compound over this checkpoint CASes on;
        /// `None` for a compound lineage (its own authority digest is the anchor) and for
        /// generation 0 (nothing is published, prepare_rewrite refuses it Incomplete).
        pub fn rewrite_anchor(&self) -> Option<&str> {
            (!self.compound_lineage && self.record.generation > 0)
                .then_some(self.legacy_anchor.as_deref())
                .flatten()
        }

        /// The digest of the legacy head an ordinary commit of this checkpoint under
        /// `transaction` publishes (jsonl `persist_native_generation_and_ack`: the
        /// `NativeGenerationAuthority` over this lineage, high water and checkpoint).
        pub fn legacy_head_digest(&self, transaction: &str) -> Result<String, NativeUnavailable> {
            let authority = NativeGenerationAuthority {
                schema_version: self.record.schema_version,
                lineage: self.record.lineage.id.clone(),
                high_water: self.record.high_water,
                checkpoint: NativeBlobRef {
                    kind: "checkpoint".into(),
                    byte_len: self.bytes.len() as u64,
                    digest: digest(&self.bytes),
                },
                transaction: transaction.to_owned(),
            };
            Ok(digest(&encode_native(&authority, NATIVE_CONTROL_BYTES)?))
        }

        /// Build the `Rewrite` compound that moves this checkpoint from `before` (the history it
        /// describes) to `after` (the rewritten history). Every view link follows its item to the
        /// first equal item at or after the previous link's position in `after`; a link whose item
        /// is gone becomes source-only. Nothing else in the checkpoint changes. Deterministic, so
        /// the writer re-derives it from the disk checkpoint to check the write extends it.
        pub fn prepare_rewrite(
            &self,
            before: &[ConversationItem],
            after: &[ConversationItem],
        ) -> Result<NativeRewriteWrite, NativeUnavailable> {
            self.prepare_rewrite_from(canonical_before(before)?, before, after)
        }

        /// `prepare_rewrite` with the chat file fingerprint `before_file` the commit binds as
        /// `before` (kp-wedge item 1, c_raw): the raw bytes a load read, or the bytes the storage
        /// read when it re-derives the write. Its boundary must be `before`'s.
        pub fn prepare_rewrite_from(
            &self,
            before_file: NativeHistoryBefore,
            before: &[ConversationItem],
            after: &[ConversationItem],
        ) -> Result<NativeRewriteWrite, NativeUnavailable> {
            self.validate()?;
            if before_file.boundary != history_boundary(before)? {
                return Err(NativeUnavailable::StaleHistory);
            }
            if self.record.generation == 0 {
                return Err(NativeUnavailable::Incomplete);
            }
            // kp-wedge (formal's B_anchor step 2): a non-compound checkpoint has no compound
            // authority; its first compound is anchored on the legacy head that published it.
            // The storage CASes the authority file against it before and after staging.
            let previous_authority_digest = Some(
                self.authority_digest
                    .clone()
                    .or_else(|| self.rewrite_anchor().map(str::to_owned))
                    .ok_or(NativeUnavailable::Incomplete)?,
            );
            self.matches_history(before)?;
            let item_digest = |item: &ConversationItem| {
                history_boundary(std::slice::from_ref(item)).map(|boundary| boundary.digest)
            };
            let mut later: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (index, item) in after.iter().enumerate() {
                later.entry(item_digest(item)?).or_default().push(index);
            }
            let mut positions = Vec::with_capacity(before.len());
            let mut cursor = 0usize;
            for item in before {
                let found = later
                    .get(&item_digest(item)?)
                    .and_then(|indices| indices.iter().copied().find(|index| *index >= cursor));
                if let Some(index) = found {
                    cursor = index + 1;
                }
                positions.push(found.map(|index| index as u64));
            }
            let mut ledger = self.ledger.clone();
            for link in &mut ledger.accounting {
                let Some(old) = link.view_item else {
                    continue;
                };
                let old = usize::try_from(old).map_err(|_| NativeUnavailable::InvalidReference)?;
                let new = *positions.get(old).ok_or(NativeUnavailable::StaleHistory)?;
                if new.is_none() && self.is_live_pending_member(&link.source) {
                    // kp-disc (formal hybrid): compaction / rewrite must never drop a live
                    // pending Discovery group (AwaitResults / ContinueOriginal).
                    return Err(NativeUnavailable::Incomplete);
                }
                link.view_item = new;
                link.view_digest = new
                    .map(|index| item_digest(&after[index as usize]))
                    .transpose()?;
                if new.is_none() {
                    link.role = "SourceOnly".into();
                }
            }
            let mut active = self.active.clone();
            active.view_links = self
                .active
                .view_links
                .iter()
                .map(|old| {
                    ledger
                        .accounting
                        .iter()
                        .find(|new| new.source == old.source)
                        .cloned()
                        .ok_or(NativeUnavailable::InvalidReference)
                })
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|link| link.view_item.is_some())
                .collect();
            let mut checkpoint = self.clone();
            checkpoint.compound_proof = None;
            checkpoint.rewrite_proof = None;
            checkpoint.record.generation = checkpoint
                .record
                .generation
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            checkpoint.record.high_water = checkpoint.record.generation;
            checkpoint.record.previous_checkpoint = Some(add_raw_blob(
                &mut checkpoint.blobs,
                &mut checkpoint.blob_kinds,
                "checkpoint",
                &self.bytes,
            )?);
            checkpoint.replace_partitions(active, ledger, after)?;
            let image_bytes: Arc<[u8]> = history_jsonl(after)?.into();
            NativeResource::CurrentBytes.admit(image_bytes.len() as u64, 0)?;
            let mut commit = NativeCompoundCommit {
                record_kind: "native_compound_commit".into(),
                schema_version: 3,
                policy_revision: 1,
                reader_floor: 3,
                limits_revision: 2,
                lineage: checkpoint.record.lineage.id.clone(),
                high_water: checkpoint.record.high_water,
                checkpoint: NativeBlobRef {
                    kind: "checkpoint".into(),
                    byte_len: checkpoint.bytes.len() as u64,
                    digest: digest(&checkpoint.bytes),
                },
                transaction: String::new(),
                operation: NativeCompoundOperation::Rewrite,
                previous_generation: self.record.generation,
                previous_checkpoint: checkpoint.record.previous_checkpoint.clone(),
                previous_authority_digest,
                before: before_file,
                after_image: Some(NativeHistoryAfterImage {
                    format_version: 1,
                    blob: NativeBlobRef {
                        kind: "ordinary_history_jsonl".into(),
                        byte_len: image_bytes.len() as u64,
                        digest: digest(&image_bytes),
                    },
                    boundary: checkpoint.record.history_boundary.clone(),
                }),
                projection: None,
            };
            commit.transaction = commit.rewrite_transaction()?;
            commit.validate()?;
            let authority_bytes: Arc<[u8]> = encode_native(&commit, NATIVE_CONTROL_BYTES)?.into();
            checkpoint.install_rewrite_proof(&authority_bytes, &image_bytes)?;
            checkpoint.validate()?;
            checkpoint.matches_history(after)?;
            let mut pending = NativePendingProtection {
                transaction: Some(commit.transaction.clone()),
                ..Default::default()
            };
            pending
                .dependencies
                .extend(checkpoint.blobs.keys().cloned());
            pending.dependencies.extend([
                digest(&checkpoint.bytes),
                digest(&image_bytes),
                digest(&authority_bytes),
            ]);
            let write = NativeRewriteWrite {
                commit,
                authority_bytes,
                checkpoint: Arc::new(checkpoint),
                image_bytes,
                pending,
            };
            write.validate()?;
            Ok(write)
        }
    }

    impl NativeCheckpoint {
        pub fn empty_projection_input(
            lineage: String,
            history: &[ConversationItem],
        ) -> Result<Self, NativeUnavailable> {
            let source = NativeSource {
                schema_version: 1,
                lineage: lineage.clone(),
                source_revision: 1,
                producing_bindings: Vec::new(),
                responses: Vec::new(),
                ordered_blocks: Vec::new(),
                eligible_snapshots: Vec::new(),
                older_sources: Vec::new(),
            };
            let active = NativeActive::default();
            let identity = NativeIdentityExtension::Revision1Unknown;
            let mut blobs = BTreeMap::new();
            let mut blob_kinds = BTreeMap::new();
            let source_ref = add_blob(
                &mut blobs,
                &mut blob_kinds,
                "source",
                source_encoding(&source, &identity)?,
            )?;
            let active_ref = add_json(
                &mut blobs,
                &mut blob_kinds,
                "active",
                &active,
                NATIVE_ACTIVE_BYTES,
            )?;
            let ledger = NativeLedger {
                source_digest: source_ref.digest.clone(),
                active_digest: active_ref.digest.clone(),
                ..Default::default()
            };
            let ledger_ref = add_blob(
                &mut blobs,
                &mut blob_kinds,
                "ledger",
                ledger_encoding(&ledger, &identity)?,
            )?;
            let record = NativeSearchHistoryV1 {
                schema_version: 1,
                policy_revision: 1,
                reader_floor: 1,
                limits_revision: 1,
                lineage: NativeLineage {
                    id: lineage,
                    source_revision: 1,
                    source_digest: source_ref.digest.clone(),
                },
                generation: 0,
                high_water: 0,
                source: source_ref,
                active: active_ref,
                ledger: ledger_ref,
                history_boundary: history_boundary(history)?,
                exchange_snapshot: None,
                previous_checkpoint: None,
                capacity: BTreeMap::new(),
            };
            let bytes = encode_native(&record, NATIVE_CONTROL_BYTES)?.into();
            Ok(Self {
                record,
                source,
                active,
                ledger,
                identity,
                messages_metadata: NativeMessagesMetadataState::LegacyUnrecorded,
                bytes,
                blobs,
                blob_kinds,
                compound_proof: None,
                rewrite_proof: None,
                authority_digest: None,
                legacy_anchor: None,
                compound_lineage: false,
            })
        }

        fn is_empty_projection_input(&self) -> bool {
            self.record.generation == 0
                && self.record.high_water == 0
                && self.record.previous_checkpoint.is_none()
                && self.source.producing_bindings.is_empty()
                && self.source.responses.is_empty()
                && self.source.ordered_blocks.is_empty()
                && self.source.eligible_snapshots.is_empty()
                && self.source.older_sources.is_empty()
                && self.ledger.groups.is_empty()
                && self.ledger.accounting.is_empty()
                && self.ledger.usage.is_empty()
                && self.ledger.observations.is_empty()
                && self.ledger.transitions.is_empty()
                && self.active.view_links.is_empty()
                && self.active.dispositions.is_empty()
        }
    }

    /// Owns a lease until its reply is consumed by the requesting handle.
    #[derive(Debug)]
    pub struct NativeCaptureReply {
        pub(crate) lease: Option<NativeCaptureLease>,
    }

    impl Drop for NativeCaptureReply {
        fn drop(&mut self) {
            if let Some(lease) = &self.lease {
                lease.finish();
            }
        }
    }

    pub(crate) fn approved_receipt_id(receipt: &str) -> Result<(), NativeUnavailable> {
        // Offline catalog entry. A nonempty id is not approval.
        if receipt != "offline-approved" {
            return Err(NativeUnavailable::InvalidReference);
        }
        Ok(())
    }

    pub(crate) fn known_producing_origin(origin: &serde_json::Value) -> Result<(), NativeUnavailable> {
        let object = origin.as_object().ok_or(NativeUnavailable::InvalidReference)?;
        if object.len() != 5 {
            return Err(NativeUnavailable::InvalidReference);
        }
        if object.get("status").and_then(serde_json::Value::as_str) != Some("Known")
            || object.get("version").and_then(serde_json::Value::as_i64) != Some(1)
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        for key in ["backend", "model", "endpoint_path"] {
            if object.get(key).and_then(serde_json::Value::as_str).is_none_or(str::is_empty) {
                return Err(NativeUnavailable::InvalidReference);
            }
        }
        Ok(())
    }

    pub(crate) struct NativeActorLease {
        pub capability: NativeCaptureLease,
        pub pending: Vec<Arc<NativeAttemptEvidence>>,
        pub admitted: bool,
        pub reserved_bytes: u64,
        pub inputs: Option<Arc<NativeEligibleInputs>>,
        pub publication: NativePrimaryPublication,
        pub primary_pending: Option<NativePrimaryPending>,
        pub primary_decision: Option<NativePrimaryDecision>,
        pub capture_failure: Option<NativeUnavailable>,
        /// Staged metadata for a failed/timed-out `Committed` resolve on this lease. Remains
        /// passive on `Inactive` rows and is promoted into `NativeActorState.unsettled_primary_commits`
        /// only when a `Selected` turn invokes `settle_native_primary_commit`.
        pub unsettled_primary_commit: Option<UnsettledPrimaryCommit>,
        /// Set when `resolve_native_primary(Committed)` was invoked on this lease and failed
        /// without a `primary_pending` (e.g. an `Inactive` turn whose capture write timed out
        /// before `record_response_items` and `PushToolResult`). Protects that in-process
        /// `Inactive` turn during `!selected` reloads until `PushToolResult` arrives, and is
        /// cleared when a `Selected` turn settles or rolls back the slice.
        pub passive_commit_attempted: bool,
        pub origin: Option<serde_json::Value>,
        pub receipt: Option<String>,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NativePrimaryPublication {
        Legacy,
        Deferred,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NativePrimaryDecision {
        Committed,
        Rejected,
    }

    impl NativePrimaryDecision {
        fn as_str(self) -> &'static str {
            match self {
                Self::Committed => "Committed",
                Self::Rejected => "Rejected",
            }
        }
    }

    #[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct NativePrimaryRecord {
        primary_resolution: String,
        request: String,
        lease: u64,
        attempt: u64,
        occurrence: u64,
        authorized_at_evidence: bool,
        intended_digest: String,
        ordinary_digest: String,
        intended_members: u64,
        ordinary_items: u64,
        observed_bytes: u64,
    }

    #[derive(Clone)]
    pub(crate) struct NativePrimaryPending {
        record: NativePrimaryRecord,
        source_digest: String,
        intended: Vec<NativeViewLink>,
        ordinary_digests: Vec<String>,
        history_start: u64,
    }

    impl NativePrimaryPending {
        pub(crate) fn authorized(&self) -> bool {
            self.record.authorized_at_evidence
        }
        pub(crate) fn attempt(&self) -> u64 {
            self.record.attempt
        }
        pub(crate) fn occurrence(&self) -> u64 {
            self.record.occurrence
        }
        pub(crate) fn history_start(&self) -> u64 {
            self.history_start
        }
        pub(crate) fn ordinary_digests(&self) -> &[String] {
            &self.ordinary_digests
        }
    }

    pub fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    pub fn history_boundary(
        items: &[ConversationItem],
    ) -> Result<NativeHistoryBoundary, NativeUnavailable> {
        // The ordinary history is hashed but is not copied into the native source partition.
        struct HashWriter(Sha256);
        impl std::io::Write for HashWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = HashWriter(Sha256::new());
        serde_json::to_writer(&mut writer, items).map_err(|_| NativeUnavailable::Fidelity)?;
        Ok(NativeHistoryBoundary {
            items: items.len() as u64,
            digest: format!("{:x}", writer.0.finalize()),
        })
    }

    fn blob_resource(kind: &str) -> Result<NativeResource, NativeUnavailable> {
        match kind {
            "raw_block" | "partial_input_json" | "producing_binding" | "eligible_schema"
            | "eligible_snapshot" | "source" => Ok(NativeResource::SourceBytes),
            "active" => Ok(NativeResource::ActiveBytes),
            "ledger" => Ok(NativeResource::LedgerBytes),
            "snapshot" | "snapshot_body" => Ok(NativeResource::SnapshotBytes),
            "checkpoint" => Ok(NativeResource::ControlBytes),
            _ => Err(NativeUnavailable::UnsupportedVersion),
        }
    }

    fn blob_limit(kind: &str) -> Result<u64, NativeUnavailable> {
        Ok(match kind {
            "raw_block" | "partial_input_json" => NATIVE_BLOCK_BYTES,
            "snapshot_body" => NATIVE_SNAPSHOT_PAYLOAD_BYTES,
            _ => blob_resource(kind)?.ceiling(),
        })
    }

    fn partition_bytes(
        blobs: &BTreeMap<String, Arc<[u8]>>,
        kinds: &BTreeMap<String, String>,
        resource: NativeResource,
    ) -> Result<u64, NativeUnavailable> {
        blobs.iter().try_fold(0u64, |bytes, (key, value)| {
            let kind = kinds.get(key).ok_or(NativeUnavailable::InvalidReference)?;
            if blob_resource(kind)? == resource {
                resource.admit(bytes, value.len() as u64)
            } else {
                Ok(bytes)
            }
        })
    }

    fn reserve_blob(
        blobs: &BTreeMap<String, Arc<[u8]>>,
        kinds: &BTreeMap<String, String>,
        kind: &str,
        bytes: u64,
    ) -> Result<(), NativeUnavailable> {
        if bytes > blob_limit(kind)? {
            return Err(NativeUnavailable::Capacity);
        }
        let resource = blob_resource(kind)?;
        resource.admit(partition_bytes(blobs, kinds, resource)?, bytes)?;
        Ok(())
    }

    fn add_blob(
        blobs: &mut BTreeMap<String, Arc<[u8]>>,
        kinds: &mut BTreeMap<String, String>,
        kind: &str,
        bytes: Vec<u8>,
    ) -> Result<NativeBlobRef, NativeUnavailable> {
        let reference = NativeBlobRef {
            kind: kind.into(),
            byte_len: bytes.len() as u64,
            digest: digest(&bytes),
        };
        if let Some(old) = blobs.get(&reference.digest) {
            if old.as_ref() != bytes.as_slice()
                || kinds.get(&reference.digest).map(String::as_str) != Some(kind)
            {
                return Err(NativeUnavailable::InvalidReference);
            }
        } else {
            reserve_blob(blobs, kinds, kind, reference.byte_len)?;
            kinds.insert(reference.digest.clone(), kind.into());
            blobs.insert(reference.digest.clone(), bytes.into());
        }
        Ok(reference)
    }

    fn add_raw_blob(
        blobs: &mut BTreeMap<String, Arc<[u8]>>,
        kinds: &mut BTreeMap<String, String>,
        kind: &str,
        bytes: &[u8],
    ) -> Result<NativeBlobRef, NativeUnavailable> {
        let hash = digest(bytes);
        if let Some(old) = blobs.get(&hash) {
            if old.as_ref() != bytes || kinds.get(&hash).map(String::as_str) != Some(kind) {
                return Err(NativeUnavailable::InvalidReference);
            }
            return Ok(NativeBlobRef {
                kind: kind.into(),
                byte_len: bytes.len() as u64,
                digest: hash,
            });
        }
        reserve_blob(blobs, kinds, kind, bytes.len() as u64)?;
        add_blob(blobs, kinds, kind, bytes.to_vec())
    }

    fn add_json<T: Serialize>(
        blobs: &mut BTreeMap<String, Arc<[u8]>>,
        kinds: &mut BTreeMap<String, String>,
        kind: &str,
        value: &T,
        limit: u64,
    ) -> Result<NativeBlobRef, NativeUnavailable> {
        let length = native_encoded_len(value, limit)?;
        struct HashWriter(Sha256);
        impl std::io::Write for HashWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut hash = HashWriter(Sha256::new());
        serde_json::to_writer(&mut hash, value).map_err(|_| NativeUnavailable::Fidelity)?;
        let key = format!("{:x}", hash.0.finalize());
        if !blobs.contains_key(&key) {
            reserve_blob(blobs, kinds, kind, length)?;
        }
        add_blob(blobs, kinds, kind, encode_native(value, limit)?)
    }

    fn read_blob(
        reference: &NativeBlobRef,
        blobs: &mut BTreeMap<String, Arc<[u8]>>,
        kinds: &mut BTreeMap<String, String>,
        load: &mut impl FnMut(&NativeBlobRef) -> Result<Vec<u8>, NativeUnavailable>,
    ) -> Result<Arc<[u8]>, NativeUnavailable> {
        if reference.digest.len() != 64
            || !reference
                .digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        if let Some(bytes) = blobs.get(&reference.digest) {
            if bytes.len() as u64 != reference.byte_len
                || kinds.get(&reference.digest) != Some(&reference.kind)
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            return Ok(bytes.clone());
        }
        reserve_blob(blobs, kinds, &reference.kind, reference.byte_len)?;
        let bytes = load(reference)?;
        if bytes.len() as u64 != reference.byte_len || digest(&bytes) != reference.digest {
            return Err(NativeUnavailable::InvalidReference);
        }
        let bytes: Arc<[u8]> = bytes.into();
        kinds.insert(reference.digest.clone(), reference.kind.clone());
        blobs.insert(reference.digest.clone(), bytes.clone());
        Ok(bytes)
    }

    fn check_record(record: &NativeSearchHistoryV1) -> Result<(), NativeUnavailable> {
        if !matches!(
            (
                record.schema_version,
                record.policy_revision,
                record.reader_floor,
                record.limits_revision
            ),
            (1, 1, 1, 1) | (2, 1, 2, 1) | (3, 1, 3, 2)
        ) || record.generation == 0
            || record.high_water != record.generation
        {
            return Err(NativeUnavailable::UnsupportedVersion);
        }
        if record.lineage.id.is_empty()
            || record.source.kind != "source"
            || record.active.kind != "active"
            || record.ledger.kind != "ledger"
            || record.source.digest != record.lineage.source_digest
            || record
                .exchange_snapshot
                .as_ref()
                .is_some_and(|r| r.kind != "snapshot")
            || record
                .previous_checkpoint
                .as_ref()
                .is_some_and(|r| r.kind != "checkpoint")
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        Ok(())
    }

    fn source_parts(
        bytes: &[u8],
    ) -> Result<(NativeSource, Option<Vec<NativeEligibleMemberLink>>), NativeUnavailable> {
        NativeResource::SourceBytes.admit(bytes.len() as u64, 0)?;
        let version = serde_json::from_slice::<serde_json::Value>(bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?["schema_version"]
            .as_u64();
        match version {
            Some(1) => serde_json::from_slice::<NativeSource>(bytes)
                .map(|source| (source, None))
                .map_err(|_| NativeUnavailable::InvalidReference),
            Some(2) => serde_json::from_slice::<NativeSourceV2>(bytes)
                .map(|source| {
                    let (source, links) = source.into_parts();
                    (source, Some(links))
                })
                .map_err(|_| NativeUnavailable::InvalidReference),
            Some(3) => serde_json::from_slice::<NativeSourceV3>(bytes)
                .map(|source| {
                    let (source, links) = source.into_parts();
                    (source, Some(links))
                })
                .map_err(|_| NativeUnavailable::InvalidReference),
            _ => Err(NativeUnavailable::UnsupportedVersion),
        }
    }

    fn ledger_parts(
        bytes: &[u8],
        links: Option<Vec<NativeEligibleMemberLink>>,
    ) -> Result<(NativeLedger, NativeIdentityExtension), NativeUnavailable> {
        NativeResource::LedgerBytes.admit(bytes.len() as u64, 0)?;
        match links {
            None => serde_json::from_slice::<NativeLedger>(bytes)
                .map(|ledger| (ledger, NativeIdentityExtension::Revision1Unknown))
                .map_err(|_| NativeUnavailable::InvalidReference),
            Some(eligible_member_links) => serde_json::from_slice::<NativeLedgerV2>(bytes)
                .map(|wire| {
                    let (ledger, eligible_member_accounting) = wire.into_parts();
                    (
                        ledger,
                        NativeIdentityExtension::Revision2 {
                            eligible_member_links,
                            eligible_member_accounting,
                        },
                    )
                })
                .map_err(|_| NativeUnavailable::InvalidReference),
        }
    }

    fn source_encoding(
        source: &NativeSource,
        identity: &NativeIdentityExtension,
    ) -> Result<Vec<u8>, NativeUnavailable> {
        match identity {
            NativeIdentityExtension::Revision1Unknown => encode_native(source, NATIVE_SOURCE_BYTES),
            NativeIdentityExtension::Revision2 {
                eligible_member_links,
                ..
            } => encode_native(
                &NativeSourceV2::from_parts(source.clone(), eligible_member_links.clone()),
                NATIVE_SOURCE_BYTES,
            ),
        }
    }

    fn ledger_encoding(
        ledger: &NativeLedger,
        identity: &NativeIdentityExtension,
    ) -> Result<Vec<u8>, NativeUnavailable> {
        match identity {
            NativeIdentityExtension::Revision1Unknown => encode_native(ledger, NATIVE_LEDGER_BYTES),
            NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            } => encode_native(
                &NativeLedgerV2::from_parts(ledger.clone(), eligible_member_accounting.clone()),
                NATIVE_LEDGER_BYTES,
            ),
        }
    }

    #[derive(Serialize)]
    struct NativeSourceV3View<'a> {
        #[serde(flatten)]
        source: &'a NativeSource,
        eligible_member_links: &'a [NativeEligibleMemberLink],
    }

    #[derive(Serialize)]
    struct NativeLedgerV3View<'a, T: Serialize> {
        #[serde(flatten)]
        ledger: &'a NativeLedger,
        eligible_member_accounting: &'a [NativeEligibleMemberAccounting],
        messages_response_metadata: T,
    }

    fn messages_rows(state: &NativeMessagesMetadataState) -> &[NativeMessagesResponseMetadata] {
        match state {
            NativeMessagesMetadataState::LegacyUnrecorded => &[],
            NativeMessagesMetadataState::Revision3 {
                messages_response_metadata,
            } => messages_response_metadata,
        }
    }

    fn source_profile_encoding(
        source: &NativeSource,
        identity: &NativeIdentityExtension,
    ) -> Result<Vec<u8>, NativeUnavailable> {
        if source.schema_version != 3 {
            return source_encoding(source, identity);
        }
        let NativeIdentityExtension::Revision2 {
            eligible_member_links,
            ..
        } = identity
        else {
            return Err(NativeUnavailable::InvalidReference);
        };
        encode_native(
            &NativeSourceV3View {
                source,
                eligible_member_links,
            },
            NATIVE_SOURCE_BYTES,
        )
    }

    fn ledger_profile_encoding(
        ledger: &NativeLedger,
        identity: &NativeIdentityExtension,
        metadata: &NativeMessagesMetadataState,
    ) -> Result<Vec<u8>, NativeUnavailable> {
        match metadata {
            NativeMessagesMetadataState::LegacyUnrecorded => ledger_encoding(ledger, identity),
            NativeMessagesMetadataState::Revision3 {
                messages_response_metadata,
            } => {
                let NativeIdentityExtension::Revision2 {
                    eligible_member_accounting,
                    ..
                } = identity
                else {
                    return Err(NativeUnavailable::InvalidReference);
                };
                encode_native(
                    &NativeLedgerV3View {
                        ledger,
                        eligible_member_accounting,
                        messages_response_metadata,
                    },
                    NATIVE_LEDGER_BYTES,
                )
            }
        }
    }

    fn ledger_profile_parts(
        schema: u32,
        bytes: &[u8],
        links: Option<Vec<NativeEligibleMemberLink>>,
    ) -> Result<
        (
            NativeLedger,
            NativeIdentityExtension,
            NativeMessagesMetadataState,
        ),
        NativeUnavailable,
    > {
        if schema != 3 {
            let (ledger, identity) = ledger_parts(bytes, links)?;
            return Ok((
                ledger,
                identity,
                NativeMessagesMetadataState::LegacyUnrecorded,
            ));
        }
        NativeResource::LedgerBytes.admit(bytes.len() as u64, 0)?;
        let eligible_member_links = links.ok_or(NativeUnavailable::InvalidReference)?;
        let wire: NativeLedgerV3 =
            serde_json::from_slice(bytes).map_err(|_| NativeUnavailable::InvalidReference)?;
        let (ledger, eligible_member_accounting, messages_response_metadata) = wire.into_parts();
        Ok((
            ledger,
            NativeIdentityExtension::Revision2 {
                eligible_member_links,
                eligible_member_accounting,
            },
            NativeMessagesMetadataState::Revision3 {
                messages_response_metadata,
            },
        ))
    }

    fn messages_key(usage: &NativeResponseAccounting) -> NativeMessagesResponseKey {
        NativeMessagesResponseKey {
            request: usage.request.clone(),
            lease: usage.lease,
            attempt: usage.attempt,
            response_occurrence: usage.response_occurrence,
            continuation: usage.continuation,
        }
    }

    #[derive(Serialize)]
    struct NativeMessagesKeyView<'a> {
        request: &'a str,
        lease: u64,
        attempt: u64,
        response_occurrence: Option<u64>,
        continuation: u64,
    }

    #[derive(Serialize)]
    struct NativeMessagesEntryView<'a> {
        key: NativeMessagesKeyView<'a>,
        capture: &'a NativeMessagesCapture,
    }

    struct NativeMessagesPrefixView<'a>(Option<&'a NativeCheckpoint>);
    impl Serialize for NativeMessagesPrefixView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;
            let mut seq = serializer.serialize_seq(None)?;
            if let Some(previous) = self.0 {
                match &previous.messages_metadata {
                    NativeMessagesMetadataState::Revision3 {
                        messages_response_metadata,
                    } => {
                        for entry in messages_response_metadata {
                            seq.serialize_element(entry)?;
                        }
                    }
                    NativeMessagesMetadataState::LegacyUnrecorded => {
                        let capture = NativeMessagesCapture::LegacyUnrecorded {
                            source_schema: previous.record.schema_version,
                        };
                        for usage in &previous.ledger.usage {
                            seq.serialize_element(&NativeMessagesEntryView {
                                key: NativeMessagesKeyView {
                                    request: &usage.request,
                                    lease: usage.lease,
                                    attempt: usage.attempt,
                                    response_occurrence: usage.response_occurrence,
                                    continuation: usage.continuation,
                                },
                                capture: &capture,
                            })?;
                        }
                    }
                }
            }
            seq.end()
        }
    }

    fn messages_preflight(
        previous: Option<&NativeCheckpoint>,
        lease: &NativeCaptureLease,
        attempts: &[Arc<NativeAttemptEvidence>],
        publication: NativePrimaryPublication,
        joins: &BTreeMap<(u64, usize), String>,
    ) -> Result<bool, NativeUnavailable> {
        let v3 = previous.is_some_and(|previous| previous.record.schema_version == 3)
            || attempts
                .iter()
                .any(|attempt| attempt.messages_metadata.is_observed());
        if !v3 {
            return Ok(false);
        }
        let mut members = previous.map_or(Ok(0), |previous| {
            NativeCheckpoint::ledger_profile_members(
                &previous.ledger,
                &previous.identity,
                &previous.messages_metadata,
            )
        })?;
        if let Some(previous) = previous {
            if matches!(
                previous.messages_metadata,
                NativeMessagesMetadataState::LegacyUnrecorded
            ) {
                members = NativeResource::LedgerMembers
                    .admit(members, previous.ledger.usage.len() as u64)?;
            }
            if matches!(previous.identity, NativeIdentityExtension::Revision1Unknown) {
                members = NativeResource::LedgerMembers
                    .admit(members, previous.eligible_members()?.len() as u64)?;
            }
        }
        let mut metadata_bytes =
            native_encoded_len(&NativeMessagesPrefixView(previous), NATIVE_LEDGER_BYTES)?;
        let mut charge = metadata_bytes;
        let mut next_response =
            previous.map_or(0, |previous| previous.source.responses.len() as u64);
        let mut new_entries = 0u64;
        for attempt in attempts {
            if matches!(
                attempt.messages_metadata,
                NativeMessagesCapture::LegacyUnrecorded { .. }
            ) {
                return Err(NativeUnavailable::InvalidReference);
            }
            native_encoded_len(attempt.as_ref(), NATIVE_RESPONSE_BYTES)?;
            let observation_digest = {
                struct Hash(sha2::Sha256);
                impl std::io::Write for Hash {
                    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                        self.0.update(bytes);
                        Ok(bytes.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }
                let mut hash = Hash(sha2::Sha256::new());
                serde_json::to_writer(&mut hash, attempt.as_ref())
                    .map_err(|_| NativeUnavailable::Fidelity)?;
                format!("{:x}", hash.0.finalize())
            };
            if let Some(old) = previous.and_then(|previous| {
                previous.ledger.observations.iter().find(|old| {
                    old.request == lease.request()
                        && old.lease == lease.ordinal()
                        && old.attempt == attempt.attempt
                })
            }) {
                if old.digest != observation_digest {
                    return Err(NativeUnavailable::ConflictingObservation);
                }
                continue;
            }
            attempt.messages_metadata.validate(
                &attempt.usage,
                &attempt.source_stop_reason,
                &attempt.status,
                attempt.stream_complete,
            )?;
            let response_occurrence =
                (attempt.response_started && attempt.admitted).then_some(next_response);
            if response_occurrence.is_some() {
                next_response += 1;
            }
            let entry = NativeMessagesEntryView {
                key: NativeMessagesKeyView {
                    request: lease.request(),
                    lease: lease.ordinal(),
                    attempt: attempt.attempt,
                    response_occurrence,
                    continuation: 0,
                },
                capture: &attempt.messages_metadata,
            };
            let bytes = native_encoded_len(&entry, NATIVE_RESPONSE_BYTES)?;
            metadata_bytes = NativeResource::LedgerBytes.admit(
                metadata_bytes,
                bytes
                    + u64::from(
                        new_entries > 0
                            || previous.is_some_and(|previous| !previous.ledger.usage.is_empty()),
                    ),
            )?;
            charge = charge
                .checked_add(bytes.checked_mul(4).ok_or(NativeUnavailable::Capacity)?)
                .ok_or(NativeUnavailable::Capacity)?;
            new_entries += 1;
            members = NativeResource::LedgerMembers
                .admit(members, attempt.messages_metadata.member_count()?)?;
            members =
                NativeResource::LedgerMembers.admit(members, attempt.blocks.len() as u64 + 2)?;
            NativeResource::ResponseBlocks.admit(attempt.blocks.len() as u64, 0)?;
            let mut discoveries = Vec::new();
            let mut raw_bytes = 0;
            for block in &attempt.blocks {
                NativeResource::BlockBytes.admit(block.raw.len() as u64, 0)?;
                raw_bytes =
                    NativeResource::ResponseBytes.admit(raw_bytes, block.raw.len() as u64)?;
                let raw: serde_json::Value =
                    serde_json::from_str(&block.raw).map_err(|_| NativeUnavailable::Fidelity)?;
                members = NativeResource::LedgerMembers
                    .admit(members, native_candidate_references(&raw)?.len() as u64)?;
                if raw.get("type").and_then(serde_json::Value::as_str) == Some("tool_use") {
                    members = NativeResource::LedgerMembers.admit(members, 1)?;
                }
                if let Ok(item) =
                    xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw)
                {
                    discoveries.push(item);
                }
            }
            NativeResource::ResponseBytes.admit(raw_bytes, bytes)?;
            let abandoned = xai_grok_sampling_types::tool_search::call_id_groups(&discoveries).iter().enumerate().any(|(ordinal, group)|
                !joins.contains_key(&(attempt.attempt, ordinal))
                    && !(group.iter().any(|index| discoveries[*index].kind() == xai_grok_sampling_types::tool_search::ToolSearchKind::ServerToolUse)
                        && group.iter().any(|index| discoveries[*index].kind() == xai_grok_sampling_types::tool_search::ToolSearchKind::ToolSearchToolResult)
                        || attempt.status == NativeResponseStatus::Accepted && attempt.source_stop_reason.as_deref() == Some("tool_use")));
            if matches!(attempt.status, NativeResponseStatus::PartialTerminal(_)) || abandoned {
                members = NativeResource::LedgerMembers.admit(members, 1)?;
            }
            if publication == NativePrimaryPublication::Deferred
                && attempt.status == NativeResponseStatus::Accepted
            {
                members = NativeResource::LedgerMembers.admit(members, 1)?;
            }
        }
        NativeResource::LedgerMembers.admit(members, 0)?;
        if let Some(previous) = previous {
            NativeResource::LedgerBytes
                .admit(previous.role_bytes()?.ledger_bytes, metadata_bytes)?;
        }
        let prepaid_capacity = !attempts.is_empty()
            && attempts.iter().all(|attempt| {
                attempt.messages_metadata.is_observed()
                    && attempt.status
                        == NativeResponseStatus::PartialTerminal(NativeUnavailable::Capacity)
            })
            && matches!(lease.reserve(0), Err(NativeUnavailable::Capacity));
        if lease.is_finished() {
            lease.reserve_generation()?;
        } else if !prepaid_capacity {
            lease.reserve(charge)?;
        }
        Ok(true)
    }

    fn messages_response_bytes(
        state: &NativeMessagesMetadataState,
        response: u64,
    ) -> Result<u64, NativeUnavailable> {
        let mut bytes = 0u64;
        for entry in messages_rows(state)
            .iter()
            .filter(|entry| entry.key.response_occurrence == Some(response))
        {
            bytes = NativeResource::ResponseBytes
                .admit(bytes, native_encoded_len(entry, NATIVE_RESPONSE_BYTES)?)?;
        }
        Ok(bytes)
    }

    fn identity_links(identity: &NativeIdentityExtension) -> &[NativeEligibleMemberLink] {
        match identity {
            NativeIdentityExtension::Revision1Unknown => &[],
            NativeIdentityExtension::Revision2 {
                eligible_member_links,
                ..
            } => eligible_member_links,
        }
    }

    fn identity_accounting(
        identity: &NativeIdentityExtension,
    ) -> &[NativeEligibleMemberAccounting] {
        match identity {
            NativeIdentityExtension::Revision1Unknown => &[],
            NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            } => eligible_member_accounting,
        }
    }

    fn member_coordinate(
        parent: &NativeSourceCoordinate,
        ordinal: usize,
    ) -> Result<NativeSourceCoordinate, NativeUnavailable> {
        let mut coordinate = parent.clone();
        coordinate.submember =
            Some(u64::try_from(ordinal).map_err(|_| NativeUnavailable::Capacity)?);
        Ok(coordinate)
    }

    impl NativeCheckpoint {
        /// Legacy records expose explicit Unknown members, never scalar-derived backing.
        pub fn eligible_members(&self) -> Result<Vec<NativeEligibleMemberLink>, NativeUnavailable> {
            if let NativeIdentityExtension::Revision2 {
                eligible_member_links,
                ..
            } = &self.identity
            {
                return Ok(eligible_member_links.clone());
            }
            let mut links = Vec::new();
            for block in &self.source.ordered_blocks {
                let raw: serde_json::Value = serde_json::from_slice(
                    self.blobs
                        .get(&block.block.digest)
                        .ok_or(NativeUnavailable::InvalidReference)?,
                )
                .map_err(|_| NativeUnavailable::Fidelity)?;
                for (ordinal, _) in native_candidate_references(&raw)?.iter().enumerate() {
                    NativeResource::LedgerMembers.admit(links.len() as u64, 1)?;
                    links.push(NativeEligibleMemberLink {
                        source: member_coordinate(&block.coordinates, ordinal)?,
                        identity: NativeEligibleMemberIdentity::Unavailable {
                            reason: NativeUnavailable::UnknownIdentity,
                        },
                    });
                }
            }
            Ok(links)
        }
    }

    fn reference_matches(
        snapshot: &NativeEligibleSnapshot,
        schema: &[u8],
        leaf: &NativeCandidateReference<'_>,
    ) -> Result<bool, NativeUnavailable> {
        let NativeCandidateReference::Tool {
            namespace,
            name,
            declaration,
        } = leaf
        else {
            return Ok(false);
        };
        let qualified = if snapshot.namespace_kind == NativeNamespaceKind::Mcp {
            format!("{}__{}", snapshot.qualified_namespace, snapshot.child_name)
        } else {
            snapshot.child_name.clone()
        };
        let names_match = match namespace {
            Some(namespace) => {
                *namespace == snapshot.qualified_namespace && *name == snapshot.child_name
            }
            None => *name == qualified,
        };
        if !names_match {
            return Ok(false);
        }
        if let Some(declaration) = declaration {
            let parameters = declaration
                .get("parameters")
                .ok_or(NativeUnavailable::UnknownIdentity)?;
            if encode_native(parameters, NATIVE_SOURCE_BYTES)?.as_slice() != schema {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn client_reference<'a>(
        raw: &'a [serde_json::Value],
        at: usize,
        join: &str,
    ) -> Result<NativeCandidateReference<'a>, NativeUnavailable> {
        let mut found = None;
        for value in raw.get(..at).ok_or(NativeUnavailable::InvalidReference)? {
            let matches = match value.get("type").and_then(serde_json::Value::as_str) {
                Some("tool_use") => {
                    value.get("id").and_then(serde_json::Value::as_str) == Some(join)
                }
                Some("function_call") => {
                    value.get("call_id").and_then(serde_json::Value::as_str) == Some(join)
                }
                _ => false,
            };
            if matches {
                if found.is_some() {
                    return Err(NativeUnavailable::UnknownIdentity);
                }
                let leaves = native_candidate_references(value)?;
                if leaves.len() != 1 {
                    return Err(NativeUnavailable::UnknownIdentity);
                }
                found = leaves.into_iter().next();
            }
        }
        found.ok_or(NativeUnavailable::UnknownIdentity)
    }

    impl NativeCheckpoint {
        pub fn decode(
            bytes: Vec<u8>,
            load: impl FnMut(&NativeBlobRef) -> Result<Vec<u8>, NativeUnavailable>,
        ) -> Result<Self, NativeUnavailable> {
            Self::decode_impl(bytes, None, None, load)
        }

        /// Decodes a checkpoint a `Rewrite` compound wrote, under that commit.
        pub fn decode_with_rewrite_proof(
            bytes: Vec<u8>,
            authority_bytes: &[u8],
            image_bytes: &[u8],
            load: impl FnMut(&NativeBlobRef) -> Result<Vec<u8>, NativeUnavailable>,
        ) -> Result<Self, NativeUnavailable> {
            Self::decode_impl(bytes, None, Some((authority_bytes, image_bytes)), load)
        }

        pub fn decode_with_compound_proof(
            bytes: Vec<u8>,
            proof: NativeCompoundProofInput,
            load: impl FnMut(&NativeBlobRef) -> Result<Vec<u8>, NativeUnavailable>,
        ) -> Result<Self, NativeUnavailable> {
            Self::decode_impl(bytes, Some(proof), None, load)
        }

        fn decode_impl(
            bytes: Vec<u8>,
            proof: Option<NativeCompoundProofInput>,
            rewrite: Option<(&[u8], &[u8])>,
            mut load: impl FnMut(&NativeBlobRef) -> Result<Vec<u8>, NativeUnavailable>,
        ) -> Result<Self, NativeUnavailable> {
            NativeResource::ControlBytes.admit(bytes.len() as u64, 0)?;
            let record: NativeSearchHistoryV1 = serde_json::from_slice(&bytes)
                .map_err(|_| NativeUnavailable::UnsupportedVersion)?;
            check_record(&record)?;
            let mut blobs = BTreeMap::new();
            let mut blob_kinds = BTreeMap::new();
            let mut queue = std::collections::VecDeque::new();
            let enqueue_record =
                |record: &NativeSearchHistoryV1, queue: &mut std::collections::VecDeque<_>| {
                    for reference in [&record.source, &record.active, &record.ledger]
                        .into_iter()
                        .chain(record.exchange_snapshot.as_ref())
                        .chain(record.previous_checkpoint.as_ref())
                    {
                        queue.push_back((
                            reference.clone(),
                            record.generation,
                            record.lineage.source_revision,
                        ));
                    }
                };
            enqueue_record(&record, &mut queue);
            while let Some((reference, generation, revision)) = queue.pop_front() {
                let seen = blobs.contains_key(&reference.digest);
                let payload = read_blob(&reference, &mut blobs, &mut blob_kinds, &mut load)?;
                match reference.kind.as_str() {
                    "checkpoint" => {
                        let older: NativeSearchHistoryV1 = serde_json::from_slice(&payload)
                            .map_err(|_| NativeUnavailable::InvalidReference)?;
                        check_record(&older)?;
                        if older.generation >= generation || older.lineage.id != record.lineage.id {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        if !seen {
                            enqueue_record(&older, &mut queue);
                        }
                    }
                    "source" => {
                        let (source, links) = source_parts(&payload)?;
                        if source.schema_version > record.schema_version
                            || source.lineage != record.lineage.id
                            || source.source_revision == 0
                            || source.source_revision > revision
                        {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        if !seen {
                            for link in links.as_deref().unwrap_or_default() {
                                if let NativeEligibleMemberIdentity::Backed { eligible_ref } =
                                    &link.identity
                                {
                                    if eligible_ref.kind != "eligible_snapshot"
                                        || !source.eligible_snapshots.contains(eligible_ref)
                                    {
                                        return Err(NativeUnavailable::InvalidReference);
                                    }
                                    queue.push_back((
                                        eligible_ref.clone(),
                                        generation,
                                        source.source_revision,
                                    ));
                                }
                            }
                            for block in &source.ordered_blocks {
                                if block.block.kind != "raw_block"
                                    || block
                                        .partial
                                        .as_ref()
                                        .is_some_and(|r| r.kind != "partial_input_json")
                                {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                for reference in std::iter::once(&block.block)
                                    .chain(block.partial.as_ref())
                                    .chain(block.eligible_ref.as_ref())
                                {
                                    queue.push_back((
                                        reference.clone(),
                                        generation,
                                        source.source_revision,
                                    ));
                                }
                            }
                            for binding in &source.producing_bindings {
                                if binding.origin_ref.kind != "producing_binding" {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                queue.push_back((
                                    binding.origin_ref.clone(),
                                    generation,
                                    source.source_revision,
                                ));
                            }
                            for identity in &source.eligible_snapshots {
                                if identity.kind != "eligible_snapshot" {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                queue.push_back((
                                    identity.clone(),
                                    generation,
                                    source.source_revision,
                                ));
                            }
                            for older in &source.older_sources {
                                if older.kind != "source" {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                queue.push_back((
                                    older.clone(),
                                    generation,
                                    source.source_revision - 1,
                                ));
                            }
                        }
                    }
                    "snapshot" if !seen => {
                        let snapshot: NativeSnapshot = serde_json::from_slice(&payload)
                            .map_err(|_| NativeUnavailable::InvalidReference)?;
                        if snapshot.body.kind != "snapshot_body"
                            || snapshot.binding.kind != "producing_binding"
                        {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        queue.push_back((snapshot.body, generation, revision));
                        queue.push_back((snapshot.binding, generation, revision));
                    }
                    "eligible_snapshot" if !seen => {
                        let identity: NativeEligibleSnapshot = serde_json::from_slice(&payload)
                            .map_err(|_| NativeUnavailable::InvalidReference)?;
                        if identity.version != 1
                            || identity.schema.kind != "eligible_schema"
                            || identity.binding.kind != "producing_binding"
                        {
                            return Err(NativeUnavailable::UnsupportedVersion);
                        }
                        queue.push_back((identity.schema, generation, revision));
                        queue.push_back((identity.binding, generation, revision));
                    }
                    _ => {}
                }
            }
            let parse = |reference: &NativeBlobRef| {
                blobs
                    .get(&reference.digest)
                    .ok_or(NativeUnavailable::InvalidReference)
            };
            let (source, links) = source_parts(parse(&record.source)?)?;
            let active: NativeActive = serde_json::from_slice(parse(&record.active)?)
                .map_err(|_| NativeUnavailable::InvalidReference)?;
            let (ledger, identity, messages_metadata) =
                ledger_profile_parts(source.schema_version, parse(&record.ledger)?, links)?;
            let mut checkpoint = Self {
                record,
                source,
                active,
                ledger,
                identity,
                messages_metadata,
                bytes: bytes.into(),
                blobs,
                blob_kinds,
                compound_proof: None,
                rewrite_proof: None,
                authority_digest: None,
                legacy_anchor: None,
                compound_lineage: false,
            };
            if let Some(proof) = proof {
                checkpoint.install_compound_proof(proof)?;
            }
            if let Some((authority_bytes, image_bytes)) = rewrite {
                checkpoint.install_rewrite_proof(authority_bytes, image_bytes)?;
            }
            checkpoint.validate()?;
            Ok(checkpoint)
        }

        pub fn matches_history(&self, items: &[ConversationItem]) -> Result<(), NativeUnavailable> {
            self.matches_pending_history(items)?;
            for link in &self.active.view_links {
                let index = usize::try_from(link.view_item.ok_or(NativeUnavailable::StaleHistory)?)
                    .map_err(|_| NativeUnavailable::StaleHistory)?;
                if items.get(index).is_none() {
                    return Err(NativeUnavailable::StaleHistory);
                }
            }
            Ok(())
        }

        /// Evidence precedes the ordinary response commit; missing new views are not readable yet.
        pub fn matches_pending_history(
            &self,
            items: &[ConversationItem],
        ) -> Result<(), NativeUnavailable> {
            let count = usize::try_from(self.record.history_boundary.items)
                .map_err(|_| NativeUnavailable::StaleHistory)?;
            let prefix = items.get(..count).ok_or(NativeUnavailable::StaleHistory)?;
            if history_boundary(prefix)? != self.record.history_boundary {
                return Err(NativeUnavailable::StaleHistory);
            }
            for link in &self.active.view_links {
                let index = usize::try_from(link.view_item.ok_or(NativeUnavailable::StaleHistory)?)
                    .map_err(|_| NativeUnavailable::StaleHistory)?;
                let expected = link
                    .view_digest
                    .as_ref()
                    .ok_or(NativeUnavailable::StaleHistory)?;
                if let Some(item) = items.get(index)
                    && history_boundary(std::slice::from_ref(item))?.digest != *expected
                {
                    return Err(NativeUnavailable::StaleHistory);
                }
            }
            Ok(())
        }
    }

    /// The Rejected-arm effects on one response, shared by `resolve_primary`'s
    /// non-Committed arm, its validator, and the kp-port-b cancel transition
    /// (add30 A(b)): its Waiting clients become Unavailable, its LivePending
    /// groups AbandonedPending, its exchange Terminal, and a Cancelled marker
    /// is inserted once.
    fn abandon_response_effects(
        lifecycle: &mut NativeLifecycle,
        groups: &mut [NativeGroupRecord],
        record: &NativePrimaryRecord,
        response_occurrence: u64,
    ) {
        for waiting in &mut lifecycle.waiting_clients {
            if waiting.source.response == record.occurrence
                && waiting.source.producing_binding == record.request
            {
                waiting.delivery = "Unavailable".into();
            }
        }
        // Join undo (formal addendum 2, lab 758dbc9; apex r4, lab 066ac14): a group this response
        // closed through a continuation join (members from another response plus this one's
        // result) goes back to LivePending with only its own members. This runs before the
        // abandon loop below: a restored group that still listed this response's member would be
        // flipped to AbandonedPending, and the next request could not re-join it.
        for group in groups.iter_mut() {
            let (joined, own): (Vec<_>, Vec<_>) = group
                .members
                .iter()
                .partition(|member| member.response == record.occurrence);
            if group.state == "Completed" && !joined.is_empty() && !own.is_empty() {
                group
                    .members
                    .retain(|member| member.response != record.occurrence);
                group.state = "LivePending".into();
                lifecycle
                    .groups
                    .insert(group.key.clone(), group.state.clone());
            }
        }
        for group in groups.iter_mut() {
            if group
                .members
                .iter()
                .any(|member| member.response == record.occurrence)
                && group.state == "LivePending"
            {
                group.state = "AbandonedPending".into();
                lifecycle
                    .groups
                    .insert(group.key.clone(), group.state.clone());
            }
        }
        lifecycle
            .exchanges
            .insert(record.request.clone(), "Terminal".into());
        lifecycle
            .terminal
            .entry(format!("{}:{}", record.request, record.attempt))
            .or_insert(NativeTerminalMarker {
                outcome: NativeUnavailable::Cancelled,
                last_accepted_response: Some(response_occurrence),
                observed_bytes: record.observed_bytes,
                failed_block: None,
            });
    }

    /// Why a Committed primary's client calls were answered synthetically.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NativeCancelResolution {
        UserCancelled,
        HarnessHalted,
    }

    impl NativeCancelResolution {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::UserCancelled => "UserCancelled",
                Self::HarnessHalted => "HarnessHalted",
            }
        }
    }

    /// One cancel transition record. `primary_records` skips it (no `primary_resolution`).
    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct NativeCancelRecord {
        cancel_resolution: String,
        request: String,
        lease: u64,
        attempt: u64,
        clients: Vec<String>,
    }

    fn cancel_record(value: &serde_json::Value) -> Result<Option<NativeCancelRecord>, NativeUnavailable> {
        if value.get("cancel_resolution").is_none() {
            return Ok(None);
        }
        let record: NativeCancelRecord = serde_json::from_value(value.clone())
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        if !matches!(record.cancel_resolution.as_str(), "UserCancelled" | "HarnessHalted")
            || record.request.is_empty()
            || record.clients.is_empty()
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        Ok(Some(record))
    }

    /// The Committed primary a cancel may close: its response must still hold a
    /// LivePending group and the given Waiting clients (add30 A(b)).
    fn cancel_target<'a>(
        records: &'a [(usize, NativePrimaryRecord)],
        lifecycle: &NativeLifecycle,
        groups: &[NativeGroupRecord],
        request: &str,
        lease: u64,
        attempt: u64,
    ) -> Option<(&'a NativePrimaryRecord, Vec<String>)> {
        let (_, record) = records.iter().find(|(_, record)| {
            record.request == request
                && record.lease == lease
                && record.attempt == attempt
                && record.primary_resolution == "Committed"
        })?;
        if !groups.iter().any(|group| {
            group.state == "LivePending"
                && group
                    .members
                    .iter()
                    .any(|member| member.response == record.occurrence)
        }) {
            return None;
        }
        let clients: Vec<String> = lifecycle
            .waiting_clients
            .iter()
            .filter(|waiting| {
                waiting.source.response == record.occurrence
                    && waiting.source.producing_binding == record.request
                    && waiting.delivery == "Waiting"
            })
            .map(|waiting| waiting.client_id.clone())
            .collect();
        (!clients.is_empty()).then_some((record, clients))
    }

    fn primary_records(
        ledger: &NativeLedger,
    ) -> Result<Vec<(usize, NativePrimaryRecord)>, NativeUnavailable> {
        let mut records = Vec::new();
        for (index, value) in ledger.transitions.iter().enumerate() {
            if value.get("primary_resolution").is_none() {
                continue;
            }
            let record: NativePrimaryRecord = serde_json::from_value(value.clone())
                .map_err(|_| NativeUnavailable::InvalidReference)?;
            if !matches!(
                record.primary_resolution.as_str(),
                "Pending" | "Committed" | "Rejected"
            ) || record.request.is_empty()
                || record.intended_digest.len() != 64
                || record.ordinary_digest.len() != 64
                || records
                    .iter()
                    .any(|(_, old): &(usize, NativePrimaryRecord)| {
                        old.request == record.request
                            && old.lease == record.lease
                            && old.attempt == record.attempt
                    })
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            records.push((index, record));
        }
        Ok(records)
    }

    impl NativeCheckpoint {
        fn primary_intent(
            lease: &NativeCaptureLease,
            authorized_at_evidence: bool,
            attempt: &NativeAttemptEvidence,
            items: &[ConversationItem],
            occurrence: u64,
            block_start: u64,
        ) -> Result<NativePrimaryPending, NativeUnavailable> {
            let mut intended = Vec::new();
            for (index, _) in attempt.blocks.iter().enumerate() {
                let Some((offset, role)) = attempt.view_roles.get(index).and_then(Option::as_ref)
                else {
                    continue;
                };
                let offset_index =
                    usize::try_from(*offset).map_err(|_| NativeUnavailable::Capacity)?;
                let view_digest = attempt
                    .view_digests
                    .get(offset_index)
                    .ok_or(NativeUnavailable::Fidelity)?
                    .clone();
                let source = NativeSourceCoordinate {
                    lineage: lease.lineage().into(),
                    producing_binding: lease.request().into(),
                    turn: lease.turn(),
                    item: items.len() as u64,
                    response: occurrence,
                    block: index as u64,
                    submember: None,
                    occurrence: block_start
                        .checked_add(index as u64)
                        .ok_or(NativeUnavailable::Capacity)?,
                };
                intended.push(NativeViewLink {
                    source,
                    source_digest: String::new(),
                    view_item: Some(
                        (items.len() as u64)
                            .checked_add(*offset)
                            .ok_or(NativeUnavailable::Capacity)?,
                    ),
                    view_digest: Some(view_digest),
                    role: role.clone(),
                    source_subrange: None,
                });
            }
            let record = NativePrimaryRecord {
                primary_resolution: "Pending".into(),
                request: lease.request().into(),
                lease: lease.ordinal(),
                attempt: attempt.attempt,
                occurrence,
                authorized_at_evidence,
                intended_digest: digest(&encode_native(&intended, NATIVE_LEDGER_BYTES)?),
                ordinary_digest: digest(&encode_native(
                    &attempt.view_digests,
                    NATIVE_LEDGER_BYTES,
                )?),
                intended_members: intended.len() as u64,
                ordinary_items: attempt.view_digests.len() as u64,
                observed_bytes: attempt.observed_bytes,
            };
            Ok(NativePrimaryPending {
                record,
                source_digest: String::new(),
                intended,
                ordinary_digests: attempt.view_digests.clone(),
                history_start: items.len() as u64,
            })
        }

        pub(crate) fn pending_primary(
            &self,
            lease: &NativeCaptureLease,
            attempts: &[Arc<NativeAttemptEvidence>],
            items: &[ConversationItem],
        ) -> Result<Option<NativePrimaryPending>, NativeUnavailable> {
            let mut records = primary_records(&self.ledger)?
                .into_iter()
                .map(|(_, record)| record)
                .filter(|record| {
                    record.request == lease.request()
                        && record.lease == lease.ordinal()
                        && record.primary_resolution == "Pending"
                });
            let Some(record) = records.next() else {
                return Ok(None);
            };
            if records.next().is_some() {
                return Err(NativeUnavailable::ConflictingObservation);
            }
            let response = self.validate_primary_record(&record)?;
            let attempt = attempts
                .iter()
                .find(|attempt| attempt.attempt == record.attempt)
                .ok_or(NativeUnavailable::InvalidReference)?;
            // The record already holds the authorization read when the evidence was appended.
            // This runs after the capture write is acknowledged; a slow write lets the shell
            // give up waiting and revoke the lease's view for the request's later `End`, so
            // re-reading the lease here would refuse the record that was just written.
            let mut pending = Self::primary_intent(
                lease,
                record.authorized_at_evidence,
                attempt,
                items,
                record.occurrence,
                response.block_start,
            )?;
            if pending.record != record {
                return Err(NativeUnavailable::InvalidReference);
            }
            pending.source_digest = self.record.source.digest.clone();
            Ok(Some(pending))
        }

        fn validate_primary_record(
            &self,
            record: &NativePrimaryRecord,
        ) -> Result<&NativeResponseBoundary, NativeUnavailable> {
            let response = self
                .source
                .responses
                .get(record.occurrence as usize)
                .ok_or(NativeUnavailable::InvalidReference)?;
            if response.occurrence != record.occurrence
                || response.request != record.request
                || response.lease != record.lease
                || response.attempt != record.attempt
                || response.status != NativeResponseStatus::Accepted
                || !response.stream_complete
                || record.intended_members > response.block_end - response.block_start
                || record.ordinary_items > NATIVE_RESPONSE_BLOCKS
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            Ok(response)
        }
    }

    impl NativeCheckpoint {
        fn primary_accounting_extends(&self, previous: &Self) -> Result<(), NativeUnavailable> {
            if self.compound_proof.is_some() {
                return self.projection_extends(previous);
            }
            if self.rewrite_proof.is_some() {
                return self.rewrite_extends(previous);
            }
            let old_records = primary_records(&previous.ledger)?;
            let new_records = primary_records(&self.ledger)?;
            if !old_records
                .iter()
                .all(|(index, _)| new_records.iter().any(|(next, _)| index == next))
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut changed = None;
            for (index, old) in &old_records {
                let (_, new) = new_records
                    .iter()
                    .find(|(next, _)| next == index)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                self.validate_primary_record(new)?;
                if old != new {
                    let mut expected = old.clone();
                    expected.primary_resolution = new.primary_resolution.clone();
                    if old.primary_resolution != "Pending"
                        || !matches!(new.primary_resolution.as_str(), "Committed" | "Rejected")
                        || *new != expected
                        || changed.replace((old, new)).is_some()
                    {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                }
            }
            for (index, value) in previous.ledger.transitions.iter().enumerate() {
                if !old_records.iter().any(|(at, _)| *at == index)
                    && self.ledger.transitions.get(index) != Some(value)
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            let Some((old, new)) = changed else {
                if !self
                    .ledger
                    .accounting
                    .starts_with(&previous.ledger.accounting)
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                return self.cancel_extends(previous, &old_records);
            };
            if self.source != previous.source
                || self.identity != previous.identity
                || self.record.source != previous.record.source
                || self.ledger.accounting.len() != previous.ledger.accounting.len()
                || self.ledger.transitions.len() != previous.ledger.transitions.len()
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let response = self
                .source
                .responses
                .get(old.occurrence as usize)
                .ok_or(NativeUnavailable::InvalidReference)?;
            let mut intended = Vec::new();
            let mut own_members = 0;
            for (before, after) in previous
                .ledger
                .accounting
                .iter()
                .zip(&self.ledger.accounting)
            {
                if before.source.response != response.occurrence {
                    if before != after {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    continue;
                }
                own_members += 1;
                if before.source != after.source
                    || before.source_digest != after.source_digest
                    || before.source.producing_binding != old.request
                    || before.role != "SourceOnly"
                    || before.view_item.is_some()
                    || before.view_digest.is_some()
                    || before.source_subrange != after.source_subrange
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                if new.primary_resolution == "Rejected" {
                    if before != after {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                } else if after.view_item.is_some() {
                    if !old.authorized_at_evidence
                        || after
                            .view_digest
                            .as_ref()
                            .is_none_or(|value| value.len() != 64)
                        || !matches!(
                            after.role.as_str(),
                            "Discovery" | "Text" | "Client" | "Reasoning"
                        )
                    {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    let mut link = after.clone();
                    link.source_digest.clear();
                    intended.push(link);
                } else if before != after {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            if own_members != response.block_end - response.block_start {
                return Err(NativeUnavailable::InvalidReference);
            }
            if new.primary_resolution == "Committed"
                && (intended.len() as u64 != old.intended_members
                    || digest(&encode_native(&intended, NATIVE_LEDGER_BYTES)?)
                        != old.intended_digest)
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut active = previous.active.view_links.clone();
            if new.primary_resolution == "Committed" {
                active.extend(
                    self.ledger
                        .accounting
                        .iter()
                        .filter(|entry| {
                            entry.source.response == old.occurrence && entry.view_item.is_some()
                        })
                        .cloned(),
                );
            }
            if self.active.view_links != active
                || self.active.dispositions != previous.active.dispositions
                || self.active.loaded_invalidations != previous.active.loaded_invalidations
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut expected_lifecycle = previous.ledger.lifecycle.clone();
            let mut expected_groups = previous.ledger.groups.clone();
            if new.primary_resolution == "Rejected" {
                abandon_response_effects(
                    &mut expected_lifecycle,
                    &mut expected_groups,
                    old,
                    response.occurrence,
                );
            }
            if self.ledger.lifecycle != expected_lifecycle || self.ledger.groups != expected_groups
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            Ok(())
        }

        pub(crate) fn resolve_primary(
            &self,
            pending: &NativePrimaryPending,
            decision: NativePrimaryDecision,
            items: &[ConversationItem],
        ) -> Result<Self, NativeUnavailable> {
            self.validate()?;
            self.matches_history(items)?;
            if self.record.source.digest != pending.source_digest {
                return Err(NativeUnavailable::StaleHistory);
            }
            let (index, original) = primary_records(&self.ledger)?
                .into_iter()
                .find(|(_, record)| {
                    record.request == pending.record.request
                        && record.lease == pending.record.lease
                        && record.attempt == pending.record.attempt
                })
                .ok_or(NativeUnavailable::StaleHistory)?;
            if original != pending.record || original.primary_resolution != "Pending" {
                return Err(NativeUnavailable::ConflictingObservation);
            }
            self.resolve_primary_at(index, original, decision, Some(pending), items)
        }

        /// The `Pending` primaries on disk, as `(request, lease, attempt)` keys (n17 boot pass).
        pub(crate) fn pending_primary_keys(&self) -> Vec<(String, u64, u64)> {
            primary_records(&self.ledger)
                .map(|records| {
                    records
                        .into_iter()
                        .filter(|(_, record)| record.primary_resolution == "Pending")
                        .map(|(_, record)| (record.request, record.lease, record.attempt))
                        .collect()
                })
                .unwrap_or_default()
        }

        /// Returns the `primary_resolution` (`"Pending"`, `"Committed"`, or `"Rejected"`) for the
        /// primary record matching `(request, lease)` (and `attempt` when specified), if any.
        pub(crate) fn primary_resolution_for(
            &self,
            request: &str,
            lease: u64,
            attempt: Option<u64>,
        ) -> Result<Option<String>, NativeUnavailable> {
            let mut matching = primary_records(&self.ledger)?
                .into_iter()
                .map(|(_, record)| record)
                .filter(|record| {
                    record.request == request
                        && record.lease == lease
                        && attempt.is_none_or(|a| record.attempt == a)
                });
            let Some(first) = matching.next() else {
                return Ok(None);
            };
            if matching.next().is_some() {
                return Err(NativeUnavailable::ConflictingObservation);
            }
            Ok(Some(first.primary_resolution))
        }

        /// Returns every `Rejected` primary record on disk that has no committed `view_item` link
        /// for its occurrence and carries `ordinary_items > 0`, paired with its capture-time
        /// `history_start` from `source.ordered_blocks[block_start].coordinates.item` (falling back
        /// to `record.history_boundary.items` only when the response has zero recorded blocks).
        pub(crate) fn rejected_primary_slice_candidates(
            &self,
        ) -> Result<Vec<RejectedPrimarySliceCandidate>, NativeUnavailable> {
            let records = primary_records(&self.ledger)?;
            let mut out = Vec::new();
            for (_, record) in records {
                if record.primary_resolution != "Rejected" || record.ordinary_items == 0 {
                    continue;
                }
                let has_committed_link = self.ledger.accounting.iter().any(|link| {
                    link.source.response == record.occurrence && link.view_item.is_some()
                });
                if has_committed_link {
                    continue;
                }
                let history_start = self
                    .source
                    .responses
                    .get(record.occurrence as usize)
                    .and_then(|response| {
                        if response.block_end > response.block_start {
                            self.source
                                .ordered_blocks
                                .get(response.block_start as usize)
                                .map(|block| block.coordinates.item)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(self.record.history_boundary.items);
                out.push(RejectedPrimarySliceCandidate {
                    request: record.request,
                    lease: record.lease,
                    history_start,
                    ordinary_items: record.ordinary_items,
                    ordinary_digest: record.ordinary_digest,
                });
            }
            Ok(out)
        }

        /// n17 boot pass (apex HANDOFF-apex-n17-pending.md@bce1e73): resolve an owner-less
        /// `Pending` primary `Rejected` through the existing Rejected arm. `Ok(None)` when the key
        /// is gone or no longer `Pending` (a second pass writes nothing).
        pub(crate) fn reject_orphan_primary(
            &self,
            key: &(String, u64, u64),
            items: &[ConversationItem],
        ) -> Result<Option<Self>, NativeUnavailable> {
            self.validate()?;
            self.matches_history(items)?;
            let Some((index, original)) = primary_records(&self.ledger)?
                .into_iter()
                .find(|(_, record)| {
                    record.request == key.0 && record.lease == key.1 && record.attempt == key.2
                })
            else {
                return Ok(None);
            };
            if original.primary_resolution != "Pending" {
                return Ok(None);
            }
            self.resolve_primary_at(index, original, NativePrimaryDecision::Rejected, None, items)
                .map(Some)
        }

        fn resolve_primary_at(
            &self,
            index: usize,
            original: NativePrimaryRecord,
            decision: NativePrimaryDecision,
            pending: Option<&NativePrimaryPending>,
            items: &[ConversationItem],
        ) -> Result<Self, NativeUnavailable> {
            self.validate_primary_record(&original)?;
            let mut next = self.clone();
            next.compound_proof = None;
            next.rewrite_proof = None;
            next.authority_digest = None;
            next.legacy_anchor = None;
            let response = &self.source.responses[original.occurrence as usize];
            if decision == NativePrimaryDecision::Committed {
                let pending = pending.ok_or(NativeUnavailable::InvalidReference)?;
                if !original.authorized_at_evidence {
                    return Err(NativeUnavailable::Cancelled);
                }
                let start = usize::try_from(pending.history_start)
                    .map_err(|_| NativeUnavailable::Capacity)?;
                let end = start
                    .checked_add(pending.ordinary_digests.len())
                    .ok_or(NativeUnavailable::Capacity)?;
                let actual = items
                    .get(start..end)
                    .ok_or(NativeUnavailable::StaleHistory)?;
                for (item, expected) in actual.iter().zip(&pending.ordinary_digests) {
                    if history_boundary(std::slice::from_ref(item))?.digest != *expected {
                        return Err(NativeUnavailable::StaleHistory);
                    }
                }
                for link in &pending.intended {
                    let entry = next
                        .ledger
                        .accounting
                        .iter_mut()
                        .find(|entry| entry.source == link.source)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    let digest = entry.source_digest.clone();
                    *entry = link.clone();
                    entry.source_digest = digest;
                    next.active.view_links.push(entry.clone());
                }
                next.record.history_boundary = history_boundary(items)?;
            } else {
                abandon_response_effects(
                    &mut next.ledger.lifecycle,
                    &mut next.ledger.groups,
                    &original,
                    response.occurrence,
                );
            }
            let mut resolved = original;
            resolved.primary_resolution = decision.as_str().into();
            next.ledger.transitions[index] =
                serde_json::to_value(resolved).map_err(|_| NativeUnavailable::Fidelity)?;
            next.record.active = add_json(
                &mut next.blobs,
                &mut next.blob_kinds,
                "active",
                &next.active,
                NATIVE_ACTIVE_BYTES,
            )?;
            next.ledger.active_digest = next.record.active.digest.clone();
            next.record.ledger = add_blob(
                &mut next.blobs,
                &mut next.blob_kinds,
                "ledger",
                ledger_profile_encoding(&next.ledger, &next.identity, &next.messages_metadata)?,
            )?;
            next.record.previous_checkpoint = Some(add_raw_blob(
                &mut next.blobs,
                &mut next.blob_kinds,
                "checkpoint",
                &self.bytes,
            )?);
            next.record.generation = self
                .record
                .generation
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            next.record.high_water = next.record.generation;
            next.bytes = encode_native(&next.record, NATIVE_CONTROL_BYTES)?.into();
            next.seal_capacity()?;
            next.validate()?;
            next.matches_history(items)?;
            Ok(next)
        }
    }

    impl NativeCheckpoint {
        /// Test probe for `cancel_target`: the clients a cancel of this attempt
        /// would name, or `None` when it is not a cancel target.
        #[cfg(test)]
        pub(crate) fn cancel_target_clients(
            &self,
            request: &str,
            lease: u64,
            attempt: u64,
        ) -> Option<Vec<String>> {
            let records = primary_records(&self.ledger).ok()?;
            cancel_target(
                &records,
                &self.ledger.lifecycle,
                &self.ledger.groups,
                request,
                lease,
                attempt,
            )
            .map(|(_, clients)| clients)
        }

        /// kp-port-b cancel transition (add30 A(b)): for each `repaired` id that is
        /// a Waiting client of a Committed primary whose response still holds a
        /// LivePending group, apply the Rejected-arm effects and append one cancel
        /// record per response. `Ok(None)` when nothing qualifies (strict no-op).
        pub fn cancel_clients(
            &self,
            repaired: &[String],
            resolution: NativeCancelResolution,
            items: &[ConversationItem],
        ) -> Result<Option<Self>, NativeUnavailable> {
            let records = primary_records(&self.ledger)?;
            let mut targets: Vec<(NativePrimaryRecord, Vec<String>)> = Vec::new();
            for waiting in &self.ledger.lifecycle.waiting_clients {
                if waiting.delivery != "Waiting" || !repaired.contains(&waiting.client_id) {
                    continue;
                }
                let Some((_, record)) = records.iter().find(|(_, record)| {
                    record.occurrence == waiting.source.response
                        && record.request == waiting.source.producing_binding
                }) else {
                    continue;
                };
                if targets.iter().any(|(target, _)| *target == *record) {
                    continue;
                }
                if let Some((record, clients)) = cancel_target(
                    &records,
                    &self.ledger.lifecycle,
                    &self.ledger.groups,
                    &record.request,
                    record.lease,
                    record.attempt,
                ) {
                    targets.push((record.clone(), clients));
                }
            }
            if targets.is_empty() {
                return Ok(None);
            }
            self.validate()?;
            self.matches_history(items)?;
            let mut next = self.clone();
            next.compound_proof = None;
            next.rewrite_proof = None;
            next.authority_digest = None;
            next.legacy_anchor = None;
            for (record, clients) in targets {
                let response = self.validate_primary_record(&record)?;
                abandon_response_effects(
                    &mut next.ledger.lifecycle,
                    &mut next.ledger.groups,
                    &record,
                    response.occurrence,
                );
                next.ledger.transitions.push(
                    serde_json::to_value(NativeCancelRecord {
                        cancel_resolution: resolution.as_str().into(),
                        request: record.request.clone(),
                        lease: record.lease,
                        attempt: record.attempt,
                        clients,
                    })
                    .map_err(|_| NativeUnavailable::Fidelity)?,
                );
            }
            next.record.active = add_json(
                &mut next.blobs,
                &mut next.blob_kinds,
                "active",
                &next.active,
                NATIVE_ACTIVE_BYTES,
            )?;
            next.ledger.active_digest = next.record.active.digest.clone();
            next.record.ledger = add_blob(
                &mut next.blobs,
                &mut next.blob_kinds,
                "ledger",
                ledger_profile_encoding(&next.ledger, &next.identity, &next.messages_metadata)?,
            )?;
            next.record.previous_checkpoint = Some(add_raw_blob(
                &mut next.blobs,
                &mut next.blob_kinds,
                "checkpoint",
                &self.bytes,
            )?);
            next.record.generation = self
                .record
                .generation
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            next.record.high_water = next.record.generation;
            next.bytes = encode_native(&next.record, NATIVE_CONTROL_BYTES)?.into();
            next.seal_capacity()?;
            next.validate()?;
            next.matches_history(items)?;
            Ok(Some(next))
        }

        /// The cancel validator arm (add30 A(b)), reached when no primary record
        /// changed. A generation that edits lifecycle or groups without a new
        /// source must carry cancel records whose effects it is exactly.
        fn cancel_extends(
            &self,
            previous: &Self,
            old_records: &[(usize, NativePrimaryRecord)],
        ) -> Result<(), NativeUnavailable> {
            let added = self
                .ledger
                .transitions
                .get(previous.ledger.transitions.len()..)
                .ok_or(NativeUnavailable::InvalidReference)?;
            let mut cancels = Vec::new();
            for value in added {
                if let Some(record) = cancel_record(value)? {
                    cancels.push(record);
                }
            }
            let same_source = self.source == previous.source
                && self.ledger.observations == previous.ledger.observations
                && self.ledger.usage == previous.ledger.usage;
            if cancels.is_empty() {
                return if same_source
                    && (self.ledger.lifecycle != previous.ledger.lifecycle
                        || self.ledger.groups != previous.ledger.groups)
                {
                    Err(NativeUnavailable::InvalidReference)
                } else {
                    Ok(())
                };
            }
            if cancels.len() != added.len()
                || !same_source
                || self.identity != previous.identity
                || self.record.source != previous.record.source
                || self.ledger.accounting != previous.ledger.accounting
                || self.active.view_links != previous.active.view_links
                || self.active.dispositions != previous.active.dispositions
                || self.active.loaded_invalidations != previous.active.loaded_invalidations
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut lifecycle = previous.ledger.lifecycle.clone();
            let mut groups = previous.ledger.groups.clone();
            for cancel in &cancels {
                let (record, clients) = cancel_target(
                    old_records,
                    &lifecycle,
                    &groups,
                    &cancel.request,
                    cancel.lease,
                    cancel.attempt,
                )
                .ok_or(NativeUnavailable::InvalidReference)?;
                if clients != cancel.clients {
                    return Err(NativeUnavailable::InvalidReference);
                }
                let response = previous.validate_primary_record(record)?;
                abandon_response_effects(&mut lifecycle, &mut groups, record, response.occurrence);
            }
            if self.ledger.lifecycle != lifecycle || self.ledger.groups != groups {
                return Err(NativeUnavailable::InvalidReference);
            }
            Ok(())
        }
    }

    impl NativeCheckpoint {
        pub fn append(
            previous: Option<&Self>,
            lease: &NativeCaptureLease,
            attempts: &[Arc<NativeAttemptEvidence>],
            items: &[ConversationItem],
        ) -> Result<Self, NativeUnavailable> {
            Self::append_with_identity(previous, lease, attempts, items, None)
        }

        pub fn append_with_identity(
            previous: Option<&Self>,
            lease: &NativeCaptureLease,
            attempts: &[Arc<NativeAttemptEvidence>],
            items: &[ConversationItem],
            inputs: Option<&NativeEligibleInputs>,
        ) -> Result<Self, NativeUnavailable> {
            Self::append_with_publication(
                previous,
                lease,
                attempts,
                items,
                inputs,
                NativePrimaryPublication::Legacy,
                None,
                None,
            )
        }

        pub(crate) fn append_with_publication(
            previous: Option<&Self>,
            lease: &NativeCaptureLease,
            attempts: &[Arc<NativeAttemptEvidence>],
            items: &[ConversationItem],
            inputs: Option<&NativeEligibleInputs>,
            publication: NativePrimaryPublication,
            origin: Option<&serde_json::Value>,
            receipt: Option<&str>,
        ) -> Result<Self, NativeUnavailable> {
            let generation = previous
                .map_or(0, |p| p.record.generation)
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            if let Some(previous) = previous {
                previous.validate()?;
                previous.matches_history(items)?;
                if previous.source.lineage != lease.lineage() {
                    return Err(NativeUnavailable::StaleHistory);
                }
            }
            fn continuation_join_plan(
                previous: Option<&NativeCheckpoint>,
                lease: &NativeCaptureLease,
                attempts: &[Arc<NativeAttemptEvidence>],
                items: &[ConversationItem],
            ) -> BTreeMap<(u64, usize), String> {
                use xai_grok_sampling_types::tool_search::{
                    ToolSearchItem, ToolSearchKind, call_id_groups,
                };
                let Some(previous) = previous else {
                    return BTreeMap::new();
                };
                let source = &previous.source;
                let ledger = &previous.ledger;
                let blobs = &previous.blobs;
                use serde_json::Value;
                let bindings = &source.producing_bindings;
                let position = bindings
                    .iter()
                    .position(|binding| binding.request == lease.request())
                    .unwrap_or(bindings.len());
                // A request whose primary was Rejected left nothing in history (its slice was
                // rolled back, and its joins undone), so the continuation origin is the nearest
                // earlier request that did not end that way (apex r4 shape E).
                let records = primary_records(ledger).unwrap_or_default();
                let rolled_back: BTreeSet<&str> = records
                    .iter()
                    .filter(|(_, record)| {
                        records.iter().all(|(_, other)| {
                            other.request != record.request
                                || other.primary_resolution == "Rejected"
                        })
                    })
                    .map(|(_, record)| record.request.as_str())
                    .collect();
                let Some(origin) = bindings[..position]
                    .iter()
                    .rev()
                    .find(|binding| !rolled_back.contains(binding.request.as_str()))
                else {
                    return BTreeMap::new();
                };
                if !native_results_continuation(source, ledger, items, origin) {
                    return BTreeMap::new();
                }
                let mut plan = BTreeMap::new();
                for attempt in attempts {
                    if attempt.status != NativeResponseStatus::Accepted
                        || !attempt.stream_complete
                        || !attempt.admitted
                        || !attempt.response_started
                        || ledger.observations.iter().any(|old| {
                            old.request == lease.request()
                                && old.lease == lease.ordinal()
                                && old.attempt == attempt.attempt
                        })
                    {
                        continue;
                    }
                    let (discoveries, closed): (Vec<_>, Vec<_>) = attempt
                        .blocks
                        .iter()
                        .filter_map(|block| {
                            let raw = serde_json::from_str(&block.raw).ok()?;
                            let item = ToolSearchItem::from_wire(raw).ok()?;
                            Some((item, block.state == NativeBlockState::ClosedFaithful))
                        })
                        .unzip();
                    for (ordinal, group) in call_id_groups(&discoveries).into_iter().enumerate() {
                        let [index] = group.as_slice() else { continue };
                        let item = &discoveries[*index];
                        if item.kind() != ToolSearchKind::ToolSearchToolResult || !closed[*index] {
                            continue;
                        }
                        let Some(id) = item.call_id() else { continue };
                        let mut targets = ledger.groups.iter().filter_map(|target| {
                            let [call] = target.members.as_slice() else {
                                return None;
                            };
                            let block = source.ordered_blocks.get(call.occurrence as usize)?;
                            let response = source.responses.get(call.response as usize)?;
                            let raw: Value =
                                serde_json::from_slice(blobs.get(&block.block.digest)?).ok()?;
                            let key = format!("{}:{}", origin.request, response.attempt);
                            (target.origin_ref == origin.origin_ref
                                && target.family == "Messages"
                                && target.execution == "server"
                                && target.state == "LivePending"
                                && ledger.lifecycle.groups.get(&target.key) == Some(&target.state)
                                && target.validated_join.as_deref() == Some(id)
                                && call.producing_binding == origin.request
                                && raw["type"] == "server_tool_use"
                                && raw["id"].as_str() == Some(id)
                                && !ledger.lifecycle.terminal.contains_key(&key))
                            .then_some(target)
                        });
                        let (Some(target), None) = (targets.next(), targets.next()) else {
                            continue;
                        };
                        if !plan.values().any(|key| key == &target.key) {
                            plan.insert((attempt.attempt, ordinal), target.key.clone());
                        }
                    }
                }
                plan
            }
            let joins = continuation_join_plan(previous, lease, attempts, items);
            let messages_v3 = messages_preflight(previous, lease, attempts, publication, &joins)?;
            let mut blobs = previous.map_or_else(BTreeMap::new, |p| p.blobs.clone());
            let mut blob_kinds = previous.map_or_else(BTreeMap::new, |p| p.blob_kinds.clone());
            let mut source = previous.map_or_else(
                || NativeSource {
                    schema_version: if messages_v3 {
                        3
                    } else if inputs.is_some() {
                        2
                    } else {
                        1
                    },
                    lineage: lease.lineage().into(),
                    source_revision: 0,
                    producing_bindings: Vec::new(),
                    responses: Vec::new(),
                    ordered_blocks: Vec::new(),
                    eligible_snapshots: Vec::new(),
                    older_sources: Vec::new(),
                },
                |p| p.source.clone(),
            );
            let mut active = previous.map_or_else(NativeActive::default, |p| p.active.clone());
            let mut ledger = previous.map_or_else(NativeLedger::default, |p| p.ledger.clone());
            let mut messages_metadata = if messages_v3 {
                let messages_response_metadata = match previous {
                    Some(previous) => match &previous.messages_metadata {
                        NativeMessagesMetadataState::Revision3 {
                            messages_response_metadata,
                        } => messages_response_metadata.clone(),
                        NativeMessagesMetadataState::LegacyUnrecorded => previous
                            .ledger
                            .usage
                            .iter()
                            .map(|usage| NativeMessagesResponseMetadata {
                                key: messages_key(usage),
                                capture: NativeMessagesCapture::LegacyUnrecorded {
                                    source_schema: previous.record.schema_version,
                                },
                            })
                            .collect(),
                    },
                    None => Vec::new(),
                };
                NativeMessagesMetadataState::Revision3 {
                    messages_response_metadata,
                }
            } else {
                NativeMessagesMetadataState::LegacyUnrecorded
            };
            let old_link_count = active.view_links.len();
            let old_accounting_count = ledger.accounting.len();
            let stored_origin = match origin {
                Some(origin) => {
                    known_producing_origin(origin)?;
                    origin.clone()
                }
                None => serde_json::json!({"status":"Unknown","reason":"producing identity unavailable before U3"}),
            };
            let binding_generation = origin.map(|_| lease.ordinal());
            let stored_receipt = match receipt {
                Some(receipt) => {
                    approved_receipt_id(receipt)?;
                    Some(receipt.to_owned())
                }
                None => None,
            };
            let mut descriptor = serde_json::json!({"request":lease.request(),"generation":binding_generation,"origin":stored_origin.clone()});
            if let Some(receipt) = &stored_receipt {
                descriptor["receipt_id"] = serde_json::json!(receipt);
            }
            let origin_ref = add_json(
                &mut blobs,
                &mut blob_kinds,
                "producing_binding",
                &descriptor,
                NATIVE_SOURCE_BYTES,
            )?;
            if !source
                .producing_bindings
                .iter()
                .any(|p| p.request == lease.request())
            {
                source.producing_bindings.push(NativeProducingBinding {
                    request: lease.request().into(),
                    generation: binding_generation,
                    origin: stored_origin,
                    receipt: stored_receipt,
                    origin_ref: origin_ref.clone(),
                });
            }
            let mut identity = previous
                .map_or(NativeIdentityExtension::Revision1Unknown, |previous| {
                    previous.identity.clone()
                });
            if (inputs.is_some() || messages_v3)
                && matches!(identity, NativeIdentityExtension::Revision1Unknown)
            {
                let links = previous
                    .map(NativeCheckpoint::eligible_members)
                    .transpose()?
                    .unwrap_or_default();
                let mut witnesses = Vec::new();
                for link in &links {
                    let mut parent = link.source.clone();
                    parent.submember = None;
                    let accounting = ledger
                        .accounting
                        .iter()
                        .find(|entry| entry.source == parent)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    witnesses.push(NativeEligibleMemberAccounting {
                        source: link.source.clone(),
                        source_digest: accounting.source_digest.clone(),
                    });
                }
                identity = NativeIdentityExtension::Revision2 {
                    eligible_member_links: links,
                    eligible_member_accounting: witnesses,
                };
            }
            source.schema_version = if messages_v3 {
                3
            } else if matches!(identity, NativeIdentityExtension::Revision1Unknown) {
                1
            } else {
                2
            };
            let mut snapshots = Vec::new();
            if let Some(inputs) = inputs {
                for entry in inputs.entries() {
                    if digest(entry.schema_bytes()) != entry.schema_digest() {
                        return Err(NativeUnavailable::UnknownIdentity);
                    }
                    let schema = add_raw_blob(
                        &mut blobs,
                        &mut blob_kinds,
                        "eligible_schema",
                        entry.schema_bytes(),
                    )?;
                    let snapshot = NativeEligibleSnapshot {
                        version: 1,
                        namespace_kind: entry.namespace_kind(),
                        qualified_namespace: entry.qualified_namespace().into(),
                        child_name: entry.child_name().into(),
                        schema,
                        binding: origin_ref.clone(),
                    };
                    let reference = add_json(
                        &mut blobs,
                        &mut blob_kinds,
                        "eligible_snapshot",
                        &snapshot,
                        NATIVE_SOURCE_BYTES,
                    )?;
                    if !source.eligible_snapshots.contains(&reference) {
                        source.eligible_snapshots.push(reference.clone());
                    }
                    snapshots.push((entry.position(), reference));
                }
            }
            for attempt in attempts {
                let observation_bytes = encode_native(attempt.as_ref(), NATIVE_RESPONSE_BYTES)?;
                let observation_digest = digest(&observation_bytes);
                if let Some(old) = ledger.observations.iter().find(|old| {
                    old.request == lease.request()
                        && old.lease == lease.ordinal()
                        && old.attempt == attempt.attempt
                }) {
                    if old.digest != observation_digest {
                        return Err(NativeUnavailable::ConflictingObservation);
                    }
                    continue;
                }
                let response_occurrence = (attempt.response_started && attempt.admitted)
                    .then_some(source.responses.len() as u64);
                if publication == NativePrimaryPublication::Deferred
                    && attempt.status == NativeResponseStatus::Accepted
                {
                    if primary_records(&ledger)?.iter().any(|(_, record)| {
                        record.request == lease.request() && record.primary_resolution == "Pending"
                    }) {
                        return Err(NativeUnavailable::ConflictingObservation);
                    }
                    let pending = Self::primary_intent(
                        lease,
                        lease.view_authorized(),
                        attempt,
                        items,
                        response_occurrence.ok_or(NativeUnavailable::Fidelity)?,
                        source.ordered_blocks.len() as u64,
                    )?;
                    let bytes = encode_native(&pending.record, NATIVE_LEDGER_BYTES)?;
                    let transient = native_encoded_len(&pending.intended, NATIVE_LEDGER_BYTES)?
                        .checked_add(native_encoded_len(
                            &pending.ordinary_digests,
                            NATIVE_LEDGER_BYTES,
                        )?)
                        .ok_or(NativeUnavailable::Capacity)?;
                    lease.reserve(
                        (bytes.len() as u64)
                            .checked_mul(3)
                            .and_then(|bytes| bytes.checked_add(transient))
                            .ok_or(NativeUnavailable::Capacity)?,
                    )?;
                    ledger.transitions.push(
                        serde_json::from_slice(&bytes).map_err(|_| NativeUnavailable::Fidelity)?,
                    );
                }
                let block_start = source.ordered_blocks.len() as u64;
                let mut discoveries = Vec::new();
                let mut discovery_coordinates = Vec::new();
                let mut abandoned = false;
                for (index, block) in attempt.blocks.iter().enumerate() {
                    let raw: serde_json::Value = serde_json::from_str(&block.raw)
                        .map_err(|_| NativeUnavailable::Fidelity)?;
                    if block.raw.len() as u64 > NATIVE_BLOCK_BYTES {
                        return Err(NativeUnavailable::Capacity);
                    }
                    let leaves = if matches!(source.schema_version, 2 | 3) {
                        native_candidate_references(&raw)?
                    } else {
                        Vec::new()
                    };
                    let identity_preflight = |source: u64, witness: u64| {
                        let bytes = witness
                            .checked_mul(2)
                            .and_then(|copies| source.checked_add(copies))
                            .ok_or(NativeUnavailable::Capacity)?;
                        if bytes == 0 {
                            Ok(())
                        } else {
                            lease.reserve(bytes)
                        }
                    };
                    let source_cost =
                        partition_bytes(&blobs, &blob_kinds, NativeResource::SourceBytes)?
                            .checked_add(source_profile_encoding(&source, &identity)?.len() as u64)
                            .ok_or(NativeUnavailable::Capacity)?;
                    let ledger_cost =
                        partition_bytes(&blobs, &blob_kinds, NativeResource::LedgerBytes)?
                            .checked_add(
                                ledger_profile_encoding(&ledger, &identity, &messages_metadata)?
                                    .len() as u64,
                            )
                            .ok_or(NativeUnavailable::Capacity)?;
                    let member_cost =
                        Self::ledger_profile_members(&ledger, &identity, &messages_metadata)?;
                    NativeResource::LedgerMembers.admit(member_cost, leaves.len() as u64)?;
                    let reference = add_raw_blob(
                        &mut blobs,
                        &mut blob_kinds,
                        "raw_block",
                        block.raw.as_bytes(),
                    )?;
                    let partial = block
                        .partial_json
                        .as_ref()
                        .map(|partial| {
                            add_json(
                                &mut blobs,
                                &mut blob_kinds,
                                "partial_input_json",
                                partial,
                                NATIVE_BLOCK_BYTES,
                            )
                        })
                        .transpose()?;
                    if reference
                        .byte_len
                        .checked_add(partial.as_ref().map_or(0, |p| p.byte_len))
                        .filter(|bytes| *bytes <= NATIVE_BLOCK_BYTES)
                        .is_none()
                    {
                        return Err(NativeUnavailable::Capacity);
                    }
                    let coordinates = NativeSourceCoordinate {
                        lineage: lease.lineage().into(),
                        producing_binding: lease.request().into(),
                        turn: lease.turn(),
                        item: items.len() as u64,
                        response: response_occurrence.ok_or(NativeUnavailable::Fidelity)?,
                        block: index as u64,
                        submember: None,
                        occurrence: source.ordered_blocks.len() as u64,
                    };
                    let discovery =
                        xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                            raw.clone(),
                        )
                        .ok();
                    if let Some(discovery) = discovery {
                        discoveries.push(discovery);
                        discovery_coordinates.push(coordinates.clone());
                    }
                    let raw_type = raw
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if raw_type == "tool_use"
                        && let Some(id) = raw
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .filter(|id| !id.is_empty())
                    {
                        ledger.lifecycle.waiting_clients.push(NativeWaitingClient {
                            client_id: id.into(),
                            source: coordinates.clone(),
                            result: None,
                            delivery: if matches!(attempt.status, NativeResponseStatus::Accepted) {
                                "Waiting"
                            } else {
                                "Unavailable"
                            }
                            .into(),
                        });
                    }
                    let tool_member = matches!(
                        raw_type,
                        "server_tool_use" | "tool_search_tool_result" | "tool_use" | "tool_result"
                    );
                    let mut resolved_raw = Vec::new();
                    let mut resolved_leaves = Vec::new();
                    for leaf in &leaves {
                        if let NativeCandidateReference::ClientResult { .. } = leaf {
                            for old in &source.ordered_blocks {
                                resolved_raw.push(
                                    serde_json::from_slice::<serde_json::Value>(
                                        blobs
                                            .get(&old.block.digest)
                                            .ok_or(NativeUnavailable::InvalidReference)?,
                                    )
                                    .map_err(|_| NativeUnavailable::Fidelity)?,
                                );
                            }
                            break;
                        }
                    }
                    for leaf in leaves {
                        let resolved = match leaf {
                            NativeCandidateReference::ClientResult { join } => {
                                client_reference(&resolved_raw, resolved_raw.len(), join)?
                            }
                            tool => tool,
                        };
                        resolved_leaves.push(resolved);
                    }
                    fn append_identity_links(
                        identity: &mut NativeIdentityExtension,
                        coordinates: &NativeSourceCoordinate,
                        leaves: &[NativeCandidateReference<'_>],
                        inputs: Option<&NativeEligibleInputs>,
                        snapshots: &[(usize, NativeBlobRef)],
                        source_bytes: u64,
                        ledger_bytes: u64,
                        ledger_members: u64,
                        preflight: impl FnOnce(u64, u64) -> Result<(), NativeUnavailable>,
                    ) -> Result<Option<NativeUnavailable>, NativeUnavailable> {
                        let NativeIdentityExtension::Revision2 {
                            eligible_member_links,
                            eligible_member_accounting,
                        } = identity
                        else {
                            return Ok(None);
                        };
                        let make = |ordinal, leaf: &NativeCandidateReference<'_>| -> Result<NativeEligibleMemberLink, NativeUnavailable> {
                            let mut matching = Vec::new();
                            if let Some(inputs) = inputs {
                                for entry in inputs.entries() {
                                    let NativeCandidateReference::Tool { namespace, name, declaration } = leaf else { continue; };
                                    let names_match = namespace.map_or(entry.declaration().name == *name, |namespace|
                                        namespace == entry.qualified_namespace() && *name == entry.child_name());
                                    if !names_match { continue; }
                                    if let Some(declaration) = declaration {
                                        if declaration.get("parameters") != Some(&entry.declaration().parameters)
                                            || declaration.get("description").and_then(serde_json::Value::as_str) != entry.declaration().description.as_deref()
                                        { continue; }
                                    }
                                    if let Some((_, reference)) = snapshots.iter().find(|(position, _)| *position == entry.position()) {
                                        matching.push(reference.clone());
                                    }
                                }
                            }
                            let identity = if matching.len() == 1 {
                                NativeEligibleMemberIdentity::Backed { eligible_ref: matching.remove(0) }
                            } else { NativeEligibleMemberIdentity::Unavailable { reason: NativeUnavailable::UnknownIdentity } };
                            Ok(NativeEligibleMemberLink { source: member_coordinate(coordinates, ordinal)?, identity })
                        };
                        let mut link_bytes = 0;
                        let mut witness_bytes = 0;
                        for (ordinal, leaf) in leaves.iter().enumerate() {
                            let link = make(ordinal, leaf)?;
                            link_bytes = NativeResource::BlockBytes.admit(
                                link_bytes,
                                native_encoded_len(&link, NATIVE_BLOCK_BYTES)?
                                    + u64::from(!eligible_member_links.is_empty() || ordinal > 0),
                            )?;
                            let witness = NativeEligibleMemberAccounting {
                                source: link.source,
                                source_digest: "0".repeat(64),
                            };
                            witness_bytes = NativeResource::LedgerBytes.admit(
                                witness_bytes,
                                native_encoded_len(&witness, NATIVE_LEDGER_BYTES)?
                                    + u64::from(
                                        !eligible_member_accounting.is_empty() || ordinal > 0,
                                    ),
                            )?;
                        }
                        NativeResource::SourceBytes.admit(source_bytes, link_bytes)?;
                        NativeResource::LedgerBytes.admit(
                            ledger_bytes,
                            witness_bytes
                                .checked_mul(2)
                                .ok_or(NativeUnavailable::Capacity)?,
                        )?;
                        NativeResource::LedgerMembers.admit(ledger_members, leaves.len() as u64)?;
                        preflight(link_bytes, witness_bytes)?;
                        let mut unavailable = None;
                        for (ordinal, leaf) in leaves.iter().enumerate() {
                            let link = make(ordinal, leaf)?;
                            if matches!(
                                link.identity,
                                NativeEligibleMemberIdentity::Unavailable { .. }
                            ) {
                                unavailable = Some(NativeUnavailable::UnknownIdentity);
                            }
                            eligible_member_accounting.push(NativeEligibleMemberAccounting {
                                source: link.source.clone(),
                                source_digest: String::new(),
                            });
                            eligible_member_links.push(link);
                        }
                        Ok(unavailable)
                    }
                    let summary = append_identity_links(
                        &mut identity,
                        &coordinates,
                        &resolved_leaves,
                        inputs,
                        &snapshots,
                        source_cost,
                        ledger_cost,
                        member_cost,
                        identity_preflight,
                    )?;
                    source.ordered_blocks.push(NativeRawBlock {
                        coordinates: coordinates.clone(),
                        wire_index: block.wire_index,
                        arrival_ordinal: block.arrival_ordinal,
                        block: reference,
                        partial,
                        state: block.state.clone(),
                        eligible_ref: None,
                        eligible_unavailable: if matches!(source.schema_version, 2 | 3) {
                            summary
                        } else {
                            tool_member.then_some(NativeUnavailable::UnknownIdentity)
                        },
                    });
                    let view = attempt.view_roles.get(index).and_then(Option::as_ref);
                    let view = view.filter(|_| {
                        matches!(attempt.status, NativeResponseStatus::Accepted)
                            && lease.view_authorized()
                            && publication == NativePrimaryPublication::Legacy
                    });
                    let view_digest = view
                        .map(|(item, _)| {
                            usize::try_from(*item)
                                .ok()
                                .and_then(|index| attempt.view_digests.get(index))
                                .cloned()
                                .ok_or(NativeUnavailable::Fidelity)
                        })
                        .transpose()?;
                    let link = NativeViewLink {
                        source: coordinates,
                        source_digest: String::new(),
                        view_item: if matches!(attempt.status, NativeResponseStatus::Accepted)
                            && lease.view_authorized()
                        {
                            view.map(|(item, _)| items.len() as u64 + item)
                        } else {
                            None
                        },
                        view_digest,
                        role: view.map_or_else(|| "SourceOnly".into(), |(_, role)| role.clone()),
                        source_subrange: None,
                    };
                    ledger.accounting.push(link.clone());
                    if link.view_item.is_some() {
                        active.view_links.push(link);
                    }
                }
                for (ordinal, group) in
                    xai_grok_sampling_types::tool_search::call_id_groups(&discoveries)
                        .into_iter()
                        .enumerate()
                {
                    let members: Vec<_> = group
                        .iter()
                        .map(|i| discovery_coordinates[*i].clone())
                        .collect();
                    if let Some(key) = joins.get(&(attempt.attempt, ordinal)) {
                        let target = ledger
                            .groups
                            .iter_mut()
                            .find(|target| &target.key == key)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        target.members.extend(members);
                        target.state = "Completed".into();
                        ledger
                            .lifecycle
                            .groups
                            .insert(key.clone(), "Completed".into());
                        continue;
                    }
                    let completed = group.iter().any(|i| discoveries[*i].kind() == xai_grok_sampling_types::tool_search::ToolSearchKind::ServerToolUse)
                        && group.iter().any(|i| discoveries[*i].kind() == xai_grok_sampling_types::tool_search::ToolSearchKind::ToolSearchToolResult);
                    let state = if completed {
                        "Completed"
                    } else if matches!(attempt.status, NativeResponseStatus::Accepted)
                        && attempt.source_stop_reason.as_deref() == Some("tool_use")
                    {
                        "LivePending"
                    } else {
                        "AbandonedPending"
                    };
                    abandoned |= state == "AbandonedPending";
                    let key = format!(
                        "{}:{}:{}:{ordinal}",
                        lease.request(),
                        lease.ordinal(),
                        attempt.attempt
                    );
                    ledger.lifecycle.groups.insert(key.clone(), state.into());
                    ledger.groups.push(NativeGroupRecord {
                        key,
                        family: "Messages".into(),
                        execution: "server".into(),
                        origin_ref: origin_ref.clone(),
                        validated_join: discoveries[group[0]].call_id().map(str::to_owned),
                        keyless_server_fifo: false,
                        members,
                        duplicate_observations: Vec::new(),
                        state: state.into(),
                    });
                }
                if let Some(occurrence) = response_occurrence {
                    source.responses.push(NativeResponseBoundary {
                        occurrence,
                        request: lease.request().into(),
                        lease: lease.ordinal(),
                        attempt: attempt.attempt,
                        continuation: 0,
                        provider_response_id: attempt.provider_response_id.clone(),
                        source_stop_reason: attempt.source_stop_reason.clone(),
                        block_start,
                        block_end: source.ordered_blocks.len() as u64,
                        stream_complete: attempt.stream_complete,
                        status: attempt.status.clone(),
                    });
                }
                let terminal_reason = match attempt.status {
                    NativeResponseStatus::PartialTerminal(reason) => Some(reason),
                    _ => abandoned.then_some(NativeUnavailable::Incomplete),
                };
                if let Some(reason) = terminal_reason {
                    ledger
                        .lifecycle
                        .exchanges
                        .insert(lease.request().into(), "Terminal".into());
                    ledger.lifecycle.terminal.insert(
                        format!("{}:{}", lease.request(), attempt.attempt),
                        NativeTerminalMarker {
                            outcome: reason,
                            last_accepted_response: source
                                .responses
                                .iter()
                                .rev()
                                .find(|r| r.status == NativeResponseStatus::Accepted)
                                .map(|r| r.occurrence),
                            observed_bytes: attempt.observed_bytes,
                            failed_block: attempt.failed_block,
                        },
                    );
                } else {
                    ledger.lifecycle.exchanges.insert(
                        lease.request().into(),
                        if attempt.source_stop_reason.as_deref() == Some("tool_use") {
                            "LiveBound"
                        } else {
                            "Terminal"
                        }
                        .into(),
                    );
                }
                ledger.usage.push(NativeResponseAccounting {
                    request: lease.request().into(),
                    lease: lease.ordinal(),
                    attempt: attempt.attempt,
                    response_occurrence,
                    continuation: 0,
                    observed: attempt.usage.clone(),
                    source_stop_reason: attempt.source_stop_reason.clone(),
                    outcome: attempt.status.clone(),
                    latency_ms: attempt.latency_ms,
                    http_dispatches: attempt.http_dispatches,
                });
                if let NativeMessagesMetadataState::Revision3 {
                    messages_response_metadata,
                } = &mut messages_metadata
                {
                    let key = NativeMessagesResponseKey {
                        request: lease.request().into(),
                        lease: lease.ordinal(),
                        attempt: attempt.attempt,
                        response_occurrence,
                        continuation: 0,
                    };
                    messages_response_metadata.push(NativeMessagesResponseMetadata {
                        key,
                        capture: attempt.messages_metadata.clone(),
                    });
                }
                ledger.observations.push(NativeObservation {
                    request: lease.request().into(),
                    lease: lease.ordinal(),
                    attempt: attempt.attempt,
                    digest: observation_digest,
                });
            }
            source.source_revision = source
                .source_revision
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            if let Some(previous) = previous {
                source.older_sources.push(previous.record.source.clone());
            }
            let source_ref = add_blob(
                &mut blobs,
                &mut blob_kinds,
                "source",
                source_profile_encoding(&source, &identity)?,
            )?;
            if let NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            } = &mut identity
            {
                for witness in eligible_member_accounting
                    .iter_mut()
                    .filter(|witness| witness.source_digest.is_empty())
                {
                    witness.source_digest = source_ref.digest.clone();
                }
            }
            for link in &mut active.view_links[old_link_count..] {
                link.source_digest = source_ref.digest.clone();
            }
            for link in &mut ledger.accounting[old_accounting_count..] {
                link.source_digest = source_ref.digest.clone();
            }
            let active_ref = add_json(
                &mut blobs,
                &mut blob_kinds,
                "active",
                &active,
                NATIVE_ACTIVE_BYTES,
            )?;
            ledger.source_digest = source_ref.digest.clone();
            ledger.active_digest = active_ref.digest.clone();
            let ledger_ref = add_blob(
                &mut blobs,
                &mut blob_kinds,
                "ledger",
                ledger_profile_encoding(&ledger, &identity, &messages_metadata)?,
            )?;
            let previous_checkpoint = previous
                .map(|previous| {
                    add_raw_blob(&mut blobs, &mut blob_kinds, "checkpoint", &previous.bytes)
                })
                .transpose()?;
            let record = NativeSearchHistoryV1 {
                schema_version: source.schema_version,
                policy_revision: NATIVE_POLICY_REVISION,
                reader_floor: source.schema_version,
                limits_revision: if source.schema_version == 3 { 2 } else { 1 },
                lineage: NativeLineage {
                    id: lease.lineage().into(),
                    source_revision: source.source_revision,
                    source_digest: source_ref.digest.clone(),
                },
                generation,
                high_water: generation,
                source: source_ref,
                active: active_ref,
                ledger: ledger_ref,
                history_boundary: history_boundary(items)?,
                exchange_snapshot: None,
                previous_checkpoint,
                capacity: BTreeMap::new(),
            };
            let bytes = encode_native(&record, NATIVE_CONTROL_BYTES)?;
            let mut checkpoint = Self {
                record,
                source,
                active,
                ledger,
                identity,
                messages_metadata,
                bytes: bytes.into(),
                blobs,
                blob_kinds,
                compound_proof: None,
                rewrite_proof: None,
                authority_digest: None,
                legacy_anchor: None,
                compound_lineage: false,
            };
            checkpoint.compound_lineage =
                previous.is_some_and(|previous| previous.compound_lineage);
            checkpoint.seal_capacity()?;
            checkpoint.validate()?;
            Ok(checkpoint)
        }

        pub fn validate(&self) -> Result<(), NativeUnavailable> {
            check_record(&self.record)?;
            self.reservation()?;
            for (resource, count) in [
                (
                    NativeResource::SourceResponses,
                    self.source.responses.len() as u64,
                ),
                (
                    NativeResource::SourceBlocks,
                    self.source.ordered_blocks.len() as u64,
                ),
                (
                    NativeResource::SourceGroups,
                    self.ledger.groups.len() as u64,
                ),
                (
                    NativeResource::LedgerGroups,
                    self.ledger.groups.len() as u64,
                ),
                (
                    NativeResource::LedgerMembers,
                    Self::ledger_profile_members(
                        &self.ledger,
                        &self.identity,
                        &self.messages_metadata,
                    )?,
                ),
            ] {
                resource.admit(count, 0)?;
            }
            if self.record.capacity != self.capacity()?
                || self.source.schema_version != self.record.schema_version
                || (matches!(self.identity, NativeIdentityExtension::Revision1Unknown)
                    != (self.record.schema_version == 1))
                || ((self.record.schema_version == 3)
                    != matches!(
                        self.messages_metadata,
                        NativeMessagesMetadataState::Revision3 { .. }
                    ))
                || self.source.lineage != self.record.lineage.id
                || self.source.source_revision != self.record.lineage.source_revision
                || self.ledger.source_digest != self.record.source.digest
                || self.ledger.active_digest != self.record.active.digest
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let value = |reference: &NativeBlobRef| -> Result<&[u8], NativeUnavailable> {
                let bytes = self
                    .blobs
                    .get(&reference.digest)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                if bytes.len() as u64 != reference.byte_len
                    || self.blob_kinds.get(&reference.digest) != Some(&reference.kind)
                    || digest(bytes) != reference.digest
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                Ok(bytes)
            };
            if serde_json::from_slice::<NativeSearchHistoryV1>(&self.bytes)
                .ok()
                .as_ref()
                != Some(&self.record)
                || source_parts(value(&self.record.source)?)?.0 != self.source
                || source_parts(value(&self.record.source)?)?.1.as_deref()
                    != match &self.identity {
                        NativeIdentityExtension::Revision1Unknown => None,
                        NativeIdentityExtension::Revision2 {
                            eligible_member_links,
                            ..
                        } => Some(eligible_member_links.as_slice()),
                    }
                || serde_json::from_slice::<NativeActive>(value(&self.record.active)?)
                    .ok()
                    .as_ref()
                    != Some(&self.active)
                || ledger_profile_parts(
                    self.record.schema_version,
                    value(&self.record.ledger)?,
                    source_parts(value(&self.record.source)?)?.1,
                )? != (
                    self.ledger.clone(),
                    self.identity.clone(),
                    self.messages_metadata.clone(),
                )
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            for (key, bytes) in &self.blobs {
                if digest(bytes) != *key {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            let block_bytes = |block: &NativeRawBlock| -> Result<u64, NativeUnavailable> {
                let raw = value(&block.block)?;
                serde_json::from_slice::<serde_json::Value>(raw)
                    .map_err(|_| NativeUnavailable::Fidelity)?;
                let partial = block
                    .partial
                    .as_ref()
                    .map(|reference| value(reference).map(|bytes| bytes.len() as u64))
                    .transpose()?
                    .unwrap_or(0);
                let mut total = NativeResource::BlockBytes.admit(raw.len() as u64, partial)?;
                for link in identity_links(&self.identity)
                    .iter()
                    .filter(|link| link.source.occurrence == block.coordinates.occurrence)
                {
                    total = NativeResource::BlockBytes
                        .admit(total, native_encoded_len(link, NATIVE_BLOCK_BYTES)?)?;
                }
                NativeResource::BlockBytes
                    .admit(total, native_encoded_len(block, NATIVE_BLOCK_BYTES)?)
            };
            let mut exchanges = BTreeMap::new();
            let mut block_end = 0;
            for (ordinal, response) in self.source.responses.iter().enumerate() {
                if response.occurrence != ordinal as u64
                    || response.block_start != block_end
                    || response.block_end < response.block_start
                    || response.block_end as usize > self.source.ordered_blocks.len()
                    || response.status == NativeResponseStatus::Collecting
                    || (response.status == NativeResponseStatus::Accepted
                        && !response.stream_complete)
                {
                    return Err(NativeUnavailable::Fidelity);
                }
                NativeResource::ResponseBlocks
                    .admit(response.block_end - response.block_start, 0)?;
                let mut bytes = native_encoded_len(response, NATIVE_RESPONSE_BYTES)?;
                bytes = NativeResource::ResponseBytes.admit(
                    bytes,
                    messages_response_bytes(&self.messages_metadata, response.occurrence)?,
                )?;
                for (index, block) in self.source.ordered_blocks
                    [response.block_start as usize..response.block_end as usize]
                    .iter()
                    .enumerate()
                {
                    if block.coordinates.lineage != self.source.lineage
                        || block.coordinates.response != ordinal as u64
                        || block.coordinates.block != index as u64
                        || block.coordinates.occurrence != response.block_start + index as u64
                        || block.coordinates.producing_binding != response.request
                        || (response.status == NativeResponseStatus::Accepted
                            && block.state != NativeBlockState::ClosedFaithful)
                    {
                        return Err(NativeUnavailable::Fidelity);
                    }
                    bytes = NativeResource::ResponseBytes.admit(bytes, block_bytes(block)?)?;
                }
                if response.status == NativeResponseStatus::Accepted {
                    let exchange = exchanges.entry(&response.request).or_insert(0);
                    *exchange = NativeResource::ExchangeBytes.admit(*exchange, bytes)?;
                }
                block_end = response.block_end;
            }
            if block_end as usize != self.source.ordered_blocks.len() {
                return Err(NativeUnavailable::InvalidReference);
            }

            if let NativeMessagesMetadataState::Revision3 {
                messages_response_metadata,
            } = &self.messages_metadata
            {
                if messages_response_metadata.len() != self.ledger.usage.len() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                let mut legacy = Vec::new();
                if messages_response_metadata.iter().any(|entry| {
                    matches!(
                        entry.capture,
                        NativeMessagesCapture::LegacyUnrecorded { .. }
                    )
                }) {
                    let mut previous = self.record.previous_checkpoint.clone();
                    while let Some(reference) = previous {
                        let record: NativeSearchHistoryV1 =
                            serde_json::from_slice(value(&reference)?)
                                .map_err(|_| NativeUnavailable::InvalidReference)?;
                        check_record(&record)?;
                        if matches!(record.schema_version, 1 | 2) {
                            let links = source_parts(value(&record.source)?)?.1;
                            let ledger = ledger_parts(value(&record.ledger)?, links)?.0;
                            legacy.push((record.schema_version, ledger));
                        }
                        previous = record.previous_checkpoint;
                    }
                }
                for (index, (entry, usage)) in messages_response_metadata
                    .iter()
                    .zip(&self.ledger.usage)
                    .enumerate()
                {
                    if entry.key != messages_key(usage) {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    let complete = if let Some(occurrence) = usage.response_occurrence {
                        let response = self
                            .source
                            .responses
                            .get(occurrence as usize)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        if response.request != usage.request
                            || response.lease != usage.lease
                            || response.attempt != usage.attempt
                            || response.continuation != usage.continuation
                            || response.status != usage.outcome
                            || response.source_stop_reason != usage.source_stop_reason
                        {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        response.stream_complete
                    } else {
                        false
                    };
                    match &entry.capture {
                        NativeMessagesCapture::LegacyUnrecorded { source_schema } => {
                            if !matches!(source_schema, 1 | 2)
                                || !legacy.iter().any(|(schema, ledger)| {
                                    schema == source_schema
                                        && ledger.usage.get(index) == Some(usage)
                                        && ledger.observations.get(index)
                                            == self.ledger.observations.get(index)
                                })
                            {
                                return Err(NativeUnavailable::InvalidReference);
                            }
                        }
                        NativeMessagesCapture::Observed { .. } => {
                            entry.capture.validate(
                                &usage.observed,
                                &usage.source_stop_reason,
                                &usage.outcome,
                                complete,
                            )?;
                        }
                        NativeMessagesCapture::CompatibilityUnrecorded => {}
                    }
                    if usage.response_occurrence.is_none() {
                        NativeResource::ResponseBytes
                            .admit(native_encoded_len(entry, NATIVE_RESPONSE_BYTES)?, 0)?;
                    }
                }
            }
            for usage in &self.ledger.usage {
                if matches!(usage.outcome, NativeResponseStatus::PartialTerminal(_))
                    && !self
                        .ledger
                        .lifecycle
                        .terminal
                        .contains_key(&format!("{}:{}", usage.request, usage.attempt))
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            for binding in &self.source.producing_bindings {
                let descriptor: serde_json::Value =
                    serde_json::from_slice(value(&binding.origin_ref)?)
                        .map_err(|_| NativeUnavailable::InvalidReference)?;
                let mut expected = serde_json::json!({"request":binding.request,"generation":binding.generation,"origin":binding.origin});
                if let Some(receipt) = &binding.receipt {
                    approved_receipt_id(receipt)?;
                    expected["receipt_id"] = serde_json::json!(receipt);
                }
                if descriptor != expected {
                    return Err(NativeUnavailable::InvalidReference);
                }
                match binding.origin.get("status").and_then(serde_json::Value::as_str) {
                    Some("Unknown") if binding.generation.is_none() => {}
                    Some("Known") if binding.generation.is_some() => {
                        known_producing_origin(&binding.origin)?;
                    }
                    _ => return Err(NativeUnavailable::InvalidReference),
                }
            }
            let source_member = |coordinate: &NativeSourceCoordinate| -> Result<&NativeRawBlock, NativeUnavailable> {
                self.source.ordered_blocks.get(coordinate.occurrence as usize)
                    .filter(|block| block.coordinates == *coordinate).ok_or(NativeUnavailable::InvalidReference)
            };
            fn validate_identity_links(
                checkpoint: &NativeCheckpoint,
            ) -> Result<(), NativeUnavailable> {
                let NativeIdentityExtension::Revision2 {
                    eligible_member_links: links,
                    eligible_member_accounting: witnesses,
                } = &checkpoint.identity
                else {
                    return Ok(());
                };
                if links.len() != witnesses.len() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                let mut raw = Vec::new();
                for block in &checkpoint.source.ordered_blocks {
                    raw.push(
                        serde_json::from_slice::<serde_json::Value>(
                            checkpoint
                                .blobs
                                .get(&block.block.digest)
                                .ok_or(NativeUnavailable::InvalidReference)?,
                        )
                        .map_err(|_| NativeUnavailable::Fidelity)?,
                    );
                }
                let mut cursor = 0;
                let mut admitting_sources = BTreeMap::new();
                for (at, block) in checkpoint.source.ordered_blocks.iter().enumerate() {
                    let leaves = native_candidate_references(&raw[at])?;
                    let parent_links: Vec<_> = checkpoint
                        .ledger
                        .accounting
                        .iter()
                        .filter(|link| link.source == block.coordinates)
                        .collect();
                    if parent_links.len() != 1 {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    let admitted = checkpoint
                        .blobs
                        .get(&parent_links[0].source_digest)
                        .ok_or(NativeUnavailable::InvalidReference)?;
                    let (admitting, admitting_links) =
                        match admitting_sources.entry(parent_links[0].source_digest.as_str()) {
                            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::btree_map::Entry::Vacant(entry) => {
                                entry.insert(source_parts(admitted)?)
                            }
                        };
                    let migrated = admitting.schema_version == 1;
                    let mut missing = false;
                    for (ordinal, original) in leaves.iter().enumerate() {
                        let expected = member_coordinate(&block.coordinates, ordinal)?;
                        let link = links
                            .get(cursor)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        let witness = witnesses
                            .get(cursor)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        if link.source != expected
                            || witness.source != expected
                            || witness.source_digest != parent_links[0].source_digest
                        {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        if let Some(admitting_links) = &admitting_links {
                            if admitting_links
                                .iter()
                                .filter(|admitted| admitted.source == expected)
                                .collect::<Vec<_>>()
                                != vec![link]
                            {
                                return Err(NativeUnavailable::InvalidReference);
                            }
                        } else if !matches!(
                            link.identity,
                            NativeEligibleMemberIdentity::Unavailable {
                                reason: NativeUnavailable::UnknownIdentity
                            }
                        ) {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        match &link.identity {
                            NativeEligibleMemberIdentity::Unavailable {
                                reason: NativeUnavailable::UnknownIdentity,
                            } => missing = true,
                            NativeEligibleMemberIdentity::Unavailable { .. } => {
                                return Err(NativeUnavailable::InvalidReference);
                            }
                            NativeEligibleMemberIdentity::Backed { eligible_ref } => {
                                if migrated
                                    || eligible_ref.kind != "eligible_snapshot"
                                    || !checkpoint.source.eligible_snapshots.contains(eligible_ref)
                                {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                let bytes = checkpoint
                                    .blobs
                                    .get(&eligible_ref.digest)
                                    .ok_or(NativeUnavailable::InvalidReference)?;
                                if bytes.len() as u64 != eligible_ref.byte_len
                                    || digest(bytes) != eligible_ref.digest
                                {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                let snapshot: NativeEligibleSnapshot =
                                    serde_json::from_slice(bytes)
                                        .map_err(|_| NativeUnavailable::InvalidReference)?;
                                let bindings: Vec<_> = checkpoint
                                    .source
                                    .producing_bindings
                                    .iter()
                                    .filter(|binding| {
                                        binding.request == block.coordinates.producing_binding
                                    })
                                    .collect();
                                if bindings.len() != 1
                                    || snapshot.binding != bindings[0].origin_ref
                                    || snapshot.version != 1
                                    || snapshot.schema.kind != "eligible_schema"
                                    || snapshot.qualified_namespace.is_empty()
                                    || snapshot.child_name.is_empty()
                                {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                let schema = checkpoint
                                    .blobs
                                    .get(&snapshot.schema.digest)
                                    .ok_or(NativeUnavailable::InvalidReference)?;
                                if schema.len() as u64 != snapshot.schema.byte_len
                                    || digest(schema) != snapshot.schema.digest
                                {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                let resolved;
                                let leaf = if let NativeCandidateReference::ClientResult { join } =
                                    original
                                {
                                    resolved = client_reference(&raw, at, join)?;
                                    &resolved
                                } else {
                                    original
                                };
                                if !reference_matches(&snapshot, schema, leaf)? {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                                let mut matches = 0usize;
                                for reference in &checkpoint.source.eligible_snapshots {
                                    let candidate: NativeEligibleSnapshot = serde_json::from_slice(
                                        checkpoint
                                            .blobs
                                            .get(&reference.digest)
                                            .ok_or(NativeUnavailable::InvalidReference)?,
                                    )
                                    .map_err(|_| NativeUnavailable::InvalidReference)?;
                                    let candidate_schema = checkpoint
                                        .blobs
                                        .get(&candidate.schema.digest)
                                        .ok_or(NativeUnavailable::InvalidReference)?;
                                    if candidate.binding == snapshot.binding
                                        && reference_matches(&candidate, candidate_schema, leaf)?
                                    {
                                        matches += 1;
                                    }
                                }
                                if matches != 1 {
                                    return Err(NativeUnavailable::InvalidReference);
                                }
                            }
                        }
                        cursor += 1;
                    }
                    if !migrated
                        && (block.eligible_ref.is_some()
                            || block.eligible_unavailable
                                != missing.then_some(NativeUnavailable::UnknownIdentity))
                    {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                }
                if cursor != links.len() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                Ok(())
            }
            validate_identity_links(self)?;
            let mut group_keys = std::collections::BTreeSet::new();
            for group in &self.ledger.groups {
                let references = identity_links(&self.identity)
                    .iter()
                    .filter(|link| {
                        let mut parent = link.source.clone();
                        parent.submember = None;
                        group.members.contains(&parent)
                    })
                    .count() as u64;
                NativeResource::GroupMembers.admit(group.members.len() as u64, references)?;
                if !group_keys.insert(&group.key)
                    || self.ledger.lifecycle.groups.get(&group.key) != Some(&group.state)
                    || !matches!(
                        group.state.as_str(),
                        "Completed" | "LivePending" | "AbandonedPending"
                    )
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
                let mut bytes = native_encoded_len(group, NATIVE_GROUP_BYTES)?;
                for member in &group.members {
                    bytes = NativeResource::GroupBytes
                        .admit(bytes, block_bytes(source_member(member)?)?)?;
                }
                let responses: std::collections::BTreeSet<_> =
                    group.members.iter().map(|member| member.response).collect();
                for response in responses {
                    bytes = NativeResource::GroupBytes.admit(
                        bytes,
                        messages_response_bytes(&self.messages_metadata, response)?,
                    )?;
                }
                for (observation, original) in &group.duplicate_observations {
                    source_member(observation)?;
                    source_member(original)?;
                }
            }
            for waiting in &self.ledger.lifecycle.waiting_clients {
                if waiting.client_id.is_empty() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                source_member(&waiting.source)?;
                if let Some(result) = &waiting.result {
                    source_member(result)?;
                }
            }
            if self.ledger.accounting.len() != self.source.ordered_blocks.len() {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut admitted_sources = BTreeMap::new();
            for link in &self.ledger.accounting {
                source_member(&link.source)?;
                let admitted = match admitted_sources.entry(link.source_digest.as_str()) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let manifest = self
                            .blobs
                            .get(&link.source_digest)
                            .ok_or(NativeUnavailable::InvalidReference)?;
                        entry.insert(source_parts(manifest)?.0)
                    }
                };
                if admitted
                    .ordered_blocks
                    .get(link.source.occurrence as usize)
                    .map(|b| &b.coordinates)
                    != Some(&link.source)
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            for link in &self.active.view_links {
                if !self.ledger.accounting.contains(link)
                    || link.view_item.is_none()
                    || !link.view_digest.as_ref().is_some_and(|digest| {
                        digest.len() == 64
                            && digest
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
                    || self.source.responses[link.source.response as usize].status
                        != NativeResponseStatus::Accepted
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            if let Some(snapshot_ref) = &self.record.exchange_snapshot {
                let snapshot: NativeSnapshot = serde_json::from_slice(value(snapshot_ref)?)
                    .map_err(|_| NativeUnavailable::InvalidReference)?;
                let body = value(&snapshot.body)?;
                NativeResource::SnapshotPayloadBytes.admit(body.len() as u64, 0)?;
                NativeResource::SnapshotBytes
                    .admit(body.len() as u64, value(snapshot_ref)?.len() as u64)?;
                validate_snapshot_tools(body, snapshot.tools.as_ref())?;
                value(&snapshot.binding)?;
            }
            if let Some(previous) = &self.record.previous_checkpoint {
                let record: NativeSearchHistoryV1 = serde_json::from_slice(value(previous)?)
                    .map_err(|_| NativeUnavailable::InvalidReference)?;
                let (source, links) = source_parts(value(&record.source)?)?;
                let (ledger, identity, messages_metadata) =
                    ledger_profile_parts(record.schema_version, value(&record.ledger)?, links)?;
                let old = Self {
                    source,
                    active: serde_json::from_slice(value(&record.active)?)
                        .map_err(|_| NativeUnavailable::InvalidReference)?,
                    ledger,
                    identity,
                    messages_metadata,
                    record,
                    bytes: value(previous)?.into(),
                    blobs: BTreeMap::new(),
                    blob_kinds: BTreeMap::new(),
                    compound_proof: None,
                    rewrite_proof: None,
                    authority_digest: None,
                    legacy_anchor: None,
                    compound_lineage: false,
                };
                self.extends(&old)?;
            }
            Ok(())
        }
    }
    impl NativeCheckpoint {
        fn role_bytes(&self) -> Result<NativeRoleReservation, NativeUnavailable> {
            Ok(NativeRoleReservation {
                snapshot_bytes: partition_bytes(
                    &self.blobs,
                    &self.blob_kinds,
                    NativeResource::SnapshotBytes,
                )?,
                source_bytes: partition_bytes(
                    &self.blobs,
                    &self.blob_kinds,
                    NativeResource::SourceBytes,
                )?,
                active_bytes: partition_bytes(
                    &self.blobs,
                    &self.blob_kinds,
                    NativeResource::ActiveBytes,
                )?,
                ledger_bytes: partition_bytes(
                    &self.blobs,
                    &self.blob_kinds,
                    NativeResource::LedgerBytes,
                )?,
            })
        }

        fn ledger_members(
            ledger: &NativeLedger,
            identity: &NativeIdentityExtension,
        ) -> Result<u64, NativeUnavailable> {
            let mut count = identity_accounting(identity).len() as u64;
            for n in [
                ledger.accounting.len(),
                ledger.usage.len(),
                ledger.observations.len(),
                ledger.transitions.len(),
                ledger.lifecycle.waiting_clients.len(),
                ledger.lifecycle.terminal.len(),
            ] {
                count = count
                    .checked_add(n as u64)
                    .ok_or(NativeUnavailable::Capacity)?;
            }
            for group in &ledger.groups {
                count = count
                    .checked_add(group.duplicate_observations.len() as u64)
                    .ok_or(NativeUnavailable::Capacity)?;
            }
            Ok(count)
        }

        fn ledger_profile_members(
            ledger: &NativeLedger,
            identity: &NativeIdentityExtension,
            metadata: &NativeMessagesMetadataState,
        ) -> Result<u64, NativeUnavailable> {
            let mut count = Self::ledger_members(ledger, identity)?;
            for entry in messages_rows(metadata) {
                count = count
                    .checked_add(entry.capture.member_count()?)
                    .ok_or(NativeUnavailable::Capacity)?;
            }
            Ok(count)
        }

        fn terminal_reserve(&self) -> Result<(u64, u64, u64), NativeUnavailable> {
            let pending = self
                .ledger
                .groups
                .iter()
                .any(|group| group.state == "LivePending")
                || self
                    .ledger
                    .lifecycle
                    .exchanges
                    .values()
                    .any(|state| state == "LiveBound")
                || self
                    .ledger
                    .lifecycle
                    .waiting_clients
                    .iter()
                    .any(|waiting| waiting.delivery == "Waiting")
                || primary_records(&self.ledger)?
                    .iter()
                    .any(|(_, record)| record.primary_resolution == "Pending");
            if !pending {
                return Ok((
                    0,
                    0,
                    Self::ledger_profile_members(
                        &self.ledger,
                        &self.identity,
                        &self.messages_metadata,
                    )?,
                ));
            }
            self.terminal_copies()
        }

        fn terminal_copies(&self) -> Result<(u64, u64, u64), NativeUnavailable> {
            let mut ledger = self.ledger.clone();
            let mut active = self.active.clone();
            for group in &mut ledger.groups {
                if group.state == "LivePending" {
                    group.state = "AbandonedPending".into();
                    ledger
                        .lifecycle
                        .groups
                        .insert(group.key.clone(), group.state.clone());
                    active.loaded_invalidations.push(group.key.clone());
                }
            }
            for waiting in &mut ledger.lifecycle.waiting_clients {
                if waiting.delivery == "Waiting" {
                    waiting.delivery = "Unavailable".into();
                }
            }
            for usage in &mut ledger.usage {
                if ledger
                    .lifecycle
                    .exchanges
                    .get(&usage.request)
                    .is_some_and(|state| state == "LiveBound")
                {
                    for name in [
                        "input_tokens",
                        "output_tokens",
                        "reasoning_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                    ] {
                        usage
                            .observed
                            .insert(name.into(), serde_json::json!(u64::MAX));
                    }
                    usage.observed.insert(
                        "cache_creation".into(),
                        serde_json::json!({
                        "ephemeral_5m_input_tokens":u64::MAX,"ephemeral_1h_input_tokens":u64::MAX}),
                    );
                    usage.outcome =
                        NativeResponseStatus::PartialTerminal(NativeUnavailable::Indeterminate);
                    ledger
                        .lifecycle
                        .terminal
                        .entry(format!("{}:{}", usage.request, usage.attempt))
                        .or_insert(NativeTerminalMarker {
                            outcome: NativeUnavailable::Indeterminate,
                            last_accepted_response: Some(u64::MAX),
                            observed_bytes: u64::MAX,
                            failed_block: Some(u32::MAX),
                        });
                }
            }
            for state in ledger.lifecycle.exchanges.values_mut() {
                if state == "LiveBound" {
                    *state = "Terminal".into();
                }
            }
            let mut primary_active = 0u64;
            let mut primary_ledger = 0u64;
            for (index, mut record) in primary_records(&ledger)? {
                if record.primary_resolution != "Pending" {
                    continue;
                }
                let response = self.validate_primary_record(&record)?;
                let mut links = Vec::new();
                for block in &self.source.ordered_blocks
                    [response.block_start as usize..response.block_end as usize]
                {
                    links.push(NativeViewLink {
                        source: block.coordinates.clone(),
                        source_digest: "0".repeat(64),
                        view_item: Some(u64::MAX),
                        view_digest: Some("0".repeat(64)),
                        role: "Discovery".into(),
                        source_subrange: None,
                    });
                }
                let encoded = native_encoded_len(&links, NATIVE_ACTIVE_BYTES)?;
                primary_active = NativeResource::ActiveBytes.admit(primary_active, encoded)?;
                primary_ledger = NativeResource::LedgerBytes.admit(primary_ledger, encoded)?;
                ledger
                    .lifecycle
                    .terminal
                    .entry(format!("{}:{}", record.request, record.attempt))
                    .or_insert(NativeTerminalMarker {
                        outcome: NativeUnavailable::Indeterminate,
                        last_accepted_response: Some(u64::MAX),
                        observed_bytes: u64::MAX,
                        failed_block: Some(u32::MAX),
                    });
                record.primary_resolution = "Committed".into();
                ledger.transitions[index] =
                    serde_json::to_value(record).map_err(|_| NativeUnavailable::Fidelity)?;
            }
            Ok((
                NativeResource::ActiveBytes.admit(
                    native_encoded_len(&active, NATIVE_ACTIVE_BYTES)?,
                    primary_active,
                )?,
                NativeResource::LedgerBytes.admit(
                    ledger_profile_encoding(&ledger, &self.identity, &self.messages_metadata)?.len()
                        as u64,
                    primary_ledger,
                )?,
                Self::ledger_profile_members(&ledger, &self.identity, &self.messages_metadata)?,
            ))
        }

        pub fn reservation(&self) -> Result<NativeGenerationReservation, NativeUnavailable> {
            let mut role = self.role_bytes()?;
            let (active, ledger, members) = self.terminal_reserve()?;
            role.active_bytes = NativeResource::ActiveBytes.admit(role.active_bytes, active)?;
            role.ledger_bytes = NativeResource::LedgerBytes.admit(role.ledger_bytes, ledger)?;
            NativeResource::LedgerMembers.admit(members, 0)?;
            let reservation = NativeGenerationReservation {
                current: role.clone(),
                staging: role.clone(),
                backup: role,
                control_bytes: NATIVE_CONTROL_BYTES,
            };
            reservation.validate()?;
            Ok(reservation)
        }

        fn capacity(&self) -> Result<BTreeMap<String, u64>, NativeUnavailable> {
            let role = self.role_bytes()?;
            let reservation = self.reservation()?;
            let (terminal_active, terminal_ledger, members) = self.terminal_reserve()?;
            let mut control =
                partition_bytes(&self.blobs, &self.blob_kinds, NativeResource::ControlBytes)?;
            control = NativeResource::ControlBytes.admit(control, self.bytes.len() as u64)?;
            Ok(BTreeMap::from([
                ("source_bytes".into(), role.source_bytes),
                (
                    "source_responses".into(),
                    self.source.responses.len() as u64,
                ),
                (
                    "source_blocks".into(),
                    self.source.ordered_blocks.len() as u64,
                ),
                ("source_groups".into(), self.ledger.groups.len() as u64),
                ("active_bytes".into(), role.active_bytes),
                ("ledger_bytes".into(), role.ledger_bytes),
                ("ledger_members".into(), members),
                ("ledger_groups".into(), self.ledger.groups.len() as u64),
                ("snapshot_bytes".into(), role.snapshot_bytes),
                ("terminal_active_bytes".into(), terminal_active),
                ("terminal_ledger_bytes".into(), terminal_ledger),
                ("control_bytes".into(), control),
                (
                    "reserved_current_bytes".into(),
                    reservation.current.bytes()?,
                ),
                (
                    "reserved_staging_bytes".into(),
                    reservation.staging.bytes()?,
                ),
                ("reserved_backup_bytes".into(), reservation.backup.bytes()?),
                ("reserved_control_bytes".into(), reservation.control_bytes),
                ("reserved_lineage_bytes".into(), reservation.validate()?),
            ]))
        }

        pub(crate) fn seal_capacity(&mut self) -> Result<(), NativeUnavailable> {
            for _ in 0..8 {
                let capacity = self.capacity()?;
                if capacity == self.record.capacity {
                    return Ok(());
                }
                self.record.capacity = capacity;
                self.bytes = encode_native(&self.record, NATIVE_CONTROL_BYTES)?.into();
            }
            Err(NativeUnavailable::Fidelity)
        }

        pub fn capture_allocation(
            previous: Option<&Self>,
            lease: &NativeCaptureLease,
            items: &[ConversationItem],
        ) -> Result<(u64, u64, u64), NativeUnavailable> {
            Self::capture_allocation_with_identity(previous, lease, items, None)
        }

        pub(crate) fn capture_allocation_primary(
            previous: Option<&Self>,
            lease: &NativeCaptureLease,
            items: &[ConversationItem],
            inputs: Option<&NativeEligibleInputs>,
        ) -> Result<(u64, u64, u64), NativeUnavailable> {
            let (ceiling, copies, minimum) =
                Self::capture_allocation_with_identity(previous, lease, items, inputs)?;
            let probe = NativeCaptureLease::issue(
                lease.lineage().into(),
                lease.request().into(),
                lease.turn(),
                lease.ordinal(),
                NATIVE_SOURCE_BYTES,
            );
            let accepted = Arc::new(NativeAttemptEvidence {
                attempt: u64::MAX,
                admitted: true,
                response_started: true,
                provider_response_id: Some(serde_json::json!("")),
                source_stop_reason: Some("end_turn".into()),
                stream_complete: true,
                status: NativeResponseStatus::Accepted,
                blocks: Vec::new(),
                usage: BTreeMap::new(),
                messages_metadata: NativeMessagesCapture::allocation_probe(
                    &BTreeMap::new(),
                    Some("end_turn"),
                    NativeResponseStatus::Accepted,
                ),
                latency_ms: Some(u64::MAX),
                http_dispatches: u64::MAX,
                observed_bytes: u64::MAX,
                failed_block: None,
                view_roles: Vec::new(),
                view_digests: Vec::new(),
            });
            let candidate = Self::append_with_publication(
                previous,
                &probe,
                std::slice::from_ref(&accepted),
                items,
                inputs,
                NativePrimaryPublication::Deferred,
                None,
                None,
            )?;
            let pending = candidate
                .pending_primary(&probe, std::slice::from_ref(&accepted), items)?
                .ok_or(NativeUnavailable::Incomplete)?;
            let committed =
                candidate.resolve_primary(&pending, NativePrimaryDecision::Committed, items)?;
            let rejected =
                candidate.resolve_primary(&pending, NativePrimaryDecision::Rejected, items)?;
            let mut extra = probe.charged()?;
            let mut maximum = copies;
            for checkpoint in [&candidate, &committed, &rejected] {
                let bytes = checkpoint
                    .record
                    .active
                    .byte_len
                    .checked_add(checkpoint.record.ledger.byte_len)
                    .and_then(|bytes| bytes.checked_add(checkpoint.bytes.len() as u64))
                    .ok_or(NativeUnavailable::Capacity)?;
                extra = extra
                    .checked_add(bytes)
                    .ok_or(NativeUnavailable::Capacity)?;
                maximum = maximum.max(bytes);
            }
            let minimum = minimum
                .checked_add(extra)
                .ok_or(NativeUnavailable::Capacity)?;
            let ceiling = ceiling
                .checked_sub(extra)
                .filter(|remaining| *remaining >= minimum)
                .ok_or(NativeUnavailable::Capacity)?;
            Ok((ceiling, maximum, minimum))
        }

        pub fn capture_allocation_with_identity(
            previous: Option<&Self>,
            lease: &NativeCaptureLease,
            items: &[ConversationItem],
            inputs: Option<&NativeEligibleInputs>,
        ) -> Result<(u64, u64, u64), NativeUnavailable> {
            // Sizing must not consume the caller's capture budget.
            let sizing_lease = NativeCaptureLease::issue(
                lease.lineage().into(),
                lease.request().into(),
                lease.turn(),
                lease.ordinal(),
                lease.ceiling()?,
            );
            let terminal = Arc::new(NativeAttemptEvidence {
                attempt: u64::MAX,
                admitted: true,
                response_started: true,
                provider_response_id: Some(serde_json::json!("")),
                source_stop_reason: Some("model_context_window_exceeded".into()),
                stream_complete: false,
                status: NativeResponseStatus::PartialTerminal(NativeUnavailable::Capacity),
                blocks: Vec::new(),
                usage: serde_json::from_value(serde_json::json!({
                    "input_tokens":u64::MAX,"output_tokens":u64::MAX,"thinking_tokens":u64::MAX,
                    "cache_read_input_tokens":u64::MAX,"cache_creation_input_tokens":u64::MAX,
                    "cache_creation":{"ephemeral_5m_input_tokens":u64::MAX,"ephemeral_1h_input_tokens":u64::MAX},
                    "output_tokens_details":{"thinking_tokens":u64::MAX}
                })).map_err(|_| NativeUnavailable::Fidelity)?,
                messages_metadata: NativeMessagesCapture::allocation_probe(&serde_json::from_value(serde_json::json!({
                    "input_tokens":u64::MAX,"output_tokens":u64::MAX,"thinking_tokens":u64::MAX,
                    "cache_read_input_tokens":u64::MAX,"cache_creation_input_tokens":u64::MAX,
                    "cache_creation":{"ephemeral_5m_input_tokens":u64::MAX,"ephemeral_1h_input_tokens":u64::MAX},
                    "output_tokens_details":{"thinking_tokens":u64::MAX}
                })).map_err(|_| NativeUnavailable::Fidelity)?,
                    Some("model_context_window_exceeded"),
                    NativeResponseStatus::PartialTerminal(NativeUnavailable::Capacity)),
                latency_ms: Some(u64::MAX),
                http_dispatches: u64::MAX,
                observed_bytes: u64::MAX,
                failed_block: Some(u32::MAX),
                view_roles: Vec::new(),
                view_digests: Vec::new(),
            });
            // Count the same next-generation encodings used by the real append.
            let minimum = Self::append_with_identity(
                previous,
                &sizing_lease,
                std::slice::from_ref(&terminal),
                items,
                inputs,
            )?;
            let old_role = previous
                .map(Self::role_bytes)
                .transpose()?
                .unwrap_or_default();
            let new_role = minimum.role_bytes()?;
            let reservation = minimum.capture_reservation()?;
            let source_copy = new_role
                .source_bytes
                .checked_sub(old_role.source_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            let active_copy = minimum.record.active.byte_len.max(
                new_role
                    .active_bytes
                    .checked_sub(old_role.active_bytes)
                    .ok_or(NativeUnavailable::Capacity)?,
            );
            let ledger_copy = new_role
                .ledger_bytes
                .checked_sub(old_role.ledger_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            let source = NATIVE_SOURCE_BYTES
                .checked_sub(reservation.current.source_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            let active = NATIVE_ACTIVE_BYTES
                .checked_sub(reservation.current.active_bytes)
                .and_then(|bytes| {
                    bytes.checked_sub(active_copy.saturating_sub(
                        new_role.active_bytes.saturating_sub(old_role.active_bytes),
                    ))
                })
                .ok_or(NativeUnavailable::Capacity)?;
            let ledger = NATIVE_LEDGER_BYTES
                .checked_sub(reservation.current.ledger_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            let control = NATIVE_CONTROL_BYTES
                .checked_sub(minimum.record.capacity["control_bytes"])
                .ok_or(NativeUnavailable::Capacity)?;
            let ceiling = source.min(active).min(ledger).min(control);
            let copy = source_copy
                .max(active_copy)
                .max(ledger_copy)
                .max(minimum.bytes.len() as u64);
            let response = minimum
                .source
                .responses
                .last()
                .ok_or(NativeUnavailable::Fidelity)?;
            let usage = minimum
                .ledger
                .usage
                .last()
                .ok_or(NativeUnavailable::Fidelity)?;
            let marker = minimum
                .ledger
                .lifecycle
                .terminal
                .get(&format!("{}:{}", lease.request(), u64::MAX))
                .ok_or(NativeUnavailable::Fidelity)?;
            let metadata_bytes = messages_rows(&minimum.messages_metadata)
                .last()
                .map(|entry| native_encoded_len(entry, NATIVE_RESPONSE_BYTES))
                .transpose()?
                .unwrap_or(0);
            let mut minimum_bytes = native_encoded_len(terminal.as_ref(), NATIVE_RESPONSE_BYTES)?
                .checked_add(metadata_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            for bytes in [
                native_encoded_len(response, NATIVE_RESPONSE_BYTES)?,
                native_encoded_len(usage, NATIVE_RESPONSE_BYTES)?,
                native_encoded_len(marker, NATIVE_RESPONSE_BYTES)?,
            ] {
                minimum_bytes = minimum_bytes
                    .checked_add(bytes)
                    .ok_or(NativeUnavailable::Capacity)?;
            }
            if ceiling < minimum_bytes {
                return Err(NativeUnavailable::Capacity);
            }
            Ok((ceiling, copy, minimum_bytes))
        }

        fn capture_reservation(&self) -> Result<NativeGenerationReservation, NativeUnavailable> {
            let mut role = self.role_bytes()?;
            // Any admitted response can open a mixed handoff, even on a completed lineage.
            let (active, ledger, members) = self.terminal_copies()?;
            role.active_bytes = NativeResource::ActiveBytes.admit(role.active_bytes, active)?;
            role.ledger_bytes = NativeResource::LedgerBytes.admit(role.ledger_bytes, ledger)?;
            NativeResource::LedgerMembers.admit(
                members,
                NATIVE_RESPONSE_BLOCKS * 2
                    + 3
                    + if matches!(
                        self.messages_metadata,
                        NativeMessagesMetadataState::Revision3 { .. }
                    ) {
                        3
                    } else {
                        0
                    },
            )?;
            let reservation = NativeGenerationReservation {
                current: role.clone(),
                staging: role.clone(),
                backup: role,
                control_bytes: NATIVE_CONTROL_BYTES,
            };
            reservation.validate()?;
            Ok(reservation)
        }

        pub fn available_capture_bytes(&self) -> Result<u64, NativeUnavailable> {
            let reservation = self.capture_reservation()?;
            let source = NATIVE_SOURCE_BYTES
                .checked_sub(reservation.current.source_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            let ledger = NATIVE_LEDGER_BYTES
                .checked_sub(reservation.current.ledger_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            let active = NATIVE_ACTIVE_BYTES
                .checked_sub(reservation.current.active_bytes)
                .ok_or(NativeUnavailable::Capacity)?;
            Ok(source.min(ledger).min(active))
        }

        pub fn extends(&self, previous: &Self) -> Result<(), NativeUnavailable> {
            if let NativeMessagesMetadataState::Revision3 {
                messages_response_metadata,
            } = &self.messages_metadata
            {
                match &previous.messages_metadata {
                    NativeMessagesMetadataState::Revision3 {
                        messages_response_metadata: old,
                    } => {
                        if !messages_response_metadata.starts_with(old) {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                    }
                    NativeMessagesMetadataState::LegacyUnrecorded => {
                        if messages_response_metadata.len() < previous.ledger.usage.len() {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        for (entry, usage) in messages_response_metadata
                            .iter()
                            .zip(&previous.ledger.usage)
                        {
                            if entry.key != messages_key(usage)
                                || entry.capture
                                    != (NativeMessagesCapture::LegacyUnrecorded {
                                        source_schema: previous.record.schema_version,
                                    })
                            {
                                return Err(NativeUnavailable::InvalidReference);
                            }
                        }
                    }
                }
            }
            if self.record.schema_version < previous.record.schema_version
                || !identity_links(&self.identity).starts_with(identity_links(&previous.identity))
                || !identity_accounting(&self.identity)
                    .starts_with(identity_accounting(&previous.identity))
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            if self.record.lineage.id != previous.record.lineage.id
                || self.record.generation
                    != previous
                        .record
                        .generation
                        .checked_add(1)
                        .ok_or(NativeUnavailable::Capacity)?
                || self
                    .record
                    .previous_checkpoint
                    .as_ref()
                    .map(|r| r.digest.as_str())
                    != Some(digest(&previous.bytes).as_str())
                || !self
                    .source
                    .responses
                    .starts_with(&previous.source.responses)
                || !self
                    .source
                    .ordered_blocks
                    .starts_with(&previous.source.ordered_blocks)
                || !self
                    .source
                    .producing_bindings
                    .starts_with(&previous.source.producing_bindings)
                || !self
                    .source
                    .eligible_snapshots
                    .starts_with(&previous.source.eligible_snapshots)
                || !self
                    .ledger
                    .observations
                    .starts_with(&previous.ledger.observations)
                || !self.ledger.usage.starts_with(&previous.ledger.usage)
                || self.primary_accounting_extends(previous).is_err()
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            for (key, terminal) in &previous.ledger.lifecycle.terminal {
                if self.ledger.lifecycle.terminal.get(key) != Some(terminal) {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            // Join undo on reject (formal addendum 2, lab 758dbc9) is the one transition that may
            // shrink a Completed group back to LivePending: only the members of a response whose
            // primary turned Rejected in this step leave. primary_accounting_extends above already
            // requires the groups to equal abandon_response_effects exactly.
            let old_records = primary_records(&previous.ledger)?;
            let rejected_now: Vec<u64> = primary_records(&self.ledger)?
                .into_iter()
                .filter(|(index, record)| {
                    record.primary_resolution == "Rejected"
                        && old_records.iter().any(|(at, old)| {
                            at == index && old.primary_resolution == "Pending"
                        })
                })
                .map(|(_, record)| record.occurrence)
                .collect();
            for group in &previous.ledger.groups {
                let current = self
                    .ledger
                    .groups
                    .iter()
                    .find(|current| current.key == group.key)
                    .ok_or(NativeUnavailable::InvalidReference)?;
                let join_undone = group.state == "Completed"
                    && current.state == "LivePending"
                    && !current.members.is_empty()
                    && current.members.len() < group.members.len()
                    && group.members.starts_with(&current.members)
                    && group.members[current.members.len()..]
                        .iter()
                        .all(|member| rejected_now.contains(&member.response))
                    && current.duplicate_observations == group.duplicate_observations;
                if join_undone {
                    continue;
                }
                if !current.members.starts_with(&group.members)
                    || !current
                        .duplicate_observations
                        .starts_with(&group.duplicate_observations)
                    || matches!(group.state.as_str(), "Completed" | "AbandonedPending")
                        && current.state != group.state
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            for (key, disposition) in &previous.active.dispositions {
                let rank = |value: &str| match value {
                    "KEEP" => Some(0),
                    "F" => Some(1),
                    "strip" => Some(2),
                    _ => None,
                };
                if rank(disposition)
                    .zip(
                        self.active
                            .dispositions
                            .get(key)
                            .and_then(|value| rank(value)),
                    )
                    .is_none_or(|(old, new)| new < old)
                {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
            Ok(())
        }
    }

    fn snapshot_tools(body: &[u8]) -> Result<Option<NativeToolsRange>, NativeUnavailable> {
        NativeResource::SnapshotPayloadBytes.admit(body.len() as u64, 0)?;
        let mut at = 0;
        let whitespace = |at: &mut usize| {
            while body.get(*at).is_some_and(u8::is_ascii_whitespace) {
                *at += 1;
            }
        };
        whitespace(&mut at);
        if body.get(at) != Some(&b'{') {
            return Err(NativeUnavailable::Fidelity);
        }
        at += 1;
        whitespace(&mut at);
        let mut tools = None;
        let mut keys = std::collections::BTreeSet::new();
        if body.get(at) != Some(&b'}') {
            loop {
                let mut key =
                    serde_json::Deserializer::from_slice(&body[at..]).into_iter::<String>();
                let name = key
                    .next()
                    .ok_or(NativeUnavailable::Fidelity)?
                    .map_err(|_| NativeUnavailable::Fidelity)?;
                if !keys.insert(name.clone()) {
                    return Err(NativeUnavailable::Fidelity);
                }
                at += key.byte_offset();
                whitespace(&mut at);
                if body.get(at) != Some(&b':') {
                    return Err(NativeUnavailable::Fidelity);
                }
                at += 1;
                whitespace(&mut at);
                let start = at;
                let mut value = serde_json::Deserializer::from_slice(&body[at..])
                    .into_iter::<serde_json::Value>();
                value
                    .next()
                    .ok_or(NativeUnavailable::Fidelity)?
                    .map_err(|_| NativeUnavailable::Fidelity)?;
                at += value.byte_offset();
                if name == "tools" {
                    tools = Some(NativeToolsRange {
                        offset: start as u64,
                        byte_len: (at - start) as u64,
                        digest: digest(&body[start..at]),
                    });
                }
                whitespace(&mut at);
                match body.get(at) {
                    Some(b',') => {
                        at += 1;
                        whitespace(&mut at);
                    }
                    Some(b'}') => break,
                    _ => return Err(NativeUnavailable::Fidelity),
                }
            }
        }
        if body.get(at) != Some(&b'}') {
            return Err(NativeUnavailable::Fidelity);
        }
        at += 1;
        whitespace(&mut at);
        if at != body.len() {
            return Err(NativeUnavailable::Fidelity);
        }
        Ok(tools)
    }

    fn validate_snapshot_tools(
        body: &[u8],
        tools: Option<&NativeToolsRange>,
    ) -> Result<(), NativeUnavailable> {
        if snapshot_tools(body)?.as_ref() != tools {
            return Err(NativeUnavailable::InvalidReference);
        }
        Ok(())
    }

    impl NativeCheckpoint {
        pub fn with_snapshot(
            &self,
            body: &[u8],
            binding: NativeBlobRef,
        ) -> Result<Self, NativeUnavailable> {
            self.validate()?;
            let tools = snapshot_tools(body)?;
            if binding.kind != "producing_binding"
                || self
                    .blobs
                    .get(&binding.digest)
                    .is_none_or(|bytes| bytes.len() as u64 != binding.byte_len)
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            let mut next = self.clone();
            next.compound_proof = None;
            next.rewrite_proof = None;
            next.authority_digest = None;
            next.legacy_anchor = None;
            let body = add_raw_blob(&mut next.blobs, &mut next.blob_kinds, "snapshot_body", body)?;
            let snapshot = NativeSnapshot {
                body,
                tools,
                binding,
            };
            next.record.exchange_snapshot = Some(add_json(
                &mut next.blobs,
                &mut next.blob_kinds,
                "snapshot",
                &snapshot,
                NATIVE_SNAPSHOT_BYTES,
            )?);
            next.record.previous_checkpoint = Some(add_raw_blob(
                &mut next.blobs,
                &mut next.blob_kinds,
                "checkpoint",
                &self.bytes,
            )?);
            next.record.generation = self
                .record
                .generation
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            next.record.high_water = next.record.generation;
            next.seal_capacity()?;
            next.validate()?;
            Ok(next)
        }

        /// The next generation of this checkpoint, with the same history.
        /// The compound proof is dropped so the successor can be stored as an
        /// ordinary checkpoint. A late-ack test persists it and leaves `self`
        /// in memory, digest included.
        pub fn successor_generation(&self) -> Result<Self, NativeUnavailable> {
            self.validate()?;
            let mut next = self.clone();
            next.compound_proof = None;
            next.rewrite_proof = None;
            next.compound_lineage = false;
            next.authority_digest = None;
            next.legacy_anchor = None;
            next.record.previous_checkpoint = Some(add_raw_blob(
                &mut next.blobs,
                &mut next.blob_kinds,
                "checkpoint",
                &self.bytes,
            )?);
            next.record.generation = self
                .record
                .generation
                .checked_add(1)
                .ok_or(NativeUnavailable::Capacity)?;
            next.record.high_water = next.record.generation;
            next.bytes = encode_native(&next.record, NATIVE_CONTROL_BYTES)?.into();
            next.seal_capacity()?;
            next.validate()?;
            Ok(next)
        }
    }
    #[cfg(test)]
    mod selected_declaration_fixture_tests {
        use super::*;
        use serde_json::json;

        fn fixture_inputs(
            names: &[&str],
        ) -> (Vec<xai_grok_sampling_types::ToolSpec>, NativeEligibleInputs) {
            let mut entries = Vec::new();
            let tools: Vec<_> = names.iter().enumerate().map(|(position, name)| {
                let spec = xai_grok_sampling_types::ToolSpec {
                    namespace: None,
                    name: (*name).into(), description: Some("Synthetic fixture client".into()),
                    parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
                    exposure: xai_grok_sampling_types::ToolExposure::Deferred,
                };
                let schema: Arc<[u8]> = serde_json::to_vec(&spec.parameters).unwrap().into();
                entries.push(NativeEligibleEntry::checked(position, NativeNamespaceKind::GrokBuild,
                    "fixture".into(), (*name).into(), spec.clone(), schema.clone(),
                    digest(&schema)).unwrap());
                spec
            }).collect();
            let inputs = NativeEligibleInputs::checked(entries, tools.len()).unwrap();
            (tools, inputs)
        }

        fn fixture_checkpoint(case: &str) -> (NativeCheckpoint, Vec<ConversationItem>) {
            let legacy = case.starts_with("v1");
            let exception = if case.ends_with("placeholder") {
                "DeferredToolPlaceholder"
            } else if case == "regex" {
                "tool_search_tool_regex"
            } else if case == "web" {
                "web_search"
            } else {
                "tool_search_tool_bm25"
            };
            let historical_collision =
                case.starts_with("backed-absent") || case.starts_with("collision");
            let names = if historical_collision {
                vec!["ordinary_client", exception]
            } else {
                vec!["ordinary_client"]
            };
            let (_, inputs) = fixture_inputs(&names);
            let mut raw = Vec::new();
            for index in 0..if case == "v2" || case == "v3" { 3 } else { 1 } {
                let id = format!("srvtoolu_fixture_{index}");
                raw.push(json!({"type":"server_tool_use","id":id,"name":"tool_search_tool_bm25","input":{"query":"synthetic"}}));
                let mut references =
                    if case == "ordinary" || index == 0 && (case == "v2" || case == "v3") {
                        vec![json!({"type":"tool_reference","tool_name":"ordinary_client"})]
                    } else {
                        vec![
                            json!({"type":"tool_reference","tool_name":"ordinary_client"}),
                            json!({"type":"tool_reference","tool_name":exception}),
                        ]
                    };
                if legacy || case.starts_with("collision") {
                    references = vec![json!({"type":"tool_reference","tool_name":exception})];
                }
                if case == "unknown" {
                    references.push(json!({"type":"tool_reference","tool_name":"departed_tool"}));
                }
                raw.push(json!({"type":"tool_search_tool_result","tool_use_id":id,
                    "content":{"type":"tool_search_tool_search_result","tool_references":references}}));
            }
            let items: Vec<_> = raw
                .iter()
                .map(|value| ConversationItem::Discovery {
                    item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                        value.clone(),
                    )
                    .unwrap(),
                })
                .collect();
            let mut attempt = NativeAttemptEvidence {
                attempt: 1,
                admitted: true,
                response_started: true,
                provider_response_id: Some(json!("msg_synthetic_fixture")),
                source_stop_reason: Some("end_turn".into()),
                stream_complete: true,
                status: NativeResponseStatus::Accepted,
                blocks: raw
                    .iter()
                    .enumerate()
                    .map(|(index, value)| NativeCapturedBlock {
                        wire_index: index as u32,
                        arrival_ordinal: index as u64,
                        raw: value.to_string(),
                        partial_json: None,
                        state: NativeBlockState::ClosedFaithful,
                    })
                    .collect(),
                usage: BTreeMap::from([
                    ("input_tokens".into(), json!(1)),
                    ("output_tokens".into(), json!(0)),
                ]),
                messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
                latency_ms: Some(1),
                http_dispatches: 1,
                observed_bytes: 1024,
                failed_block: None,
                view_roles: items
                    .iter()
                    .enumerate()
                    .map(|(index, _)| Some((index as u64, "Discovery".into())))
                    .collect(),
                view_digests: items
                    .iter()
                    .map(|item| history_boundary(std::slice::from_ref(item)).unwrap().digest)
                    .collect(),
            };
            if case == "v3" {
                attempt.messages_metadata = serde_json::from_value(json!({"Observed":{
                    "observations":[{"ordinal":0,"kind":"MessageStart","terminal":false,"usage":{"Value":{"input_tokens":1,"output_tokens":0}},"stop_reason":"Null","stop_sequence":"Missing","stop_details":"Missing"},
                        {"ordinal":1,"kind":"MessageDelta","terminal":true,"usage":{"Value":{"input_tokens":1,"output_tokens":0}},"stop_reason":{"Value":"end_turn"},"stop_sequence":"Missing","stop_details":"Missing"}],
                    "finalized":{"usage":{"Value":{"input_tokens":1,"output_tokens":0}},"stop_reason":{"Value":"end_turn"},"stop_sequence":"Missing","stop_details":"Missing","terminal_observation":1},"coverage":"Complete"
                }})).unwrap();
            }
            let lease = NativeCaptureLease::issue(
                "selected-fixture".into(),
                "fixture-request".into(),
                1,
                1,
                NATIVE_SOURCE_BYTES,
            );
            let mut checkpoint = NativeCheckpoint::append_with_identity(
                None,
                &lease,
                &[Arc::new(attempt)],
                &[],
                (!legacy).then_some(&inputs),
            )
            .unwrap();
            if case == "v1-f" {
                checkpoint
                    .active
                    .dispositions
                    .insert(checkpoint.ledger.groups[0].key.clone(), "F".into());
            } else if case == "v2" || case == "v3" {
                checkpoint
                    .active
                    .dispositions
                    .insert(checkpoint.ledger.groups[0].key.clone(), "KEEP".into());
                checkpoint
                    .active
                    .dispositions
                    .insert(checkpoint.ledger.groups[2].key.clone(), "F".into());
            }
            fixture_reseal(&mut checkpoint);
            checkpoint.validate().unwrap();
            (checkpoint, items)
        }

        fn fixture_reseal(checkpoint: &mut NativeCheckpoint) {
            checkpoint.blobs.retain(|digest, _| {
                !matches!(
                    checkpoint.blob_kinds[digest].as_str(),
                    "source" | "active" | "ledger"
                )
            });
            checkpoint
                .blob_kinds
                .retain(|digest, _| checkpoint.blobs.contains_key(digest));
            checkpoint.record.source = add_blob(
                &mut checkpoint.blobs,
                &mut checkpoint.blob_kinds,
                "source",
                source_profile_encoding(&checkpoint.source, &checkpoint.identity).unwrap(),
            )
            .unwrap();
            checkpoint.record.lineage.source_digest = checkpoint.record.source.digest.clone();
            checkpoint.ledger.source_digest = checkpoint.record.source.digest.clone();
            for link in checkpoint
                .ledger
                .accounting
                .iter_mut()
                .chain(&mut checkpoint.active.view_links)
            {
                link.source_digest = checkpoint.record.source.digest.clone();
            }
            if let NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            } = &mut checkpoint.identity
            {
                for witness in eligible_member_accounting {
                    witness.source_digest = checkpoint.record.source.digest.clone();
                }
            }
            checkpoint.record.active = add_json(
                &mut checkpoint.blobs,
                &mut checkpoint.blob_kinds,
                "active",
                &checkpoint.active,
                NATIVE_ACTIVE_BYTES,
            )
            .unwrap();
            checkpoint.ledger.active_digest = checkpoint.record.active.digest.clone();
            checkpoint.record.ledger = add_blob(
                &mut checkpoint.blobs,
                &mut checkpoint.blob_kinds,
                "ledger",
                ledger_profile_encoding(
                    &checkpoint.ledger,
                    &checkpoint.identity,
                    &checkpoint.messages_metadata,
                )
                .unwrap(),
            )
            .unwrap();
            checkpoint.bytes = encode_native(&checkpoint.record, NATIVE_CONTROL_BYTES)
                .unwrap()
                .into();
            checkpoint.seal_capacity().unwrap();
        }

        fn fixture_normalized(checkpoint: &NativeCheckpoint) -> serde_json::Value {
            let (links, accounting) = match &checkpoint.identity {
                NativeIdentityExtension::Revision1Unknown => (json!(null), json!(null)),
                NativeIdentityExtension::Revision2 {
                    eligible_member_links,
                    eligible_member_accounting,
                } => (
                    json!(eligible_member_links),
                    json!(eligible_member_accounting),
                ),
            };
            let messages = match &checkpoint.messages_metadata {
                NativeMessagesMetadataState::LegacyUnrecorded => json!(null),
                NativeMessagesMetadataState::Revision3 {
                    messages_response_metadata,
                } => json!(messages_response_metadata),
            };
            json!({"record":checkpoint.record,"source":checkpoint.source,"active":checkpoint.active,
                "ledger":checkpoint.ledger,"eligible_links":links,"eligible_accounting":accounting,"messages_metadata":messages})
        }

        fn fixture_export(
            directory: &std::path::Path,
            case: &str,
            checkpoint: &NativeCheckpoint,
            items: &[ConversationItem],
            producer: &str,
        ) {
            let decoded = NativeCheckpoint::decode(checkpoint.bytes.to_vec(), |reference| {
                Ok(checkpoint.blobs[&reference.digest].to_vec())
            })
            .unwrap();
            assert!(
                fixture_normalized(&decoded) == fixture_normalized(checkpoint),
                "generated decode mismatch"
            );
            checkpoint.matches_history(items).unwrap();
            std::fs::create_dir_all(directory.join("blobs")).unwrap();
            let mut files = BTreeMap::new();
            for (name, bytes) in [
                ("checkpoint.json".to_owned(), checkpoint.bytes.to_vec()),
                (
                    "history.json".to_owned(),
                    serde_json::to_vec(items).unwrap(),
                ),
                (
                    "expected.json".to_owned(),
                    serde_json::to_vec(&fixture_normalized(&decoded)).unwrap(),
                ),
            ]
            .into_iter()
            .chain(
                decoded
                    .blobs
                    .iter()
                    .map(|(digest, bytes)| (format!("blobs/{digest}"), bytes.to_vec())),
            ) {
                let digest = digest(&bytes);
                std::fs::write(directory.join(&name), bytes).unwrap();
                files.insert(name, digest);
            }
            let manifest = json!({"producer_commit":producer,"profile":checkpoint.record.schema_version,"case":case,"files":files});
            std::fs::write(
                directory.join("case.json"),
                serde_json::to_vec_pretty(&manifest).unwrap(),
            )
            .unwrap();
        }

        #[test]
        fn selected_generate_old_checkpoint_bundles() {
            let Some(directory) = std::env::var_os("SELECTED_COMPAT_GENERATE") else {
                return;
            };
            let producer = std::env::var("SELECTED_ORACLE_PRODUCER").unwrap();
            assert_eq!(producer.len(), 40);
            for case in [
                "v1-nonf",
                "v1-f",
                "v2",
                "v3",
                "backed-absent-bm25",
                "backed-absent-placeholder",
            ] {
                let (checkpoint, items) = fixture_checkpoint(case);
                fixture_export(
                    &std::path::PathBuf::from(&directory).join(case),
                    case,
                    &checkpoint,
                    &items,
                    &producer,
                );
            }
        }

        fn fixture_domain() -> NativeReplayDomain {
            NativeReplayDomain {
                backend: xai_grok_sampling_types::ApiBackend::Messages,
                dialect:
                    xai_grok_sampling_types::conversation::projection::NativeReplayDialect::Messages,
                model: "test".into(),
                row: "selected-fixture".into(),
                provider: "offline".into(),
                deployment: "synthetic".into(),
                deployment_revision: "1".into(),
                endpoint: "http://127.0.0.1/v1/messages".into(),
                principal: "synthetic".into(),
            }
        }

        fn fixture_request(
            items: Vec<ConversationItem>,
            names: &[&str],
        ) -> xai_grok_sampling_types::ConversationRequest {
            let (tools, inputs) = fixture_inputs(names);
            let admission = xai_grok_sampling_types::SearchAdmission::for_row(true, &tools);
            xai_grok_sampling_types::ConversationRequest {
                items,
                tools,
                model: Some("test".into()),
                search_admission: Some(admission),
                native_eligible_inputs: Some(Arc::new(inputs)),
                ..Default::default()
            }
        }

        fn fixture_core(
            checkpoint: &NativeCheckpoint,
            request: &xai_grok_sampling_types::ConversationRequest,
        ) -> Result<NativeHistoryCore, NativeUnavailable> {
            use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
            let route = TargetRoute::new(
                xai_grok_sampling_types::ApiBackend::Messages,
                Boundary::Vertex,
                request.search_admission.unwrap(),
            );
            checkpoint.core_for_request(
                request,
                &route,
                &fixture_domain(),
                &NativePendingContext::default(),
            )
        }

        #[test]
        fn selected_declarations_keep_and_never_load_client_authority() {
            use xai_grok_sampling_types::conversation::projection::NativeHistoryAction::Keep;
            for case in [
                "bm25",
                "placeholder",
                "regex",
                "backed-absent-bm25",
                "backed-absent-placeholder",
            ] {
                let (checkpoint, items) = fixture_checkpoint(case);
                let before = fixture_normalized(&checkpoint);
                let mut request = fixture_request(items, &["ordinary_client"]);
                if case == "regex" {
                    request.server_tools = Some(vec!["tool_search_tool_regex_20251119".into()]);
                }
                let core = fixture_core(&checkpoint, &request).unwrap();
                assert!(
                    core.decision
                        .groups
                        .iter()
                        .all(|group| group.action == Keep),
                    "declared native result must keep: {case}"
                );
                assert_eq!(core.loaded.definitions.len(), 1);
                assert_eq!(
                    core.loaded.definitions[0].invocation_name,
                    "ordinary_client"
                );
                assert!(
                    core.loaded
                        .promotion_names
                        .iter()
                        .all(|name| name == "ordinary_client")
                );
                assert!(
                    core.loaded
                        .names
                        .iter()
                        .all(|(name, _)| name == "ordinary_client")
                );
                let (control, control_items) = fixture_checkpoint("ordinary");
                let control_core = fixture_core(
                    &control,
                    &fixture_request(control_items, &["ordinary_client"]),
                )
                .unwrap();
                assert!(
                    core.loaded == control_core.loaded,
                    "declaration-only references grant no client schema or cache authority"
                );
                assert!(
                    fixture_normalized(&checkpoint) == before,
                    "preparation must not rewrite capture evidence"
                );
                let NativeIdentityExtension::Revision2 {
                    eligible_member_links,
                    ..
                } = &checkpoint.identity
                else {
                    unreachable!()
                };
                assert_eq!(
                    core.accounting.references.len(),
                    eligible_member_links.len()
                );
                for (reference, link) in
                    core.accounting.references.iter().zip(eligible_member_links)
                {
                    assert!(reference.source == link.source && reference.identity == link.identity);
                }
            }
        }

        #[test]
        fn selected_declarations_fail_closed_for_unemitted_and_unknown_names() {
            use xai_grok_sampling_types::conversation::projection::NativeHistoryAction::F;
            for (case, admitted, configured) in [
                ("regex", true, None),
                (
                    "placeholder",
                    false,
                    Some("tool_search_tool_regex_20251119"),
                ),
                ("unknown", true, None),
                ("web", true, Some("web_search_20250305")),
            ] {
                let (checkpoint, items) = fixture_checkpoint(case);
                let mut request = fixture_request(items, &["ordinary_client"]);
                request.search_admission = Some(xai_grok_sampling_types::SearchAdmission::for_row(
                    admitted,
                    &request.tools,
                ));
                request.server_tools = configured.map(|name| vec![name.into()]);
                let body =
                    serde_json::to_value(xai_grok_sampling_types::build_messages_request(&request))
                        .unwrap();
                let tools = body["tools"].as_array().unwrap();
                if !admitted {
                    assert!(
                        tools
                            .iter()
                            .any(|tool| tool["name"] == "tool_search_tool_regex")
                    );
                    assert!(
                        !tools
                            .iter()
                            .any(|tool| tool["name"] == "DeferredToolPlaceholder"
                                || tool["name"] == "tool_search_tool_bm25")
                    );
                }
                if case == "web" {
                    assert!(tools.iter().any(|tool| tool["name"] == "web_search"));
                }
                let core = fixture_core(&checkpoint, &request).unwrap();
                assert!(
                    core.decision.groups.iter().all(|group| group.action == F),
                    "undeclared or unknown result must demote: {case}"
                );
                assert!(core.loaded.definitions.is_empty());
            }
        }

        #[test]
        fn selected_current_client_collision_keeps_client_validation() {
            use xai_grok_sampling_types::conversation::projection::NativeHistoryAction::{F, Keep};
            for (case, name) in [
                ("collision-bm25", "tool_search_tool_bm25"),
                ("collision-placeholder", "DeferredToolPlaceholder"),
            ] {
                let (checkpoint, items) = fixture_checkpoint(case);
                let mut request = fixture_request(items, &["ordinary_client", name]);
                let core = fixture_core(&checkpoint, &request).unwrap();
                assert_eq!(core.decision.groups[0].action, Keep);
                assert!(
                    core.loaded
                        .definitions
                        .iter()
                        .any(|definition| definition.invocation_name == name)
                );
                request.native_eligible_inputs = None;
                assert_eq!(
                    fixture_core(&checkpoint, &request).unwrap().decision.groups[0].action,
                    F
                );
                let (mut tools, _) = fixture_inputs(&["ordinary_client", name]);
                tools[1].parameters =
                    json!({"type":"object","properties":{"changed":{"type":"string"}}});
                request.tools = tools;
                let entries = request
                    .tools
                    .iter()
                    .enumerate()
                    .map(|(position, spec)| {
                        let schema: Arc<[u8]> =
                            serde_json::to_vec(&spec.parameters).unwrap().into();
                        NativeEligibleEntry::checked(
                            position,
                            NativeNamespaceKind::GrokBuild,
                            "fixture".into(),
                            spec.name.clone(),
                            spec.clone(),
                            schema.clone(),
                            digest(&schema),
                        )
                        .unwrap()
                    })
                    .collect();
                request.native_eligible_inputs = Some(Arc::new(
                    NativeEligibleInputs::checked(entries, request.tools.len()).unwrap(),
                ));
                assert_eq!(
                    fixture_core(&checkpoint, &request).unwrap().decision.groups[0].action,
                    F
                );
            }
        }

        #[test]
        fn selected_old_f_remains_f_while_new_declared_group_keeps() {
            use xai_grok_sampling_types::conversation::projection::NativeHistoryAction::{F, Keep};
            let (checkpoint, items) = fixture_checkpoint("v2");
            let source_before = checkpoint.source.clone();
            let core =
                fixture_core(&checkpoint, &fixture_request(items, &["ordinary_client"])).unwrap();
            assert_eq!(
                core.decision
                    .groups
                    .iter()
                    .map(|group| group.action.clone())
                    .collect::<Vec<_>>(),
                vec![Keep, Keep, F]
            );
            assert!(checkpoint.source == source_before);
        }

        fn fixture_decode(
            checkpoint: &NativeCheckpoint,
        ) -> Result<NativeCheckpoint, NativeUnavailable> {
            NativeCheckpoint::decode(checkpoint.bytes.to_vec(), |reference| {
                checkpoint
                    .blobs
                    .get(&reference.digest)
                    .map(|bytes| bytes.to_vec())
                    .ok_or(NativeUnavailable::InvalidReference)
            })
        }

        #[test]
        fn selected_exceptional_backed_snapshot_corruption_refuses() {
            for case in ["backed-absent-bm25", "backed-absent-placeholder"] {
                for fault in ["binding", "schema-kind", "schema-bytes"] {
                    let (mut checkpoint, items) = fixture_checkpoint(case);
                    let old = checkpoint.source.eligible_snapshots[1].clone();
                    let mut snapshot: NativeEligibleSnapshot =
                        serde_json::from_slice(&checkpoint.blobs[&old.digest]).unwrap();
                    if fault == "schema-bytes" {
                        checkpoint.blobs.insert(
                            snapshot.schema.digest.clone(),
                            Arc::from(b"corrupt".as_slice()),
                        );
                    } else {
                        if fault == "binding" {
                            snapshot.binding = add_json(&mut checkpoint.blobs, &mut checkpoint.blob_kinds,
                                "producing_binding", &json!({"request":"different-fixture","generation":1,"origin":{"status":"Unknown"}}), NATIVE_SOURCE_BYTES).unwrap();
                        } else {
                            snapshot.schema.kind = "raw_block".into();
                        }
                        checkpoint.blobs.remove(&old.digest);
                        checkpoint.blob_kinds.remove(&old.digest);
                        let replacement = add_json(
                            &mut checkpoint.blobs,
                            &mut checkpoint.blob_kinds,
                            "eligible_snapshot",
                            &snapshot,
                            NATIVE_SNAPSHOT_BYTES,
                        )
                        .unwrap();
                        checkpoint.source.eligible_snapshots[1] = replacement.clone();
                        let NativeIdentityExtension::Revision2 {
                            eligible_member_links,
                            ..
                        } = &mut checkpoint.identity
                        else {
                            unreachable!()
                        };
                        for link in eligible_member_links {
                            if let NativeEligibleMemberIdentity::Backed { eligible_ref } =
                                &mut link.identity
                            {
                                if *eligible_ref == old {
                                    *eligible_ref = replacement.clone();
                                }
                            }
                        }
                    }
                    fixture_reseal(&mut checkpoint);
                    assert!(
                        matches!(
                            checkpoint.validate(),
                            Err(NativeUnavailable::InvalidReference)
                        ),
                        "validator must reject {case} {fault}"
                    );
                    let expected = if fault == "schema-kind" {
                        NativeUnavailable::UnsupportedVersion
                    } else {
                        NativeUnavailable::InvalidReference
                    };
                    assert_eq!(
                        fixture_decode(&checkpoint).err(),
                        Some(expected),
                        "decoder must reject {case} {fault} with the ruled error"
                    );
                    assert!(
                        matches!(
                            fixture_core(
                                &checkpoint,
                                &fixture_request(items, &["ordinary_client"])
                            ),
                            Err(NativeUnavailable::InvalidReference)
                        ),
                        "core must reject {case} {fault}"
                    );
                }
            }
        }

        #[test]
        fn selected_malformed_identity_evidence_refuses() {
            for fault in ["missing-link", "witness-digest", "capacity"] {
                let (mut checkpoint, items) = fixture_checkpoint("bm25");
                let NativeIdentityExtension::Revision2 {
                    eligible_member_links,
                    ..
                } = &mut checkpoint.identity
                else {
                    unreachable!()
                };
                if fault == "missing-link" {
                    eligible_member_links.pop();
                }
                if fault == "capacity" {
                    eligible_member_links.last_mut().unwrap().identity =
                        NativeEligibleMemberIdentity::Unavailable {
                            reason: NativeUnavailable::Capacity,
                        };
                }
                fixture_reseal(&mut checkpoint);
                if fault == "witness-digest" {
                    let NativeIdentityExtension::Revision2 {
                        eligible_member_accounting,
                        ..
                    } = &mut checkpoint.identity
                    else {
                        unreachable!()
                    };
                    eligible_member_accounting.last_mut().unwrap().source_digest = "0".repeat(64);
                    checkpoint.blobs.remove(&checkpoint.record.ledger.digest);
                    checkpoint
                        .blob_kinds
                        .remove(&checkpoint.record.ledger.digest);
                    checkpoint.record.ledger = add_blob(
                        &mut checkpoint.blobs,
                        &mut checkpoint.blob_kinds,
                        "ledger",
                        ledger_profile_encoding(
                            &checkpoint.ledger,
                            &checkpoint.identity,
                            &checkpoint.messages_metadata,
                        )
                        .unwrap(),
                    )
                    .unwrap();
                    checkpoint.bytes = encode_native(&checkpoint.record, NATIVE_CONTROL_BYTES)
                        .unwrap()
                        .into();
                    checkpoint.seal_capacity().unwrap();
                }
                assert!(
                    matches!(
                        fixture_decode(&checkpoint),
                        Err(NativeUnavailable::InvalidReference)
                    ),
                    "decode must reject {fault}"
                );
                assert!(
                    matches!(
                        fixture_core(&checkpoint, &fixture_request(items, &["ordinary_client"])),
                        Err(NativeUnavailable::InvalidReference)
                    ),
                    "core must reject {fault}"
                );
            }
        }

        #[test]
        fn selected_legacy_capture_upgrade_supplies_declaration_witnesses() {
            use xai_grok_sampling_types::conversation::projection::NativeHistoryAction::{F, Keep};
            for case in ["v1-nonf", "v1-f"] {
                let (checkpoint, items) = fixture_checkpoint(case);
                let request = fixture_request(items.clone(), &["ordinary_client"]);
                assert_eq!(
                    fixture_core(&checkpoint, &request).unwrap().decision.groups[0].action,
                    F
                );
                let text = json!({"type":"text","text":"synthetic capture upgrade"});
                let attempt = NativeAttemptEvidence {
                    attempt: 1,
                    admitted: true,
                    response_started: true,
                    provider_response_id: Some(json!("msg_upgrade")),
                    source_stop_reason: Some("end_turn".into()),
                    stream_complete: true,
                    status: NativeResponseStatus::Accepted,
                    blocks: vec![NativeCapturedBlock {
                        wire_index: 0,
                        arrival_ordinal: 0,
                        raw: text.to_string(),
                        partial_json: None,
                        state: NativeBlockState::ClosedFaithful,
                    }],
                    usage: BTreeMap::new(),
                    messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
                    latency_ms: Some(1),
                    http_dispatches: 1,
                    observed_bytes: 128,
                    failed_block: None,
                    view_roles: vec![],
                    view_digests: vec![],
                };
                let lease = NativeCaptureLease::issue(
                    "selected-fixture".into(),
                    "upgrade-request".into(),
                    2,
                    2,
                    NATIVE_SOURCE_BYTES,
                );
                let upgraded = NativeCheckpoint::append_with_identity(
                    Some(&checkpoint),
                    &lease,
                    &[Arc::new(attempt)],
                    &items,
                    request.native_eligible_inputs.as_deref(),
                )
                .unwrap();
                assert_eq!(upgraded.record.schema_version, 2);
                let core = fixture_core(&upgraded, &request).unwrap();
                assert_eq!(
                    core.decision.groups[0].action,
                    if case == "v1-f" { F } else { Keep }
                );
                assert!(core.loaded.definitions.is_empty());
                upgraded.validate().unwrap();
            }
        }

        #[test]
        fn selected_historical_backed_declarations_keep_without_current_client() {
            use xai_grok_sampling_types::conversation::projection::NativeHistoryAction::Keep;
            for case in ["backed-absent-bm25", "backed-absent-placeholder"] {
                let (checkpoint, items) = fixture_checkpoint(case);
                let original = fixture_normalized(&checkpoint);
                let core = fixture_core(&checkpoint, &fixture_request(items, &["ordinary_client"]))
                    .unwrap();
                assert!(
                    core.decision
                        .groups
                        .iter()
                        .all(|group| group.action == Keep),
                    "historical declaration snapshot must keep: {case}"
                );
                assert!(
                    core.loaded
                        .definitions
                        .iter()
                        .all(|definition| definition.invocation_name == "ordinary_client")
                );
                assert_eq!(core.loaded.definitions.len(), 1);
                for member in &core.decision.members {
                    let block = checkpoint
                        .source
                        .ordered_blocks
                        .iter()
                        .find(|block| block.coordinates == member.source)
                        .unwrap();
                    let raw: serde_json::Value =
                        serde_json::from_slice(&checkpoint.blobs[&block.block.digest]).unwrap();
                    assert!(member.raw.as_ref() == Some(&raw));
                }
                assert!(fixture_normalized(&checkpoint) == original);
            }
        }
        #[test]
        fn selected_unknown_reference_atomically_demotes() {
            let (checkpoint, items) = fixture_checkpoint("unknown");
            let core =
                fixture_core(&checkpoint, &fixture_request(items, &["ordinary_client"])).unwrap();
            assert_eq!(
                core.decision.groups[0].action,
                xai_grok_sampling_types::conversation::projection::NativeHistoryAction::F
            );
        }

        #[test]
        fn selected_undeclared_regex_reference_atomically_demotes() {
            let (checkpoint, items) = fixture_checkpoint("regex");
            let core =
                fixture_core(&checkpoint, &fixture_request(items, &["ordinary_client"])).unwrap();
            assert_eq!(
                core.decision.groups[0].action,
                xai_grok_sampling_types::conversation::projection::NativeHistoryAction::F
            );
        }

        #[test]
        fn post_seal_request_rewrite_logs_defect_and_returns_stale_history() {
            use xai_grok_sampling_types::conversation::native_search_history::*;
            use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};

            #[derive(Clone, Default)]
            struct DefectErrorLog(Arc<std::sync::Mutex<Vec<String>>>);
            struct DefectFields(String);
            impl tracing::field::Visit for DefectFields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write;
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
            impl tracing::Subscriber for DefectErrorLog {
                fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                    *metadata.level() <= tracing::Level::ERROR
                }
                fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                    tracing::span::Id::from_u64(1)
                }
                fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
                fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
                fn event(&self, event: &tracing::Event<'_>) {
                    let mut fields = DefectFields(String::new());
                    event.record(&mut fields);
                    self.0
                        .lock()
                        .unwrap()
                        .push(format!("{}{}", event.metadata().level(), fields.0));
                }
                fn enter(&self, _: &tracing::span::Id) {}
                fn exit(&self, _: &tracing::span::Id) {}
            }

            let (checkpoint, items) = fixture_checkpoint("bm25");
            let domain = fixture_domain();
            let mut request = fixture_request(items.clone(), &["ordinary_client"]);
            let route = TargetRoute::new(
                xai_grok_sampling_types::ApiBackend::Messages,
                Boundary::Vertex,
                request.search_admission.unwrap(),
            );
            let history = history_boundary(&items).unwrap();
            let issuer = NativeHistoryAuthorityIssuer::default();
            let owner = issuer
                .issue_owner(
                    NativeHistorySealPurpose::OwningPrimary,
                    1,
                    checkpoint.record.lineage.id.clone(),
                    1,
                )
                .unwrap();
            let capture = NativeHistoryCapture {
                history: history.clone(),
                history_revision: 1,
                lineage: checkpoint.record.lineage.clone(),
                native_generation: checkpoint.record.generation,
                high_water: checkpoint.record.high_water,
                projection_revision: checkpoint.active.projection_revision,
                strict_append_sequence: 1,
                binding_generation: 1,
                install_generation: 1,
                issued_request: "00000000-0000-4000-8000-000000000013".into(),
                target: domain,
                execution: NativeHistoryExecution::Server,
                original_admission: request.search_admission.unwrap(),
                versions: NativeHistoryVersions {
                    schema: 2,
                    policy: 1,
                    projection: 1,
                    reader: 2,
                    limits: 1,
                },
            };
            let seal = issuer.issue_bound(&owner, capture.clone()).unwrap();
            let context = NativeHistoryRequestContext::captured(
                NativeHistoryRequirement::Selected,
                capture.clone(),
                NativeHistoryWriteAuthority::OwningPrimary {
                    lineage: checkpoint.record.lineage.id.clone(),
                    binding_generation: 1,
                    request: capture.issued_request.clone(),
                },
            );
            let mapping_entries: Vec<NativeHistoryMappingEntry> = items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let item_digest = history_boundary(std::slice::from_ref(item)).unwrap().digest;
                    NativeHistoryMappingEntry::durable(
                        index as u32,
                        item_digest.clone(),
                        item_digest,
                        vec![NativeHistoryTransform::Kept],
                        None,
                    )
                })
                .collect();
            let durable_history_bytes: Arc<[u8]> = serde_json::to_vec(&items).unwrap().into();
            let preparation = NativeBoundPreparation::issued(
                NativeHistoryRequirement::Selected,
                NativePreparationGrant::OwningPrimary,
                capture.issued_request.clone(),
                history.clone(),
                NativeHistoryTransformMapping::checked(history.clone(), history, mapping_entries)
                    .unwrap(),
                Some(1),
                Some(1),
                1,
                1,
            )
            .with_issued_context(context, seal, durable_history_bytes)
            .unwrap();

            request
                .items
                .push(ConversationItem::user("post-seal rewrite"));

            let logs = DefectErrorLog::default();
            let _guard = tracing::subscriber::set_default(logs.clone());
            let result = checkpoint.prepare_projection(&preparation, &request, &route);
            assert!(
                matches!(result, Err(NativeUnavailable::StaleHistory)),
                "post-seal rewrite must return StaleHistory: {result:?}"
            );
            let defect_count = logs
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| {
                    line.contains(
                        "native history defect: request items were rewritten after the sealed mapping",
                    )
                })
                .count();
            assert_eq!(defect_count, 1);
        }
    }
}

/// Outcome of a conversation image strip, as acknowledged by the actor.
/// Typed so a dead actor can never masquerade as "stripped nothing".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripOutcome {
    /// Stripped and durably persisted; `stripped` counts the stored
    /// occurrences replaced (a URL stored twice counts twice).
    Applied { stripped: usize },
    /// No stored image matched the requested URLs; nothing changed.
    NoMatch,
    /// Stripped in memory, but the backup or disk write failed, or the
    /// acknowledgement was lost mid-flight. Treated as not persisted: the
    /// stored file may still carry the images and the next load re-poisons.
    WriteFailed { stripped: usize },
    /// The chat-state actor is gone; the strip may not have happened at all.
    ActorUnavailable,
}

// ============================================================================
// Mock (test double) — channel-based, no locks, no atomics
// ============================================================================

/// A record of a persistence call, sent over a channel to the test.
#[derive(Debug, Clone)]
pub enum PersistenceRecord {
    /// A single message was persisted.
    Message(ConversationItem),
    /// A persistence-acknowledged switch append was requested.
    AcknowledgedMessage(ConversationItem),
    /// The full history was replaced.
    ReplaceHistory(Vec<ConversationItem>),
    /// A backup-gated, disk-acknowledged strip rewrite was requested.
    ReplaceHistoryForStrip(Vec<ConversationItem>),
    /// A flush was requested.
    Flush,
    NativeGeneration(std::sync::Arc<native::NativeCheckpoint>),
}

/// Test implementation: sends every call as a [`PersistenceRecord`] over a
/// channel. The test holds the [`MockPersistenceReceiver`] to inspect what
/// the actor did. No locks, no atomics — just message passing.
pub struct MockChatPersistence {
    tx: mpsc::UnboundedSender<PersistenceRecord>,
    /// When set, strip rewrites ack an I/O error instead of success:
    /// pins the honest-failure half of the [`StripOutcome`] contract.
    fail_strip_writes: bool,
    persistence_ack_tx:
        Option<mpsc::UnboundedSender<oneshot::Sender<Result<StrictAppendAck, StrictAppendError>>>>,
    persisted_working_directory_switches: Vec<ConversationItem>,
}

/// Receiver side of the mock. Held by the test to drain and inspect records.
pub struct MockPersistenceReceiver {
    rx: mpsc::UnboundedReceiver<PersistenceRecord>,
    persistence_ack_rx: Option<
        mpsc::UnboundedReceiver<oneshot::Sender<Result<StrictAppendAck, StrictAppendError>>>,
    >,
}

impl MockChatPersistence {
    /// Create a paired (mock, receiver). Give the mock to the actor, keep the
    /// receiver in the test.
    pub fn new() -> (Self, MockPersistenceReceiver) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                fail_strip_writes: false,
                persistence_ack_tx: None,
                persisted_working_directory_switches: Vec::new(),
            },
            MockPersistenceReceiver {
                rx,
                persistence_ack_rx: None,
            },
        )
    }

    /// Create a mock whose strip rewrites fail at "disk": the ack carries
    /// an error, so callers must surface `StripOutcome::WriteFailed`.
    pub fn new_failing_strip_writes() -> (Self, MockPersistenceReceiver) {
        let (mut mock, rx) = Self::new();
        mock.fail_strip_writes = true;
        (mock, rx)
    }

    /// Create a mock whose persistence acknowledgement is test-controlled.
    pub fn new_with_manual_persistence_ack() -> (Self, MockPersistenceReceiver) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (persistence_ack_tx, persistence_ack_rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                fail_strip_writes: false,
                persistence_ack_tx: Some(persistence_ack_tx),
                persisted_working_directory_switches: Vec::new(),
            },
            MockPersistenceReceiver {
                rx,
                persistence_ack_rx: Some(persistence_ack_rx),
            },
        )
    }
}

impl MockPersistenceReceiver {
    /// Drain all pending records from the channel.
    pub fn drain(&mut self) -> Vec<PersistenceRecord> {
        let mut records = Vec::new();
        while let Ok(record) = self.rx.try_recv() {
            records.push(record);
        }
        records
    }

    /// Receive the next manual persistence acknowledgement sender.
    pub async fn next_persistence_ack(
        &mut self,
    ) -> Option<oneshot::Sender<Result<StrictAppendAck, StrictAppendError>>> {
        match &mut self.persistence_ack_rx {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }

    /// Collect all `Message` items received so far (drains the channel).
    pub fn messages(&mut self) -> Vec<ConversationItem> {
        self.drain()
            .into_iter()
            .filter_map(|r| match r {
                PersistenceRecord::Message(item) => Some(item),
                _ => None,
            })
            .collect()
    }
}

impl ChatPersistence for MockChatPersistence {
    fn read_native_history(
        &mut self,
    ) -> oneshot::Receiver<
        Result<
            native::NativeRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Ok(native::NativeRead {
            lineage: "mock".into(),
            checkpoint: None,
        }));
        rx
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: native::NativeWrite,
    ) -> oneshot::Receiver<
        Result<
            native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = oneshot::channel();
        let result = if self.fail_strip_writes {
            Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence)
        } else {
            self.tx.send(PersistenceRecord::NativeGeneration(write.checkpoint.clone()))
                .map(|_| native::NativeAppendAck::Applied {
                    generation: write.checkpoint.record.generation,
                    digest: native::digest(&write.checkpoint.bytes),
                })
                .map_err(|_| xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence)
        };
        let _ = tx.send(result);
        rx
    }
    fn persist_message(&mut self, item: &ConversationItem) {
        let _ = self.tx.send(PersistenceRecord::Message(item.clone()));
    }

    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> oneshot::Receiver<Result<StrictAppendAck, StrictAppendError>> {
        let (reply, receiver) = oneshot::channel();
        let sent = self
            .tx
            .send(PersistenceRecord::AcknowledgedMessage(item.clone()))
            .map_err(|_| {
                StrictAppendError::NotCommitted(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "mock persistence closed",
                ))
            });
        if let Err(error) = sent {
            let _ = reply.send(Err(error));
        } else if let Some(ack_tx) = &self.persistence_ack_tx {
            let _ = ack_tx.send(reply);
        } else {
            let generation = item.working_directory_switch_generation();
            let acknowledgement = self
                .persisted_working_directory_switches
                .iter()
                .find(|persisted| persisted.working_directory_switch_generation() == generation)
                .cloned()
                .map_or(StrictAppendAck::Appended, StrictAppendAck::AlreadyPresent);
            if matches!(&acknowledgement, StrictAppendAck::Appended) {
                self.persisted_working_directory_switches.push(item.clone());
            }
            let _ = reply.send(Ok(acknowledgement));
        }
        receiver
    }

    fn replace_history(&mut self, items: &[ConversationItem]) {
        let _ = self
            .tx
            .send(PersistenceRecord::ReplaceHistory(items.to_vec()));
    }

    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> oneshot::Receiver<io::Result<()>> {
        let (reply, receiver) = oneshot::channel();
        let _ = self
            .tx
            .send(PersistenceRecord::ReplaceHistoryForStrip(items.to_vec()));
        let ack = if self.fail_strip_writes {
            Err(io::Error::new(io::ErrorKind::StorageFull, "mock disk full"))
        } else {
            Ok(())
        };
        let _ = reply.send(ack);
        receiver
    }

    fn flush(&mut self) {
        let _ = self.tx.send(PersistenceRecord::Flush);
    }
}

// ============================================================================
// Null (noop) — for benchmarks / scenarios where persistence is unwanted
// ============================================================================

/// No-op implementation: discards everything (for benchmarks / noop scenarios).
pub struct NullChatPersistence;

impl ChatPersistence for NullChatPersistence {
    fn persist_message(&mut self, _item: &ConversationItem) {}
    fn persist_working_directory_switch_and_ack(
        &mut self,
        _item: &ConversationItem,
    ) -> oneshot::Receiver<Result<StrictAppendAck, StrictAppendError>> {
        let (reply, receiver) = oneshot::channel();
        let _ = reply.send(Ok(StrictAppendAck::Appended));
        receiver
    }
    fn replace_history(&mut self, _items: &[ConversationItem]) {}
    fn replace_history_for_strip_and_ack(
        &mut self,
        _items: &[ConversationItem],
    ) -> oneshot::Receiver<io::Result<()>> {
        let (reply, receiver) = oneshot::channel();
        let _ = reply.send(Ok(()));
        receiver
    }
    fn flush(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_persistence_records_messages() {
        let (mut mock, mut rx) = MockChatPersistence::new();
        let item = ConversationItem::system("test");
        mock.persist_message(&item);
        let records = rx.drain();
        assert_eq!(records.len(), 1);
        assert!(matches!(
            records.first(),
            Some(PersistenceRecord::Message(_))
        ));
    }

    #[test]
    fn mock_persistence_records_multiple_messages() {
        let (mut mock, mut rx) = MockChatPersistence::new();
        mock.persist_message(&ConversationItem::system("a"));
        mock.persist_message(&ConversationItem::user("b"));
        mock.persist_message(&ConversationItem::assistant("c"));
        assert_eq!(rx.messages().len(), 3);
    }

    #[test]
    fn mock_persistence_records_replace_history() {
        let (mut mock, mut rx) = MockChatPersistence::new();
        mock.replace_history(&[ConversationItem::system("a"), ConversationItem::system("b")]);
        let records = rx.drain();
        assert_eq!(records.len(), 1);
        match records.first() {
            Some(PersistenceRecord::ReplaceHistory(items)) => assert_eq!(items.len(), 2),
            other => panic!("expected ReplaceHistory, got {other:?}"),
        }
    }

    #[test]
    fn mock_persistence_records_flush() {
        let (mut mock, mut rx) = MockChatPersistence::new();
        mock.flush();
        mock.flush();
        let records = rx.drain();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|r| matches!(r, PersistenceRecord::Flush))
        );
    }

    #[tokio::test]
    async fn mock_persistence_deduplicates_working_directory_generation() {
        let (mut mock, _rx) = MockChatPersistence::new();
        let first = ConversationItem::working_directory_switch("authoritative", 4);
        assert!(matches!(
            mock.persist_working_directory_switch_and_ack(&first)
                .await
                .unwrap()
                .unwrap(),
            StrictAppendAck::Appended
        ));
        assert!(matches!(
            mock.persist_working_directory_switch_and_ack(
                &ConversationItem::working_directory_switch("retry", 4),
            )
            .await
            .unwrap()
            .unwrap(),
            StrictAppendAck::AlreadyPresent(item) if item.text_content() == "authoritative"
        ));
    }
}
