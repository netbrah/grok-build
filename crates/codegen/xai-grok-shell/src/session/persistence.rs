//! The session store orders chat and persistence messages. Its private FIFO serializes local writes.
//!
//! # Loss contract on hard power loss
//!
//! - Fire-and-forget writes (streamed chunks, mid-turn tool records, feedback / btw_history appends) are buffered.
//!   Anything since the last barrier may be lost, bounded to the actively-running turn's tail.
//! - Anything a caller awaits (`FlushAndAck`, `AppendUpdateDurablyAndAck`, `AppendCwdSwitchAndAck`) is on stable media when the ack fires.
//!   A barrier syncs only the files dirtied since the last one.
//!   A failed buffered write (chat append, streamed update, …) latches until the next barrier.
//!   That barrier then returns the error instead of acking a sync of stale or missing bytes.
//! - Atomic-rename writes fsync the temp file before the rename, so replacing a file yields the old or the new content, never garbage.
//!   A create additionally syncs the containing directory, and session-dir creation syncs every directory the new chain is created into.
//!   So a first-time create (a session's first `summary.json`, and the session directory holding it) is durable once the write returns.
//!   Windows has no directory fsync; there NTFS metadata journaling can roll a very recent create back to absent, never to garbage.

#[path = "store_actor.rs"]
pub(crate) mod store_actor;

use chrono::{DateTime, Utc};
use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::StorageMode;

use crate::remote::RemoteSync;

use crate::sampling::Client as OaiCompatClient;
use crate::sampling::ConversationItem;
use crate::session::export::ExportedMetadata;
use xai_grok_workspace::session::file_state::RewindPoint;

use crate::session::signals::SessionSignals;
use crate::session::storage::relocation::{RelocationError, RelocationView};
use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
use crate::session::visibility::ClassifiedSessionKind;
use crate::tools::todo::TodoState;
use crate::util::grok_home::grok_home;
use agent_client_protocol as acp;
use xai_acp_lib::AcpAgentGatewaySender as GatewaySender;
use xai_grok_sampling_types::ReasoningEffort;

use crate::extensions::notification::{
    DISK_FULL_ERROR_TYPE, DISK_FULL_USER_MESSAGE, RetryState,
    SessionNotification as XaiSessionNotification, SessionUpdate as XaiSessionUpdate,
};
use crate::session::info::Info;
use tokio::sync::{mpsc, watch};

/// - Version 0: Legacy ChatRequestMessage format (default for old sessions)
/// - Version 1: ConversationItem format (used for new sessions)
pub const CHAT_FORMAT_VERSION: u8 = 1;

/// Maximum Unicode scalars in a session title (`/rename`, dashboard editor, and the `x.ai/session/rename` ext boundary).
/// Counted after control-strip and trim.
pub const MAX_TITLE_SCALARS: usize = 100;

/// UTF-8 byte ceiling before we bother stripping controls.
/// 4 bytes/scalar plus slack so a handful of C0 bytes that will be stripped don't trip a false reject.
/// Anything larger is already over the scalar cap.
pub const MAX_TITLE_BYTES: usize = MAX_TITLE_SCALARS * 4 + 64;

/// C0/C1 plus the bidi/format overrides the dashboard rename editor already rejects.
/// Shared by the persist path (drops these chars) and the display path (replaces them with U+FFFD) so the character class cannot drift.
#[inline]
pub fn is_forbidden_title_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Drop C0/C1 and bidi/format controls, then trim.
/// A title therefore cannot carry terminal escapes or RTL overrides into `display_name` / `summary.json`.
/// Already-clean input is borrowed (trim is a subslice); only a title that actually contains forbidden chars allocates.
pub fn sanitize_rename_title(title: &str) -> Cow<'_, str> {
    if title.chars().any(is_forbidden_title_char) {
        let mut cleaned: String = title
            .chars()
            .filter(|c| !is_forbidden_title_char(*c))
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.len() != cleaned.len() {
            cleaned = trimmed.to_string();
        }
        Cow::Owned(cleaned)
    } else {
        Cow::Borrowed(title.trim())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedRenameTitle {
    Manual(String),
    ResetToAuto,
}

/// Applies the shared `x.ai/session/rename` title boundary.
pub fn validate_rename_title(
    title: &str,
    reset_to_auto: bool,
) -> Result<ValidatedRenameTitle, acp::Error> {
    if reset_to_auto {
        if !sanitize_rename_title(title).is_empty() {
            return Err(
                acp::Error::invalid_request().data("title must be empty when resetToAuto is set")
            );
        }
        return Ok(ValidatedRenameTitle::ResetToAuto);
    }
    if title.len() > MAX_TITLE_BYTES {
        return Err(acp::Error::invalid_request().data("title too large"));
    }
    let title = sanitize_rename_title(title).into_owned();
    if title.is_empty() {
        return Err(acp::Error::invalid_request().data("title must not be blank"));
    }
    if title.chars().count() > MAX_TITLE_SCALARS {
        return Err(acp::Error::invalid_request().data(format!(
            "title too long (max {MAX_TITLE_SCALARS} characters after removing control characters)"
        )));
    }
    Ok(ValidatedRenameTitle::Manual(title))
}

/// Sanitize then cap. `None` when the result is blank.
/// Overlong titles are truncated (ingest/pull defense); the ext rename path rejects instead.
pub fn sanitize_and_cap_title(title: &str) -> Option<String> {
    let cleaned = sanitize_rename_title(title);
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() <= MAX_TITLE_SCALARS {
        Some(cleaned.into_owned())
    } else {
        Some(cleaned.chars().take(MAX_TITLE_SCALARS).collect())
    }
}

#[derive(Debug, Clone)]
pub struct PersistenceContentChunk {
    content_chunks: Vec<acp::ContentBlock>,
}

impl PersistenceContentChunk {
    pub(crate) fn new(content_chunks: Vec<acp::ContentBlock>) -> Self {
        Self { content_chunks }
    }
}

/// Mirrors generated titles to the session registry after local persistence succeeds.
#[derive(Clone)]
pub(crate) struct RegistryGeneratedTitleSync {
    pub client: crate::agent::session_registry_client::SessionRegistryClient,
    pub suppress_for_zdr: bool,
}

use crate::session::storage::SessionUpdate;
use serde::{Deserialize, Serialize};

// /btw side question persistence types

/// A single /btw side question entry persisted to `btw_history.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BtwEntry {
    pub btw_session_id: String,
    pub parent_session_id: String,
    pub asked_at: DateTime<Utc>,
    pub question: String,
    /// The model's response (empty if failed).
    pub answer: String,
    pub model: String,
    pub success: bool,
    /// Error message if failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Model-call attempts made (1 means no retry).
    /// Entries written before this field existed deserialize as 1.
    #[serde(default = "default_btw_attempts")]
    pub attempts: u32,
}

fn default_btw_attempts() -> u32 {
    1
}

// Local feedback persistence types

/// A feedback entry persisted to `~/.grok/sessions/.../feedback.jsonl`.
///
/// Uses a tagged enum so different feedback types are self-describing in the JSONL file (currently only `UserFeedback`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LocalFeedbackEntry {
    /// Regular user feedback (spontaneous or solicited via heuristics)
    UserFeedback(UserFeedbackEntry),
}

/// A user feedback entry (thumbs, stars, text, or dismiss).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserFeedbackEntry {
    pub submitted_at: DateTime<Utc>,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_number: Option<i64>,
    /// Whether this was a response to a server-initiated FeedbackRequest
    pub solicited: bool,
    /// The feedback request ID (only set for solicited feedback)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// True if the user dismissed the feedback request without responding
    #[serde(default, skip_serializing_if = "is_false")]
    pub dismissed: bool,
    /// The full submission payload (omitted when dismissed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission: Option<prod_mc_cli_chat_proxy_types::feedback_types::FeedbackSubmission>,
}

/// Helper for `#[serde(skip_serializing_if)]` on bool fields.
pub(crate) fn is_false(v: &bool) -> bool {
    !v
}

#[cfg(test)]
#[path = "persistence_feedback_tests.rs"]
mod feedback_tests;

#[derive(Debug, Clone)]
pub struct CopiedSessionFile {
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct SessionStateCopy {
    pub files: Vec<CopiedSessionFile>,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum PersistenceMsg {
    #[doc(hidden)]
    AttachChat(Box<store_actor::AttachChat>),
    #[doc(hidden)]
    DispatchChat(Box<store_actor::DispatchChat>),
    #[doc(hidden)]
    PublishOutput(Box<store_actor::OutputWrite>),
    #[doc(hidden)]
    RecordReceipt(Box<store_actor::ReceiptWrite>),
    #[doc(hidden)]
    StepStore(Box<store_actor::StepStoreOp>),
    #[doc(hidden)]
    ReadOutput {
        reference: String,
        reply: tokio::sync::oneshot::Sender<io::Result<Vec<u8>>>,
    },
    #[doc(hidden)]
    Resume {
        respond_to:
            tokio::sync::oneshot::Sender<io::Result<crate::session::storage::PersistedDataLight>>,
    },
    #[doc(hidden)]
    Retire(store_actor::Retire),
    #[cfg(test)]
    WorkerForTest(tokio::sync::oneshot::Sender<tokio::task::AbortHandle>),
    Update(SessionUpdate),
    AppendUpdateDurablyAndAck {
        update: SessionUpdate,
        respond_to:
            tokio::sync::oneshot::Sender<Result<(), crate::session::storage::AppendUpdateError>>,
    },
    ContentChunk(PersistenceContentChunk),
    Chat(ConversationItem),
    AppendCwdSwitchAndAck {
        item: ConversationItem,
        respond_to: tokio::sync::oneshot::Sender<
            Result<xai_chat_state::StrictAppendAck, xai_chat_state::StrictAppendError>,
        >,
    },
    /// Replace the entire chat history (used for compaction)
    ReplaceChatHistory(Vec<ConversationItem>),
    PublishCompaction {
        expected: xai_chat_state::CompactionSnapshot,
        commit: Box<xai_chat_state::persistence::CompactionCommit>,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    PersistHistoryRewriteAndAck {
        expected: xai_chat_state::CompactionSnapshot,
        items: Vec<ConversationItem>,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    RecordToolIntent {
        fence: xai_chat_state::persistence::AttemptFence,
        items: Vec<ConversationItem>,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    Rewind {
        expected: xai_chat_state::CompactionSnapshot,
        items: Vec<ConversationItem>,
        target: usize,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    SyncAndPin {
        respond_to:
            tokio::sync::oneshot::Sender<io::Result<crate::session::SessionTranscriptReader>>,
    },
    /// Persist the attach winner's identity and seed the writeback cache.
    StampSessionIdentity {
        identity: SessionIdentity,
        respond_to: tokio::sync::oneshot::Sender<io::Result<SessionIdentity>>,
    },
    /// Push a just-minted logical agent into the writeback cache.
    SetRemoteAgentId(String),
    CurrentModel {
        model_id: acp::ModelId,
        /// The active agent, persisted so session resume doesn't depend on the mutable model catalog.
        agent: PersistedAgent,
        reasoning_effort: Option<Option<ReasoningEffort>>,
        /// Outer `None` keeps the saved context window. `Some(None)` resets it to the model default.
        context_window: Option<Option<std::num::NonZeroU64>>,
    },
    PlanState(TodoState),
    PlanModeState(crate::session::plan_mode::PlanModeSnapshot),
    /// The tool-search route a primary request is being sent with (search-mode-resume).
    SearchRoute(PersistedSearchRoute),
    RewindPoint(RewindPoint),
    /// Truncate rewind points from a specific prompt index (inclusive).
    /// Syncs the persisted file with the in-memory FileStateTracker after rewind.
    TruncateRewindPoints {
        from_index: usize,
    },
    /// Merge rewind points at indices >= `target_index` into the previous point (read-modify-write on disk, after a ConversationOnly rewind).
    /// Disk is authoritative, so a partial in-memory tracker can't truncate history.
    MergeRewindPointsFrom {
        target_index: usize,
    },
    /// Collection ID for telemetry tracing
    CollectionId(String),
    /// Monotonic telemetry turn counter and optional request_id for trace metadata/filenames.
    /// This is the "next turn" value (i.e., after increment).
    NextTraceTurn {
        next_trace_turn: u64,
        request_id: Option<String>,
    },
    WakeStart {
        start: WakeStart,
        abort: tokio_util::sync::CancellationToken,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    WakeAbort {
        prior: WakeSummaryState,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    #[cfg(test)]
    HoldForTest {
        entered: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
    Signals(SessionSignals),
    /// Persist this turn's session usage, then ack. Callers that publish turn-end
    /// (and `x.ai/session/state`) wait so `usage.json` is visible before the turn resolves.
    UsageTurn {
        turn_number: u32,
        live: crate::session::usage_file::UsageSummary,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    /// Persist announcement tracking state (MCP and skill announcement dedup).
    AnnouncementState(crate::session::announcement_state::AnnouncementState),
    GoalModeState(crate::session::goal_tracker::GoalOrchestration),
    DeleteGoalModeState {
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    WorkflowRunState(crate::session::workflow::store::WorkflowRunManifest),
    WorkflowRunStateAndAck {
        manifest: crate::session::workflow::store::WorkflowRunManifest,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    DeleteWorkflowRunState(String),
    Feedback(LocalFeedbackEntry),
    /// Persist a /btw side question entry
    Btw(BtwEntry),
    /// Persist updated HEAD commit and branch to summary.
    GitHead {
        commit: Option<String>,
        branch: Option<String>,
    },
    /// Persist a compaction checkpoint file to `compaction_checkpoints/{id}.json`.
    CompactionCheckpoint(crate::extensions::notification::CompactionCheckpointFile),
    /// Persist a compaction request and response artifact to `compaction_requests/{request_id}.json` for offline prompt iteration.
    /// The file holds the exact ConversationItem list sent to the compaction model plus the summary it returned (or the final error).
    /// It rides on the post-turn session archive to cloud storage automatically; no separate upload path is needed.
    CompactionRequest(crate::extensions::notification::CompactionRequestFile),
    /// Persist a recap request and response artifact to `recap_requests/{request_id}.json`.
    /// Same GCS ride-along as compaction requests; enables offline recap prompt / garble replay.
    RecapRequest(crate::extensions::notification::RecapRequestFile),
    /// Persist a compaction segment (`Segments` mode).
    CompactionSegment(crate::extensions::notification::CompactionSegmentFile),
    /// Generated session title from background LLM task.
    /// Routed back through the persistence channel so the storage write stays sequential with other summary.json mutations.
    GeneratedTitle(String),
    /// Early-session title refresh (turns 3 and 6): overwrite an existing auto title with one regenerated from the whole conversation.
    /// Never overwrites a manual `/rename` (enforced atomically under the summary lock).
    RegenerateTitle(String),
    /// Persist a bounded preview of the latest session recap so session listings can show it whenever available.
    /// `None` clears it (rewind removed the described turns).
    LastRecap(Option<String>),
    /// Manual `/rename` title.
    /// Rides this FIFO channel so the resulting `SetTitle` cannot race a `GeneratedTitle` `SetTitle` out-of-band.
    ManualTitleRenamed(String),
    /// `/rename --auto`: reset [`crate::session::summary::SummaryGenerator`] so the next content chunk regenerates.
    /// Storage is already cleared by the ext handler; remote stores stay untouched until the fresh auto title is adopted.
    ResetTitleToAuto,
    /// Resident share (latch replace-safety R1): forwarded to `RemoteSync::share` so the share's metadata is the
    /// live one, ordered in the sync FIFO. Replies `None` when this session has no RemoteSync (Local/ZDR).
    ShareToBackend {
        messages: Vec<crate::session::export::ExportedMessage>,
        respond_to: tokio::sync::oneshot::Sender<
            Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
        >,
    },
    /// Per-turn dashboard summary as `(text, prompt_id)`.
    /// Replaces (`Some`) or clears (`None`, on conversation rewind) the previous one in `summary.json`.
    LastTurnSummary(Option<(String, String)>),
    /// Enable remote writeback for a session created `Local` before remote settings resolved (non-blocking startup); backfills its local history.
    UpgradeToWriteback {
        auth_manager: Arc<xai_grok_login::AuthManager>,
    },
    Flush,
    /// Flush all pending writes AND fsync the session files, then signal the caller.
    /// Unlike `Flush` (fire-and-forget, page-cache only), this is a **sync barrier**.
    /// The caller's oneshot resolves only after all prior writes are on stable media.
    FlushAndAck {
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    /// The oneshot pairs this operation with its caller. Never send the
    /// destination or any memory text to the persistence actor.
    CloseMemoryExport {
        session_id: String,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    ProbeWritable {
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    /// Flush all pending writes, then copy the current session directory contents and return the in-memory snapshot to the caller.
    /// The caller can tar.gz and upload the copy to GCS, etc.
    CopyFile {
        one_shot: tokio::sync::oneshot::Sender<anyhow::Result<SessionStateCopy>>,
    },
}

#[cfg(not(test))]
pub use xai_grok_shared::session::session_dir;
#[cfg(test)]
thread_local! {
    /// Thread-scoped on purpose: a test that sets the guard redirects only the code running on its own thread (its current-thread runtime), so no other test, serial or not, can observe the override.
    static TEST_GROK_HOME_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_grok_home_override() -> Option<PathBuf> {
    let home = TEST_GROK_HOME_OVERRIDE.with(|slot| slot.borrow().clone());
    if home.is_none() {
        assert_seam_read_on_guard_thread("the grok home seam");
    }
    home
}

/// Thread name of the runtime the guarded C3 tests build (`pull_latch_helpers::guarded_current_thread_local`).
/// tokio names that runtime's blocking-pool threads with it, so a seam read from `spawn_blocking` there is an off-thread read.
#[cfg(test)]
pub(crate) const TEST_GUARDED_RUNTIME_THREAD_NAME: &str = "kpu4-guarded-rt";

/// The seams are thread-local: a read on another thread silently misses the guard and reaches the real grok home or backend.
/// Panic instead when the read comes from a thread of a guarded test's runtime. Threads of other tests carry other names, so they are unaffected.
#[cfg(test)]
pub(crate) fn assert_seam_read_on_guard_thread(seam: &str) {
    if std::thread::current().name() == Some(TEST_GUARDED_RUNTIME_THREAD_NAME) {
        panic!(
            "{seam} was read off the guard's thread (a blocking-pool thread of a guarded test runtime); resolve it on the calling thread"
        );
    }
}

/// The seams cannot follow a multi_thread runtime's workers, so refuse to arm a guard there.
#[cfg(test)]
pub(crate) fn assert_guard_runtime_is_current_thread(seam: &str) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        assert!(
            !matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ),
            "{seam} guard set on a multi_thread runtime: its worker threads would miss the thread-local override"
        );
    }
}

#[cfg(test)]
pub(crate) struct TestGrokHomeGuard {
    prev: Option<PathBuf>,
    _not_send: std::marker::PhantomData<*const ()>,
}

#[cfg(test)]
impl TestGrokHomeGuard {
    pub(crate) fn set(path: &Path) -> Self {
        assert_guard_runtime_is_current_thread("the grok home seam");
        let prev =
            TEST_GROK_HOME_OVERRIDE.with(|slot| slot.borrow_mut().replace(path.to_path_buf()));
        Self {
            prev,
            _not_send: std::marker::PhantomData,
        }
    }
}

#[cfg(test)]
impl Drop for TestGrokHomeGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_GROK_HOME_OVERRIDE.with(|slot| *slot.borrow_mut() = prev);
    }
}

#[cfg(test)]
pub(crate) fn effective_grok_home() -> PathBuf {
    match test_grok_home_override() {
        Some(home) => home,
        None => grok_home(),
    }
}

#[cfg(test)]
pub fn session_dir(info: &Info) -> PathBuf {
    match test_grok_home_override() {
        Some(home) => session_dir_in(&home, info),
        None => xai_grok_shared::session::session_dir(info),
    }
}

type RelocationResult<T> = crate::session::storage::relocation::Result<T>;
type SummaryReader = fn(&Path) -> RelocationResult<Summary>;

fn storage_view(sessions_root: &Path) -> RelocationResult<RelocationView> {
    RelocationView::load_for_sessions_root(sessions_root)
}

/// Check if a session exists locally under the given cwd.
/// A session is only "already local" if it lives under the same cwd as the current invocation.
/// A session stored under a different cwd does NOT satisfy this check; the caller must still run the remote restore into the requested cwd.
pub fn session_exists_for_cwd(session_id: &str, cwd: &str) -> bool {
    let sessions_root = crate::util::grok_home::grok_home().join("sessions-v2");
    session_exists_for_cwd_in_root(session_id, cwd, &sessions_root)
}

/// A partial import does not publish a session.
fn is_persisted_session_dir(session_path: &Path) -> bool {
    crate::session::SessionTranscriptReader::open(session_path).is_ok()
}

/// Inner implementation of `session_exists_for_cwd` with an injectable root.
/// Separated for deterministic tempdir-based tests.
fn session_exists_for_cwd_in_root(session_id: &str, cwd: &str, sessions_root: &Path) -> bool {
    if crate::session::storage::journal_v2::validate_lookup_id(session_id).is_err() {
        return false;
    }
    let encoded = crate::util::grok_home::encode_cwd_dirname(cwd);
    let session_path = sessions_root.join(&encoded).join(session_id);
    is_persisted_session_dir(&session_path)
}

/// Find the local child session id that was previously restored from `remote_session_id` in the given `cwd`.
/// When a remote session is restored, a new local child is created with `summary.parent_session_id == remote_session_id`.
/// On a second `grok -r <remote_id>` in the same cwd, this function returns the already-restored child so no duplicate restore is performed.
pub fn find_local_child_for_remote(remote_session_id: &str, cwd: &str) -> Option<String> {
    let sessions_root = crate::util::grok_home::grok_home().join("sessions-v2");
    find_local_child_for_remote_in_root(remote_session_id, cwd, &sessions_root)
}

/// Resolve a session ID to one that is available locally under `cwd`.
/// Checks in order: 1. `session_id` exists directly under `cwd`: returns it as-is.
/// A previously restored child of `session_id` exists: returns the child ID.
pub fn resolve_local_session(session_id: &str, cwd: &str) -> Option<String> {
    if session_exists_for_cwd(session_id, cwd) {
        return Some(session_id.to_string());
    }
    find_local_child_for_remote(session_id, cwd)
}

// Repo-wide session resolution (for worktree resume)

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocalSessionResolutionKind {
    ExactCwd,
    RestoredChildInExactCwd,
    SameRepoDifferentCwd,
    RestoredChildInSameRepoDifferentCwd,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolvedLocalSession {
    pub session_id: String,
    pub cwd: String,
    pub resolution_kind: LocalSessionResolutionKind,
}

/// Resolve a session across multiple candidate cwds for worktree resume.
/// The first cwd in `candidate_cwds` should be the exact current cwd so it gets priority.
/// Returns `None` when no local match exists in any candidate.
pub(crate) fn resolve_local_session_for_repo(
    session_id: &str,
    candidate_cwds: &[&str],
) -> Option<ResolvedLocalSession> {
    let sessions_root = crate::util::grok_home::grok_home().join("sessions-v2");
    resolve_local_session_for_repo_in_root(session_id, candidate_cwds, &sessions_root)
}

pub(crate) fn resolve_local_session_for_repo_in_root(
    session_id: &str,
    candidate_cwds: &[&str],
    sessions_root: &Path,
) -> Option<ResolvedLocalSession> {
    for (i, &cwd) in candidate_cwds.iter().enumerate() {
        let is_exact = i == 0;

        if session_exists_for_cwd_in_root(session_id, cwd, sessions_root) {
            return Some(ResolvedLocalSession {
                session_id: session_id.to_owned(),
                cwd: cwd.to_owned(),
                resolution_kind: if is_exact {
                    LocalSessionResolutionKind::ExactCwd
                } else {
                    LocalSessionResolutionKind::SameRepoDifferentCwd
                },
            });
        }

        if let Some(child_id) = find_local_child_for_remote_in_root(session_id, cwd, sessions_root)
        {
            return Some(ResolvedLocalSession {
                session_id: child_id,
                cwd: cwd.to_owned(),
                resolution_kind: if is_exact {
                    LocalSessionResolutionKind::RestoredChildInExactCwd
                } else {
                    LocalSessionResolutionKind::RestoredChildInSameRepoDifferentCwd
                },
            });
        }
    }
    None
}
fn find_local_child_for_remote_in_root(
    remote_session_id: &str,
    cwd: &str,
    sessions_root: &Path,
) -> Option<String> {
    let mut candidates: Vec<(String, u128, String)> = Vec::new();

    for path in storage_view(sessions_root)
        .ok()?
        .session_dirs(Some(cwd))
        .ok()?
    {
        if let Ok(view) = crate::session::SessionTranscriptReader::open(&path)
            && let Ok(partial) =
                serde_json::from_slice::<serde_json::Value>(view.bytes("summary.json")?)
            && partial.get("parent_session_id").and_then(|v| v.as_str()) == Some(remote_session_id)
            && let Some(session_id) = path.file_name().and_then(|n| n.to_str())
        {
            let updated_at = partial
                .get("updated_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // Directory mtime as a tie-breaker for equal updated_at values.
            let dir_mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .map(|t| {
                    t.duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            candidates.push((updated_at, dir_mtime, session_id.to_string()));
        }
    }

    // Sort descending by all three keys for full determinism.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
    candidates.into_iter().next().map(|(_, _, id)| id)
}

/// Searches across ALL cwd directories under `~/.grok/sessions/`.
/// Use `session_exists_for_cwd` instead when the target cwd is known to avoid false-positive matches.
/// Unlike [`resolve_local_session`] which only checks a single CWD, this scans every encoded-CWD subdirectory.
pub fn resolve_local_session_any_cwd(session_id: &str) -> Option<String> {
    resolve_local_session_any_cwd_result(session_id)
        .ok()
        .flatten()
}

/// Resolve a batch of candidate IDs against one point-in-time storage view.
/// Loading [`RelocationView`] walks the local session tree, so callers that need to classify a list must use this API rather than calling [`resolve_local_session_any_cwd`] once per entry.
pub fn resolve_local_session_ids_any_cwd<S: AsRef<str>>(
    session_ids: &[S],
) -> io::Result<std::collections::HashSet<String>> {
    resolve_local_session_ids_any_cwd_in_root(session_ids, &grok_home().join("sessions-v2"))
        .map_err(io::Error::other)
}

fn resolve_local_session_ids_any_cwd_in_root<S: AsRef<str>>(
    session_ids: &[S],
    sessions_root: &Path,
) -> RelocationResult<std::collections::HashSet<String>> {
    let view = storage_view(sessions_root)?;
    Ok(session_ids
        .iter()
        .map(AsRef::as_ref)
        .filter(|session_id| {
            view.find_persisted_session_dir(session_id)
                .is_ok_and(|path| path.is_some())
        })
        .map(str::to_owned)
        .collect())
}

pub(crate) fn resolve_local_session_any_cwd_result(session_id: &str) -> io::Result<Option<String>> {
    resolve_local_session_any_cwd_in_root(session_id, &grok_home().join("sessions-v2"))
        .map_err(io::Error::other)
}

fn resolve_local_session_any_cwd_in_root(
    session_id: &str,
    sessions_root: &Path,
) -> Result<Option<String>, crate::session::storage::relocation::RelocationError> {
    let Some(session_path) = storage_view(sessions_root)?.find_persisted_session_dir(session_id)?
    else {
        return Ok(None);
    };
    Ok(session_path
        .parent()
        .and_then(crate::util::grok_home::decode_cwd_from_dirname)
        .or_else(|| {
            read_summary_from_dir(&session_path)
                .ok()
                .map(|s| s.info.cwd.to_string())
        }))
}

/// Scan all CWD directories for a session and return its directory path.
pub fn find_session_dir_by_id(session_id: &str) -> Option<PathBuf> {
    find_any_session_dir_by_id_result(session_id).ok().flatten()
}

pub(crate) fn find_persisted_session_dir_by_id_result(
    session_id: &str,
) -> io::Result<Option<PathBuf>> {
    find_persisted_session_dir_by_id_in_root_result(session_id, &grok_home().join("sessions-v2"))
}

pub(crate) fn find_persisted_session_dir_by_id_in_root_result(
    session_id: &str,
    sessions_root: &Path,
) -> io::Result<Option<PathBuf>> {
    storage_view(sessions_root)
        .and_then(|view| view.find_persisted_session_dir(session_id))
        .map_err(io::Error::other)
}

pub(crate) fn find_any_session_dir_by_id_result(session_id: &str) -> io::Result<Option<PathBuf>> {
    storage_view(&grok_home().join("sessions-v2"))
        .and_then(|view| view.find_any_session_dir(session_id))
        .map_err(io::Error::other)
}

#[cfg(test)]
fn session_exists_in_root(session_id: &str, sessions_root: &Path) -> bool {
    find_persisted_session_dir_by_id_in_root_result(session_id, sessions_root)
        .is_ok_and(|path| path.is_some())
}

/// Whether a session dir's `summary.json` records a manual `/rename` (`false` if missing/unreadable).
/// Cheap read for paths that only need the manual flag without loading the full session.
pub(crate) fn title_is_manual_in_dir(session_dir: &Path) -> bool {
    read_summary_from_dir(session_dir)
        .ok()
        .is_some_and(|summary| summary.title_is_manual)
}

#[cfg(test)]
thread_local! {
    static FIND_SUMMARY_BY_SESSION_ID_FORBIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_find_summary_by_session_id_forbidden(forbidden: bool) {
    FIND_SUMMARY_BY_SESSION_ID_FORBIDDEN.set(forbidden);
}

#[cfg(test)]
thread_local! {
    // Per-thread so a current-thread test runtime observes only the actors it spawned.
    pub(crate) static STAMPS_SERVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FAIL_NEXT_STAMP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Find and read a session summary given only its ID (scans all CWD directories).
pub(crate) fn find_summary_by_session_id(session_id: &str) -> Option<Summary> {
    #[cfg(test)]
    assert!(
        !FIND_SUMMARY_BY_SESSION_ID_FORBIDDEN.get(),
        "sessions-index walk invoked from a forbidden path"
    );
    find_summary_by_session_id_in_root(session_id, &grok_home().join("sessions-v2"))
}

/// Inner implementation with injectable root for testing.
pub(crate) fn find_summary_by_session_id_in_root(
    session_id: &str,
    sessions_root: &Path,
) -> Option<Summary> {
    let path = storage_view(sessions_root)
        .ok()?
        .find_persisted_session_dir(session_id)
        .ok()
        .flatten()?;
    read_summary_from_dir(&path).ok()
}

fn read_summary_from_dir(session_dir: &Path) -> RelocationResult<Summary> {
    crate::session::SessionTranscriptReader::published_summary(session_dir)
        .map(|(summary, _)| summary)
        .map_err(|source| RelocationError::Io {
            operation: "read",
            path: session_dir.to_owned(),
            source,
        })
}

#[derive(Clone, Debug)]
pub struct WakeStart {
    pub prior: WakeSummaryState,
    pub attempt_id: String,
    pub next_trace_turn: u64,
    pub model_id: acp::ModelId,
    pub agent_name: Option<String>,
    pub reasoning_effort: Option<Option<ReasoningEffort>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeSummaryState {
    pub(crate) attempt_id: Option<String>,
    pub(crate) next_trace_turn: u64,
    pub(crate) current_model_id: acp::ModelId,
    pub(crate) agent_name: Option<String>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) summary_bytes: Vec<u8>,
}

pub(crate) async fn read_wake_summary_state_from_dir(
    session_dir: PathBuf,
) -> io::Result<WakeSummaryState> {
    tokio::task::spawn_blocking(move || {
        let view = crate::session::SessionTranscriptReader::open(&session_dir)?;
        let bytes = view
            .bytes("summary.json")
            .ok_or(io::ErrorKind::NotFound)?
            .to_vec();
        serde_json::from_slice::<Summary>(&bytes)
            .map(|summary| {
                let agent_name = summary.agent_name().map(String::from);
                WakeSummaryState {
                    attempt_id: summary.attempt_id,
                    next_trace_turn: summary.next_trace_turn,
                    current_model_id: summary.current_model_id,
                    agent_name,
                    reasoning_effort: summary.reasoning_effort,
                    summary_bytes: bytes,
                }
            })
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    })
    .await
    .map_err(io::Error::other)?
}

/// Dir index plus on-demand summary reads.
/// Search classifies only the FTS hits it walks.
/// Loading every `summary.json` on each query is too expensive at the ~12K-session scale already called out for recent listing.
pub(crate) struct SessionKindIndex {
    view: RelocationView,
}

impl SessionKindIndex {
    pub(crate) fn load() -> io::Result<Self> {
        Self::load_in_root(&grok_home().join("sessions-v2"))
    }

    pub(crate) fn load_in_root(sessions_root: &Path) -> io::Result<Self> {
        Ok(Self {
            view: storage_view(sessions_root).map_err(io::Error::other)?,
        })
    }

    pub(crate) fn kind(&self, session_id: &str) -> ClassifiedSessionKind {
        match self.view.find_persisted_session_dir(session_id) {
            Ok(Some(dir)) => match read_summary_from_dir(&dir) {
                Ok(summary) if summary.is_headless() => ClassifiedSessionKind::Headless,
                Ok(_) => ClassifiedSessionKind::Interactive,
                Err(_) => ClassifiedSessionKind::Unknown,
            },
            Ok(None) | Err(_) => ClassifiedSessionKind::Unknown,
        }
    }
}

/// Which local rows may satisfy a most-recent startup selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecentSessionSelection {
    Interactive,
    Any,
}

impl RecentSessionSelection {
    /// Used at startup: `Exclude` selects only interactive most-recent rows; `Include`/`Only` keep headless rows eligible (`-p` continuation).
    pub fn from_headless_policy(policy: crate::session::visibility::HeadlessPolicy) -> Self {
        match policy {
            crate::session::visibility::HeadlessPolicy::Exclude => Self::Interactive,
            crate::session::visibility::HeadlessPolicy::Only
            | crate::session::visibility::HeadlessPolicy::Include => Self::Any,
        }
    }

    pub fn admits(self, summary: &Summary) -> bool {
        match self {
            Self::Interactive => !summary.is_headless(),
            Self::Any => true,
        }
    }
}

/// The most recently updated interactive local session summary for `cwd`.
fn most_recent_local_summary_for_cwd_in_root(cwd: &str, sessions_root: &Path) -> Option<Summary> {
    most_recent_local_summary_for_cwd_in_view(
        cwd,
        &storage_view(sessions_root).ok()?,
        read_summary_from_dir,
        RecentSessionSelection::Interactive,
    )
    .ok()
    .flatten()
}

fn most_recent_local_summary_for_cwd_in_view(
    cwd: &str,
    view: &RelocationView,
    read_summary: SummaryReader,
    selection: RecentSessionSelection,
) -> RelocationResult<Option<Summary>> {
    let mut best: Option<Summary> = None;
    for session_dir in view.session_dirs(Some(cwd))? {
        let summary = match read_summary(&session_dir) {
            Ok(summary) => summary,
            Err(RelocationError::Json { .. }) => continue,
            Err(RelocationError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => return Err(error),
        };
        if summary.is_hidden() || summary.is_unused_optimistic_husk() || !selection.admits(&summary)
        {
            continue;
        }
        if best.as_ref().is_none_or(|current| {
            let time = summary.last_active_at.unwrap_or(summary.updated_at);
            let current_time = current.last_active_at.unwrap_or(current.updated_at);
            time > current_time
                || (time == current_time && summary.info.id.0.as_ref() < current.info.id.0.as_ref())
        }) {
            best = Some(summary);
        }
    }
    Ok(best)
}

/// Sync, local-only summaries for `cwd` under the caller's title-selection policy.
/// For startup paths that must resolve a resume target before the irreversible OS sandbox is applied; async callers use [`list_summaries`].
/// Listing failures propagate so pre-sandbox callers can fail closed.
pub fn local_summaries_for_cwd_sync(
    cwd: &str,
    selection: RecentSessionSelection,
) -> io::Result<Vec<Summary>> {
    local_summaries_for_cwd_sync_in_root(cwd, selection, &grok_home().join("sessions-v2"))
}

fn local_summaries_for_cwd_sync_in_root(
    cwd: &str,
    selection: RecentSessionSelection,
    sessions_root: &Path,
) -> io::Result<Vec<Summary>> {
    let view = storage_view(sessions_root).map_err(io::Error::other)?;
    let dirs = view.session_dirs(Some(cwd)).map_err(io::Error::other)?;
    Ok(dirs
        .iter()
        .filter_map(|dir| read_summary_from_dir(dir).ok())
        .filter(|summary| !summary.is_hidden() && selection.admits(summary))
        .collect())
}

/// Used at startup to restore the session's profile before the (irreversible) OS sandbox is applied.
/// `session_id`: the explicit id from `--resume <id>` / `--load <id>` / `-s <id>`.
/// Returns `None` when not resuming, the session isn't found locally, or it has no persisted profile (sessions created before this was tracked).
pub fn resumed_session_sandbox_profile(
    session_id: Option<&str>,
    cwd: Option<&str>,
) -> Option<String> {
    resumed_session_sandbox_profile_in_root(session_id, cwd, &grok_home().join("sessions-v2"))
}

/// Resolve the saved profile for the same typed most-recent view used at startup.
pub fn resolve_recent_session_sandbox_profile(
    cwd: Option<&str>,
    selection: RecentSessionSelection,
) -> Option<String> {
    most_recent_local_summary_for_cwd_in_view(
        cwd?,
        &storage_view(&grok_home().join("sessions-v2")).ok()?,
        read_summary_from_dir,
        selection,
    )
    .ok()
    .flatten()
    .and_then(|summary| summary.sandbox_profile)
}

fn resumed_session_sandbox_profile_in_root(
    session_id: Option<&str>,
    cwd: Option<&str>,
    sessions_root: &Path,
) -> Option<String> {
    if let Some(id) = session_id.filter(|s| !s.is_empty()) {
        // Direct match by id (across all cwds).
        if let Some(summary) = find_summary_by_session_id_in_root(id, sessions_root) {
            return summary.sandbox_profile;
        }
        // A remote id resumes into a local child (fresh id, `parent_session_id` set to the remote id)
        // Mirror the canonical resume path so the peek doesn't miss the restored session's saved profile
        if let Some(cwd) = cwd
            && let Some(child) = find_local_child_for_remote_in_root(id, cwd, sessions_root)
        {
            return find_summary_by_session_id_in_root(&child, sessions_root)
                .and_then(|s| s.sandbox_profile);
        }
        return None;
    }
    if let Some(cwd) = cwd {
        return most_recent_local_summary_for_cwd_in_root(cwd, sessions_root)
            .and_then(|s| s.sandbox_profile);
    }
    None
}

/// Owner-only and durable session dir for writers that bypass `init_session` (chat-kind, pre-init fork stamp).
/// A later occupied `init_session` will not re-sync the encoded-cwd direntry.
pub fn ensure_owner_only_session_dir(info: &Info) -> std::io::Result<PathBuf> {
    #[cfg(test)]
    return ensure_owner_only_session_dir_in(&effective_grok_home(), info);
    #[cfg(not(test))]
    ensure_owner_only_session_dir_in(&grok_home(), info)
}

/// Inner implementation with an injectable grok home for tests.
pub(crate) fn ensure_owner_only_session_dir_in(
    grok_home: &Path,
    info: &Info,
) -> std::io::Result<PathBuf> {
    ensure_owner_only_session_dir_in_with(
        grok_home,
        info,
        crate::session::storage::sync_dir_durable,
        crate::session::storage::sync_file_durable,
    )
}

fn ensure_owner_only_session_dir_in_with(
    grok_home: &Path,
    info: &Info,
    sync_dir: impl Fn(&Path) -> std::io::Result<()>,
    sync_file: impl Fn(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    crate::session::storage::journal_v2::validate_id(&info.id.to_string())?;
    let dir = session_dir_in(grok_home, info);
    crate::session::storage::create_dir_all_durable_with(
        &dir,
        |dir| {
            let cwd_dir = crate::util::grok_home::ensure_sessions_cwd_dir_in(grok_home, &info.cwd)?;
            crate::session::storage::sync_cwd_marker_if_present_with(&cwd_dir, &sync_file)?;
            xai_grok_config::session_io::ensure_dir(dir)
        },
        sync_dir,
    )?;
    Ok(dir)
}

/// `session_dir` with an injectable grok home (pure path computation).
fn session_dir_in(grok_home: &Path, info: &Info) -> PathBuf {
    crate::util::grok_home::sessions_cwd_dir_in(grok_home, &info.cwd).join(info.id.to_string())
}

/// Get file path for storing a large prompt.
/// Creates the prompts subdirectory if it doesn't exist.
/// Path format: `{session_dir}/prompts/prompt_{prompt_index}.txt`
pub(crate) fn get_prompt_file_path(info: &Info, prompt_index: usize) -> std::io::Result<PathBuf> {
    #[cfg(test)]
    return get_prompt_file_path_in(&effective_grok_home(), info, prompt_index);
    #[cfg(not(test))]
    get_prompt_file_path_in(&grok_home(), info, prompt_index)
}

/// Inner implementation with an injectable grok home for tests.
fn get_prompt_file_path_in(
    grok_home: &Path,
    info: &Info,
    prompt_index: usize,
) -> std::io::Result<PathBuf> {
    ensure_owner_only_session_dir_in(grok_home, info)?;
    let prompts_dir = session_dir_in(grok_home, info).join("prompts");
    xai_grok_config::session_io::ensure_dir(&prompts_dir)?;
    Ok(prompts_dir.join(format!("prompt_{prompt_index}.txt")))
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingCwdSwitchReminder {
    pub cwd_generation: u64,
    pub previous_cwd: String,
    #[serde(alias = "cwd")]
    pub destination_cwd: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_project_instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub agent_id: String,
    pub attempt_id: String,
}

pub(crate) struct ExplicitSessionIdentity {
    pub(crate) agent_id: xai_message_delivery_core::AgentId,
    pub(crate) attempt_id: xai_message_delivery_core::AttemptId,
}

pub(crate) fn next_session_identity(
    previous_agent_id: Option<&str>,
    is_fork: bool,
    entropy: (u128, u128),
) -> SessionIdentity {
    let previous_agent_id = previous_agent_id.and_then(xai_message_delivery_core::AgentId::parse);
    let action = xai_message_delivery_core::next_identity(
        previous_agent_id.as_ref(),
        is_fork,
        entropy.0,
        entropy.1,
    );
    let (agent_id, attempt_id) = match action {
        xai_message_delivery_core::IdentityAction::Start { agent, attempt }
        | xai_message_delivery_core::IdentityAction::Resume { agent, attempt }
        | xai_message_delivery_core::IdentityAction::Fork { agent, attempt } => (agent, attempt),
    };
    SessionIdentity {
        agent_id: agent_id.to_string(),
        attempt_id: attempt_id.to_string(),
    }
}

pub(crate) fn mint_loaded_session_identity(previous_agent_id: Option<&str>) -> SessionIdentity {
    mint_next_session_identity(previous_agent_id, false)
}

/// Mint a new attempt under the summary lock, keeping a parseable live agent id.
/// `fallback_agent_id` is the caller's pre-lock snapshot; the on-disk value wins when both are present.
async fn stamp_session_identity(
    storage: &JsonlStorageAdapter,
    info: &Info,
    fallback_agent_id: Option<&str>,
) -> io::Result<SessionIdentity> {
    let fallback = fallback_agent_id.map(str::to_string);
    storage
        .stamp_session_identity_if_absent(info, None, move |live| {
            mint_next_session_identity(live.or(fallback.as_deref()), false)
        })
        .await
}

pub(crate) fn mint_next_session_identity(
    previous_agent_id: Option<&str>,
    is_fork: bool,
) -> SessionIdentity {
    next_session_identity(
        previous_agent_id,
        is_fork,
        (
            uuid::Uuid::new_v4().as_u128(),
            uuid::Uuid::new_v4().as_u128(),
        ),
    )
}

/// The session's selected agent, persisted so resume doesn't re-derive it from the mutable model catalog.
#[derive(Debug, Clone)]
pub enum PersistedAgent {
    /// Rebuilt from the catalog, plugin, or on-disk source by name on restore.
    Named(String),
    /// A client-supplied definition with no other provenance to rebuild from, so its full definition is carried.
    Inline(Box<xai_grok_agent::AgentDefinition>),
}

impl PersistedAgent {
    pub(crate) fn name(&self) -> &str {
        match self {
            PersistedAgent::Named(name) => name,
            PersistedAgent::Inline(def) => &def.name,
        }
    }

    pub(crate) fn inline_definition(&self) -> Option<&xai_grok_agent::AgentDefinition> {
        match self {
            PersistedAgent::Named(_) => None,
            PersistedAgent::Inline(def) => Some(def),
        }
    }
}

impl From<&xai_grok_agent::AgentDefinition> for PersistedAgent {
    fn from(def: &xai_grok_agent::AgentDefinition) -> Self {
        if def.is_inline_profile() {
            PersistedAgent::Inline(Box::new(def.clone()))
        } else {
            PersistedAgent::Named(def.name.clone())
        }
    }
}

/// Serializes as the legacy `agent_name`/`agent_profile` summary keys; a malformed or name-mismatched profile is dropped so the pair can never load as an inconsistent selection.
#[derive(Debug, Clone, Default)]
pub(crate) struct PersistedAgentSelection {
    selected: Option<PersistedAgent>,
}

impl serde::Serialize for PersistedAgentSelection {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        match &self.selected {
            None => {}
            Some(PersistedAgent::Named(name)) => map.serialize_entry("agent_name", name)?,
            Some(PersistedAgent::Inline(def)) => {
                map.serialize_entry("agent_name", &def.name)?;
                map.serialize_entry("agent_profile", &def.to_json_value())?;
            }
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for PersistedAgentSelection {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Raw {
            #[serde(default)]
            agent_name: Option<String>,
            #[serde(default)]
            agent_profile: Option<serde_json::Value>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let selected = match raw.agent_name {
            None => None,
            Some(name) => {
                let inline = raw
                    .agent_profile
                    .and_then(|value| xai_grok_agent::AgentDefinition::from_json(&value).ok())
                    .filter(|def| def.name == name)
                    .map(|def| PersistedAgent::Inline(Box::new(def)));
                Some(inline.unwrap_or(PersistedAgent::Named(name)))
            }
        };
        Ok(PersistedAgentSelection { selected })
    }
}

/// The tool-search route a primary request was sent with (search-mode-resume,
/// harness-lead ruling 2026-12-14). Resume re-reads the mode from the catalog
/// row, so this records the mode and dialect the stored history was produced
/// under. It is nested under its own summary key next to the agent selection,
/// never flattened to the top level. Absent (an old summary) or unreadable
/// means unknown: no mode flip is detected, as before this field existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedSearchRoute {
    pub tool_search_mode: xai_grok_sampling_types::ToolSearchMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_dialect: Option<PersistedResponsesDialect>,
}

/// One check per resume: the route summary.json held when the session was
/// resumed, compared once with the first route the resumed session sends.
#[derive(Debug, Default)]
pub(crate) struct ResumedSearchRouteCheck {
    resumed: Option<PersistedSearchRoute>,
    checked: bool,
}

impl ResumedSearchRouteCheck {
    pub(crate) fn new(resumed: Option<PersistedSearchRoute>) -> Self {
        Self {
            resumed,
            checked: false,
        }
    }

    /// Logs one tracing warn when the persisted route is known and differs
    /// from the route this send carries. Returns whether it warned.
    pub(crate) fn observe(&mut self, sent: PersistedSearchRoute) -> bool {
        if std::mem::replace(&mut self.checked, true) {
            return false;
        }
        match self.resumed.take() {
            Some(persisted) if persisted != sent => {
                tracing::warn!(
                    ?persisted,
                    current = ?sent,
                    "search route changed on resume: the history was sent with another tool-search mode or dialect; replay stays raw"
                );
                true
            }
            _ => false,
        }
    }
}

/// Persisted spelling of [`xai_grok_sampling_types::ResponsesReplayDialect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersistedResponsesDialect {
    Codex,
    Xai,
    Other,
}

impl PersistedSearchRoute {
    /// The route a request carries: its `tool_search` mode and replay dialect.
    pub(crate) fn of_request(
        tool_search: xai_grok_sampling_types::ToolSearchMode,
        dialect: Option<xai_grok_sampling_types::ResponsesReplayDialect>,
    ) -> Self {
        use xai_grok_sampling_types::ResponsesReplayDialect;
        Self {
            tool_search_mode: tool_search,
            responses_dialect: dialect.map(|dialect| match dialect {
                ResponsesReplayDialect::Codex => PersistedResponsesDialect::Codex,
                ResponsesReplayDialect::Xai => PersistedResponsesDialect::Xai,
                ResponsesReplayDialect::Other => PersistedResponsesDialect::Other,
            }),
        }
    }
}

/// A route this build cannot read (a newer mode, a malformed value) is unknown,
/// never a failed summary load.
fn deserialize_search_route_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<PersistedSearchRoute>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <Option<serde_json::Value> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Summary {
    pub info: Info,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    /// Monotonic generation of the authoritative cwd in `info.cwd`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cwd_generation: u64,
    /// Cwd immediately preceding the current generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_cwd: Option<String>,
    /// Reminder staged for exactly-once append during relocation completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_cwd_switch_reminder: Option<PendingCwdSwitchReminder>,
    /// Latest switch generation reflected in `num_chat_messages` bookkeeping.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cwd_switch_bookkeeping_generation: u64,
    pub session_summary: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub num_messages: usize,
    #[serde(default)]
    pub num_chat_messages: usize,
    pub current_model_id: acp::ModelId,
    /// Parent session ID if this session was forked from another session
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_at: Option<DateTime<Utc>>,
    /// Collection ID for telemetry trace uploads (one per session)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<String>,
    /// Next telemetry trace turn id (monotonic, persisted).
    /// Used to generate unique turn ids for telemetry metadata/filenames even across rewinds.
    #[serde(default)]
    pub next_trace_turn: u64,
    /// Chat history format version:
    /// - 0 (default): Legacy ChatRequestMessage format
    /// - 1: ConversationItem format
    #[serde(default)]
    pub chat_format_version: u8,
    /// Stable display path for forked sessions.
    /// When set, the system prompt's `Workspace Path` and prompt metadata paths show this value instead of the worktree/overlay path (`info.cwd`).
    /// Persisted so the override survives session restore/reload without the caller needing to resend it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_display_cwd: Option<String>,
    /// What created this session: `"fork"`, `"subagent"`, `"subagent_fork"`, etc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
    /// How the session's initial context was bootstrapped: `"new"` or `"forked"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_context_source: Option<String>,
    /// The parent prompt/turn ID that triggered this fork.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_parent_prompt_id: Option<String>,
    /// During compaction, items below this index are preserved as-is (the "inherited prefix").
    /// Only items after this boundary are summarized.
    /// `None` means no inherited prefix (non-forked session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_prefix_len: Option<usize>,
    /// Visibility override. `None` means the default for `session_kind`, `Some` is explicit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// The original workspace directory this worktree session was spawned from.
    /// Used by clients to group worktree sessions under their source workspace regardless of the worktree's actual `cwd`.
    /// Only set when `session_kind == "worktree"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_root_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_remotes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Absolute path to the `.grok` directory, used by reconstruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_home: Option<String>,
    /// When the session last had content added (user or model messages).
    /// Only advanced locally by `append_update` / `append_chat_message`; never touched by remote registry operations or metadata-only writes.
    /// `None` for sessions created before this field was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active_at: Option<DateTime<Utc>>,
    /// LLM-generated session title persisted separately from `session_summary`.
    /// When present, this is preferred for display over `session_summary`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_title: Option<String>,
    /// True when `generated_title` was set by a manual `/rename` (vs auto LLM title).
    /// Manual titles render inline in the prompt's top border on resume.
    #[serde(default, skip_serializing_if = "is_false")]
    pub title_is_manual: bool,
    /// Human-readable label for the worktree directory (e.g. "nuke-v-tables").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_label: Option<String>,
    /// The agent active when the session was last saved, persisted so resume doesn't re-derive it from the mutable model catalog.
    #[serde(flatten)]
    pub(crate) agent: PersistedAgentSelection,
    /// See [`PersistedSearchRoute`]: the route the last primary request was sent with.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_search_route_lenient"
    )]
    pub(crate) search_route: Option<PersistedSearchRoute>,
    /// Persisted so a resumed session is restored to the same profile instead of silently falling back to the config default.
    /// A fallback would break commands that worked before (a stricter profile denies filesystem/network the session relied on).
    /// `None` for sessions created before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<std::num::NonZeroU64>,
    /// Ultra-short summary of the most recent successful turn, shown as the dashboard row's secondary line (via the roster for non-attached clients).
    /// Displayed until replaced by the next successful turn (or cleared by a conversation rewind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_summary: Option<String>,
    /// Prompt id of the turn `last_turn_summary` describes (provenance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_summary_prompt_id: Option<String>,
    /// Persisted so session listings (`/resume`, `/session-info`) can show it whenever available.
    /// Distinct from `last_turn_summary` (a summary of the final turn only).
    /// Regenerated on demand by `/recap`; this holds the last committed value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_recap: Option<String>,
}

/// `Summary::session_kind` for sessions whose cwd is inside a grok-managed worktree.
/// `source_workspace_dir` is only ever set alongside this kind.
pub(crate) const WORKTREE_SESSION_KIND: &str = "worktree";

/// Current `grok_home` as a UTF-8 string, or `None` if the path isn't valid UTF-8.
pub(crate) fn grok_home_string() -> Option<String> {
    crate::util::grok_home::grok_home()
        .to_str()
        .map(String::from)
}

pub fn default_model_id() -> acp::ModelId {
    acp::ModelId::new(crate::models::default_model())
}

impl Summary {
    /// Re-asserting the current agent's name is a no-op: a model or reasoning-effort switch carries only
    /// the (built) name, and persisting that built definition would double-expand an inline agent on
    /// reload, so a same-name update must preserve the existing selection. Any other selection replaces it.
    pub(crate) fn set_agent(&mut self, agent: PersistedAgent) {
        let reasserts_current = matches!(&agent, PersistedAgent::Named(name)
            if self.agent_name() == Some(name.as_str()));
        if !reasserts_current {
            self.agent.selected = Some(agent);
        }
    }

    pub(crate) fn agent_name(&self) -> Option<&str> {
        self.agent.selected.as_ref().map(PersistedAgent::name)
    }

    pub(crate) fn agent_profile(&self) -> Option<&xai_grok_agent::AgentDefinition> {
        self.agent
            .selected
            .as_ref()
            .and_then(PersistedAgent::inline_definition)
    }

    pub(crate) fn persisted_agent(&self) -> Option<&PersistedAgent> {
        self.agent.selected.as_ref()
    }

    pub(crate) fn new(info: &Info, model_id: acp::ModelId) -> std::io::Result<Self> {
        let git_metadata =
            xai_grok_workspace::session::git::resolve_persisted_session_git_metadata_sync(
                std::path::Path::new(&info.cwd),
            );
        let mut summary = Self {
            info: info.clone(),
            agent_id: None,
            attempt_id: None,
            cwd_generation: 0,
            previous_cwd: None,
            pending_cwd_switch_reminder: None,
            cwd_switch_bookkeeping_generation: 0,
            session_summary: String::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            num_messages: 0,
            num_chat_messages: 0,
            current_model_id: model_id,
            parent_session_id: None,
            forked_at: None,
            collection_id: None,
            next_trace_turn: 0,
            chat_format_version: CHAT_FORMAT_VERSION,
            prompt_display_cwd: None,
            session_kind: None,
            fork_context_source: None,
            fork_parent_prompt_id: None,
            inherited_prefix_len: None,
            hidden: None,
            source_workspace_dir: None,
            git_root_dir: git_metadata.git_root_dir,
            git_remotes: git_metadata.git_remotes,
            head_commit: git_metadata.head_commit,
            head_branch: git_metadata.head_branch,
            request_id: None,
            grok_home: grok_home_string(),
            last_active_at: None,
            generated_title: None,
            title_is_manual: false,
            worktree_label: None,
            agent: PersistedAgentSelection::default(),
            search_route: None,
            sandbox_profile: None,
            reasoning_effort: None,
            context_window: None,
            last_turn_summary: None,
            last_turn_summary_prompt_id: None,
            last_recap: None,
        };
        if let Some(identity) = crate::session::worktree::worktree_identity_for_cwd(&info.cwd) {
            summary.stamp_worktree_identity(&identity);
        }
        Ok(summary)
    }

    /// Mark this summary as a worktree session: kind, label, and source workspace all come from the path-derived `identity`.
    pub(crate) fn stamp_worktree_identity(
        &mut self,
        identity: &crate::session::worktree::WorktreeIdentity,
    ) {
        self.session_kind = Some(WORKTREE_SESSION_KIND.to_string());
        self.worktree_label = Some(identity.label.clone());
        self.source_workspace_dir = identity.source_workspace_dir.clone();
    }

    /// Whether this session should be excluded from history listings.
    pub fn is_hidden(&self) -> bool {
        self.hidden.unwrap_or(
            self.session_kind
                .as_deref()
                .is_some_and(|k| k.starts_with("subagent")),
        )
    }

    /// Unused TUI-open husk: untitled, 0 messages, and no fork provenance.
    /// Worktree stamps do not exempt. `session_kind == "fork"` or
    /// `parent_session_id` / `forked_at` do (worktree forks keep kind `worktree`).
    pub fn is_unused_optimistic_husk(&self) -> bool {
        if matches!(self.session_kind.as_deref(), Some("fork"))
            || self
                .parent_session_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
            || self.forked_at.is_some()
        {
            return false;
        }
        self.num_messages == 0 && self.display_title().trim().is_empty()
    }

    /// Whether this is a one-shot `grok -p` session.
    /// Deliberately not part of [`Self::is_hidden`]: headless sessions stay listable (the picker's Headless page, the search index).
    /// Unstamped summaries (`session_kind` absent) are interactive, including pre-stamp one-shots and remote twins the registry has not classified.
    pub fn is_headless(&self) -> bool {
        self.session_kind.as_deref() == Some(crate::session::visibility::SESSION_KIND_HEADLESS)
    }

    /// Preferred display title: `generated_title` if non-empty, else `session_summary`.
    pub fn display_title(&self) -> &str {
        self.generated_title
            .as_deref()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .unwrap_or(&self.session_summary)
    }

    /// [`Self::display_title`] as an `Option`, `None` when blank.
    pub fn display_title_opt(&self) -> Option<String> {
        let title = self.display_title().trim();
        (!title.is_empty()).then(|| title.to_string())
    }

    /// The manually-`/rename`d title (trimmed), `None` for auto-generated or blank titles.
    /// Binds to `generated_title` (the field `title_is_manual` describes), never the `session_summary` display fallback.
    /// A stale flag over a blank manual title therefore can't relabel an auto summary as manual.
    pub fn manual_title_opt(&self) -> Option<String> {
        self.title_is_manual
            .then_some(self.generated_title.as_deref())
            .flatten()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    }

    /// Last-change time (unix millis): `last_active_at`, else `updated_at`.
    pub fn last_change_unix_ms(&self) -> i64 {
        self.last_active_at
            .unwrap_or(self.updated_at)
            .timestamp_millis()
    }
}

#[cfg(test)]
#[path = "persistence_is_hidden_tests.rs"]
mod is_hidden_tests;

#[cfg(test)]
#[path = "persistence_head_fields_tests.rs"]
mod head_fields_tests;

#[cfg(test)]
#[path = "persistence_search_mode_tests.rs"]
mod persistence_search_mode_tests;

#[cfg(test)]
#[path = "persistence_generated_title_tests.rs"]
mod generated_title_tests;

#[derive(Clone)]
pub struct PersistenceHandle {
    pub tx: mpsc::UnboundedSender<PersistenceMsg>,
    noop: bool,
    disk_full_rx: watch::Receiver<bool>,
}

fn actor_channel() -> (
    PersistenceHandle,
    mpsc::UnboundedReceiver<PersistenceMsg>,
    mpsc::WeakUnboundedSender<PersistenceMsg>,
    watch::Sender<bool>,
) {
    let (tx, rx) = mpsc::unbounded_channel::<PersistenceMsg>();
    let (disk_full_tx, disk_full_rx) = watch::channel(false);
    let weak = tx.downgrade();
    let handle = PersistenceHandle {
        tx,
        noop: false,
        disk_full_rx,
    };
    (handle, rx, weak, disk_full_tx)
}

#[derive(Debug)]
pub(crate) enum DurableAppendError {
    NotCommitted(io::Error),
    Committed(io::Error),
    AcknowledgementLost(io::Error),
}

impl std::fmt::Display for DurableAppendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCommitted(error)
            | Self::Committed(error)
            | Self::AcknowledgementLost(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for DurableAppendError {}

impl From<crate::session::storage::AppendUpdateError> for DurableAppendError {
    fn from(error: crate::session::storage::AppendUpdateError) -> Self {
        use crate::session::storage::AppendUpdateError;
        match error {
            AppendUpdateError::NotCommitted(error) => Self::NotCommitted(error),
            AppendUpdateError::Committed(error) => Self::Committed(error),
        }
    }
}

impl PersistenceHandle {
    #[cfg(test)]
    pub(crate) fn from_sender_for_test(tx: mpsc::UnboundedSender<PersistenceMsg>) -> Self {
        Self::from_parts_for_test(tx, watch::channel(false).1)
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(
        tx: mpsc::UnboundedSender<PersistenceMsg>,
        disk_full_rx: watch::Receiver<bool>,
    ) -> Self {
        Self {
            tx,
            noop: false,
            disk_full_rx,
        }
    }

    pub fn noop() -> Self {
        let (tx, _rx) = mpsc::unbounded_channel();
        Self {
            tx,
            noop: true,
            disk_full_rx: watch::channel(false).1,
        }
    }

    pub fn is_noop(&self) -> bool {
        self.noop
    }

    #[cfg(test)]
    pub(crate) fn is_disk_full(&self) -> bool {
        *self.disk_full_rx.borrow()
    }

    pub(crate) fn subscribe_disk_full(&self) -> watch::Receiver<bool> {
        self.disk_full_rx.clone()
    }

    /// [`DurableAppendError::NotCommitted`] is safe to retry; [`DurableAppendError::Committed`] means the replay line landed.
    /// [`DurableAppendError::AcknowledgementLost`] has unknown status.
    /// No-op handles return `Unsupported`.
    pub(crate) async fn append_update_durably(
        &self,
        update: SessionUpdate,
    ) -> Result<(), DurableAppendError> {
        if self.noop {
            return Err(DurableAppendError::NotCommitted(io::Error::new(
                io::ErrorKind::Unsupported,
                "durable session update append is unsupported by a no-op persistence handle",
            )));
        }
        let (respond_to, response) = tokio::sync::oneshot::channel();
        self.tx
            .send(PersistenceMsg::AppendUpdateDurablyAndAck { update, respond_to })
            .map_err(|_| {
                DurableAppendError::NotCommitted(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "session persistence actor stopped before durable append dispatch",
                ))
            })?;
        response
            .await
            .map_err(|_| {
                DurableAppendError::AcknowledgementLost(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "session persistence actor stopped before durable append acknowledgement",
                ))
            })?
            .map_err(DurableAppendError::from)
    }
}

enum PendingAppendOutcome {
    CommittedOk(acp::SessionNotification),
    CommittedErr(acp::SessionNotification, io::Error),
    NotCommittedErr(acp::SessionNotification, io::Error),
}

const CLOSED_MEMORY_EXPORT: &str = "memory-export-closed";

fn memory_export_closed(dir: &Path) -> bool {
    !matches!(dir.join(CLOSED_MEMORY_EXPORT).symlink_metadata(),
        Err(error) if error.kind() == io::ErrorKind::NotFound)
}

fn persist_memory_export_closure(dir: &Path) -> io::Result<()> {
    let path = dir.join(CLOSED_MEMORY_EXPORT);
    #[cfg(not(windows))]
    {
        xai_grok_config::session_io::open_append(&path)?.sync_all()?;
        xai_grok_config::session_io::sync_dir(dir)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        // Windows needs a writable handle for FlushFileBuffers. Request
        // write-through for creation metadata as directory fsync is unavailable.
        let marker = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH)
            .open(path)?;
        let metadata = marker.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("invalid memory export marker"));
        }
        marker.sync_all()
    }
}

pub(crate) async fn close_memory_export(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    session_id: &str,
) -> io::Result<()> {
    let (respond_to, ack) = tokio::sync::oneshot::channel();
    tx.send(PersistenceMsg::CloseMemoryExport {
        session_id: session_id.to_owned(),
        respond_to,
    })
    .map_err(|_| io::Error::other("session persistence unavailable"))?;
    tokio::time::timeout(std::time::Duration::from_secs(30), ack)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "memory export closure timed out"))?
        .map_err(|_| io::Error::other("memory export acknowledgement lost"))?
}

#[cfg(test)]
mod memory_export_tests {
    use super::*;

    #[test]
    fn memory_export_closure_survives_reopen_and_rejects_non_file_markers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!memory_export_closed(root));
        persist_memory_export_closure(root).unwrap();
        assert!(memory_export_closed(root));
        std::fs::write(root.join(CLOSED_MEMORY_EXPORT), b"closed").unwrap();
        persist_memory_export_closure(root).unwrap();
        let reopened = root.canonicalize().unwrap();
        assert!(memory_export_closed(&reopened));
        persist_memory_export_closure(&reopened).unwrap();
        assert_eq!(
            std::fs::read(reopened.join(CLOSED_MEMORY_EXPORT)).unwrap(),
            b"closed"
        );
        std::fs::remove_file(root.join(CLOSED_MEMORY_EXPORT)).unwrap();
        std::fs::create_dir(root.join(CLOSED_MEMORY_EXPORT)).unwrap();
        assert!(memory_export_closed(root));
        assert!(persist_memory_export_closure(root).is_err());
    }

    #[tokio::test]
    async fn memory_export_requires_an_ack_for_this_specific_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let close = close_memory_export(&tx, "fixture");
        tokio::pin!(close);
        let first = tokio::select! {
            _ = &mut close => panic!("queued operation did not wait for persistence"),
            Some(request) = rx.recv() => request,
        };
        let PersistenceMsg::CloseMemoryExport {
            session_id,
            respond_to,
        } = first
        else {
            panic!()
        };
        assert_eq!(session_id, "fixture");
        drop(respond_to);
        assert!(close.await.is_err());
        drop(rx);
        assert!(close_memory_export(&tx, "fixture").await.is_err());
    }
}

struct SessionPersistence {
    info: Info,
    storage: Arc<dyn StorageAdapter>,
    /// Pending ACP notification for merging consecutive text chunks
    pending_notification: Option<acp::SessionNotification>,
    rx: mpsc::UnboundedReceiver<PersistenceMsg>,
    remote_sync: Option<RemoteSync>,
    /// Generation this actor registered under (`register_legacy_sync`); `RemoteSync` compares it with the
    /// session's newest registered generation to detect that a reattach superseded this actor (M1).
    legacy_sync_generation: Option<u64>,
    /// The search route this actor last wrote to the summary; a repeat send is not rewritten.
    persisted_search_route: Option<PersistedSearchRoute>,
    /// The route summary.json held at resume, checked once against the first send.
    resumed_search_route_check: ResumedSearchRouteCheck,
    /// True only for sessions created this run (not resumed); gates the writeback backfill so a resumed, already-synced session isn't re-sent.
    created_fresh: bool,
    /// WebSocket-based relay sync for real-time session sharing.
    /// This streams updates to the relay backend in addition to local persistence.
    relay_sync: Option<crate::relay::RelaySync>,
    /// Session title generation lifecycle.
    summary: crate::session::summary::SummaryGenerator,
    registry_title_sync: Option<RegistryGeneratedTitleSync>,
    /// Client gateway for `SessionSummaryGenerated` notifications.
    /// Used to announce an auto-generated title only once it has actually been adopted.
    /// A title rejected for racing a manual `/rename` thus never reaches the client.
    gateway: Option<GatewaySender>,
    /// Read every turn, not at construction, so a session opened before the decision landed still indexes.
    search_index: crate::session::storage::search::SharedSearchIndex,
    disk_full_tx: watch::Sender<bool>,
    disk_full_notified: bool,
    /// Files that took buffered writes since the last successful sync barrier.
    /// Atomic-rename writes are durable at write time and never enter the set.
    dirty_files: crate::session::storage::SessionFileSet,
    /// First buffered-write failure since the last barrier.
    /// `FlushAndAck` must not return `Ok` after a chat/update append that never reached disk.
    /// Fsyncing the previous bytes is not durability for that write.
    pending_write_error: Option<io::Error>,
    last_usage_live: Option<crate::session::usage_file::UsageSummary>,
    last_usage_turn: Option<u32>,
    last_incoming_turn: Option<u32>,
}

impl SessionPersistence {
    fn local(
        info: Info,
        storage: Arc<dyn StorageAdapter>,
        rx: mpsc::UnboundedReceiver<PersistenceMsg>,
        disk_full_tx: watch::Sender<bool>,
        summary: crate::session::summary::SummaryGenerator,
    ) -> Self {
        Self {
            info,
            storage,
            rx,
            summary,
            disk_full_tx,
            pending_notification: None,
            remote_sync: None,
            legacy_sync_generation: None,
            persisted_search_route: None,
            resumed_search_route_check: ResumedSearchRouteCheck::default(),
            created_fresh: false,
            relay_sync: None,
            registry_title_sync: None,
            gateway: None,
            search_index: crate::session::storage::search::SharedSearchIndex::never_indexed(),
            disk_full_notified: false,
            dirty_files: Default::default(),
            pending_write_error: None,
            last_usage_live: None,
            last_usage_turn: None,
            last_incoming_turn: None,
        }
    }

    fn spawn(mut self, registration: LegacySyncRegistration, lease: store_actor::WriterLease) {
        self.legacy_sync_generation = Some(registration.generation());
        tokio::spawn(async move {
            let _registration = registration;
            store_actor::SessionStoreActor::run(self, Some(lease)).await;
        });
    }

    #[cfg(test)]
    async fn run(self) {
        store_actor::SessionStoreActor::run(self, None).await;
    }

    fn finish_pending_append(
        notification: acp::SessionNotification,
        result: Result<(), crate::session::storage::AppendUpdateError>,
    ) -> PendingAppendOutcome {
        match result {
            Ok(()) => PendingAppendOutcome::CommittedOk(notification),
            Err(crate::session::storage::AppendUpdateError::NotCommitted(error)) => {
                PendingAppendOutcome::NotCommittedErr(notification, error)
            }
            Err(crate::session::storage::AppendUpdateError::Committed(error)) => {
                PendingAppendOutcome::CommittedErr(notification, error)
            }
        }
    }
}

#[path = "persistence_archive_logs.rs"]
mod archive_logs;

/// Collect MCP server stderr logs from `~/.grok/logs/mcp/` for inclusion in the session archive.
fn collect_session_files(
    dir: &Path,
    view: &crate::session::SessionTranscriptReader,
) -> Vec<CopiedSessionFile> {
    let mut files: Vec<_> = view
        .trace_files()
        .map(|(name, data)| CopiedSessionFile {
            name: name.to_owned(),
            data: data.to_vec(),
        })
        .collect();
    let artifacts = xai_grok_feedback::FeedbackDraftArtifactSet::for_session(dir);
    archive_logs::collect_terminal_logs(dir, &mut files, &artifacts);
    files
}

fn collect_mcp_stderr_logs(files: &mut Vec<CopiedSessionFile>) {
    let mcp_log_dir = xai_grok_config::grok_home().join("logs").join("mcp");
    let Ok(entries) = std::fs::read_dir(&mcp_log_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path.extension().is_some_and(|ext| ext == "log")
            && let Ok(data) = xai_grok_config::session_io::open(&path)
                .and_then(archive_logs::read_log_for_archive)
            && !data.is_empty()
        {
            let name = format!(
                "mcp_stderr/{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            files.push(CopiedSessionFile { name, data });
        }
    }
}

/// Queue a fresh session's local-only ACP history to `remote_sync` (xAI updates are never synced), returning the count.
/// Resumed sessions are forward-only.
/// Their prior history may already be on the backend (which appends by content, no per-message id), so re-sending would duplicate.
fn backfill_updates_to_sync(
    created_fresh: bool,
    updates: Vec<SessionUpdate>,
    remote_sync: &RemoteSync,
) -> usize {
    if !created_fresh {
        return 0;
    }
    let mut backfilled = 0usize;
    for update in updates {
        if let SessionUpdate::Acp(notification) = update {
            remote_sync.queue(*notification);
            backfilled += 1;
        }
    }
    remote_sync.flush();
    backfilled
}

fn init_remote_sync(
    summary: &Summary,
    storage_mode: StorageMode,
    auth_manager: Option<Arc<xai_grok_login::AuthManager>>,
    legacy_sync_generation: Option<u64>,
) -> io::Result<Option<RemoteSync>> {
    if memory_export_closed(&session_dir(&summary.info)) {
        return Ok(None);
    }
    if crate::session::tombstone::is_deleted(summary.info.id.0.as_ref()) {
        tracing::warn!(session_id = %summary.info.id, "not starting writeback for a deleted session (R-pr80-fence)");
        return Ok(None);
    }
    match storage_mode {
        StorageMode::Local => Ok(None),
        StorageMode::Writeback => {
            let auth_manager = auth_manager.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Writeback storage mode requires authentication. Run 'grok login' first.",
                )
            })?;
            if let Some(auth) = auth_manager.current_or_expired() {
                if auth.is_zdr_team() {
                    tracing::debug!("ZDR team: skipping remote sync");
                    return Ok(None);
                }
            } else {
                tracing::warn!(
                    "writeback: no auth loaded yet, ZDR check skipped (backend enforces server-side)"
                );
            }
            tracing::info!("Writeback mode enabled, syncing to backend");
            #[cfg(test)]
            let client = match crate::remote::client::test_backend_base_url_override() {
                Some(url) => crate::remote::BackendClient::with_base_url(url),
                None => crate::remote::BackendClient::new(),
            }
            .with_auth_manager(auth_manager.clone());
            #[cfg(not(test))]
            let client =
                crate::remote::BackendClient::new().with_auth_manager(auth_manager.clone());
            let metadata = ExportedMetadata::from_summary(summary);
            Ok(Some(RemoteSync::new_fenced(
                summary.info.id.to_string(),
                metadata,
                client,
                legacy_sync_generation,
            )))
        }
    }
}

/// Pull a session from the backend if not found locally.
/// Returns the pulled session's [`Info`] (cwd may differ from caller's on different machines), or `None` if not found or on error.
#[cfg(test)]
async fn try_pull_from_remote(info: &Info, client: &crate::remote::BackendClient) -> Option<Info> {
    // BackendClient resolves auth internally via its auth_manager.
    client.auth_manager.as_ref()?;
    if crate::session::tombstone::is_deleted(info.id.0.as_ref()) {
        return None;
    }

    tracing::info!(session_id = %info.id, "Session not found locally, trying backend");

    match crate::remote::pull_session_to_local(&info.id.0, client).await {
        Ok(crate::remote::PullResult::Hydrated(pulled_info)) => {
            tracing::info!(
                session_id = %info.id,
                pulled_cwd = %pulled_info.cwd,
                "Pulled session from backend"
            );
            Some(pulled_info)
        }
        Ok(crate::remote::PullResult::NotFound) => {
            tracing::debug!(session_id = %info.id, "Session not found on backend either");
            None
        }
        Err(e) => {
            tracing::warn!(session_id = %info.id, error = %e, "Backend pull failed");
            None
        }
    }
}

pub(crate) fn is_disk_full_io_error(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(
            e.raw_os_error(),
            Some(raw) if raw == libc::ENOSPC || raw == libc::EDQUOT
        )
    }
    #[cfg(windows)]
    {
        const ERROR_DISK_FULL: i32 = 112;
        const ERROR_HANDLE_DISK_FULL: i32 = 39;
        matches!(
            e.raw_os_error(),
            Some(ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL)
        )
    }
    #[cfg(not(any(unix, windows)))]
    false
}

/// Map a persistence `io::Error` into an `acp::Error` with a human-friendly `message` and a stable `data.code` for log aggregation.
pub(crate) fn io_error_to_acp(e: &io::Error) -> acp::Error {
    let (message, code) = if is_disk_full_io_error(e) {
        ("No space left on device", "FS_DISK_QUOTA_EXCEEDED")
    } else {
        match e.kind() {
            io::ErrorKind::NotFound => ("Path not found.", "FS_NOT_FOUND"),
            io::ErrorKind::PermissionDenied => ("Permission denied.", "FS_PERMISSION_DENIED"),
            _ => {
                tracing::warn!(error = %e, kind = ?e.kind(), raw_os = ?e.raw_os_error(), "unclassified persistence I/O error");
                ("An unexpected I/O error occurred.", "FS_OTHER")
            }
        }
    };
    let mut data = serde_json::json!({ "detail": e.to_string() });
    if let Some(obj) = data.as_object_mut() {
        obj.insert(
            crate::sampling::error::ERROR_CODE_DATA_KEY.to_string(),
            serde_json::json!(code),
        );
    }
    acp::Error::new(acp::ErrorCode::InternalError.into(), message.to_string()).data(Some(data))
}

#[cfg(test)]
#[path = "persistence_io_error_to_acp_tests.rs"]
mod io_error_to_acp_tests;

/// Best-effort worktree liveness touch: stamp `last_accessed_at` on the worktree containing this session's cwd.
/// `grok worktree gc` then expires by last use, not creation time.
/// Lives here (not in a `StorageAdapter`) so every session create/load path shares it regardless of backend.
fn spawn_worktree_touch(info: &Info) -> tokio::task::JoinHandle<()> {
    let cwd = info.cwd.clone();
    tokio::task::spawn_blocking(move || {
        crate::session::worktree::touch_worktree_for_cwd(&cwd);
    })
}

/// Bound on how long session open waits for the liveness touch to commit.
/// Generous vs the DB's 5s busy_timeout without letting a pathologically locked worktrees.db stall init.
const WORKTREE_TOUCH_INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Touch the worktree and wait (bounded) for the write to commit before the session open completes.
/// A detached touch can land after gc's pre-removal re-check reads the row, letting gc delete a worktree that is actively being opened or resumed.
/// Awaiting a blocking-pool task does not block the runtime.
async fn touch_worktree_for_session(info: &Info) {
    if tokio::time::timeout(WORKTREE_TOUCH_INIT_TIMEOUT, spawn_worktree_touch(info))
        .await
        .is_err()
    {
        tracing::debug!(
            cwd = %info.cwd,
            "worktree liveness touch still pending at session open"
        );
    }
}

/// Floor between activity-driven worktree touches from the persistence actor.
const WORKTREE_TOUCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// What the actor is handed once and holds for the life of the session.
pub(crate) struct SessionDeps {
    pub(crate) sampling_client: OaiCompatClient,
    pub(crate) storage_mode: StorageMode,
    pub(crate) auth_manager: Option<Arc<xai_grok_login::AuthManager>>,
    pub(crate) relay_sync: Option<crate::relay::RelaySync>,
    pub(crate) gateway: Option<GatewaySender>,
    pub(crate) session_summary_model: String,
    pub(crate) registry_title_sync: Option<RegistryGeneratedTitleSync>,
    pub(crate) search_index: crate::session::storage::search::SharedSearchIndex,
    /// Client-claimed kind for a fresh session (allowlisted at `session/new`; currently only `"headless"`).
    /// Ignored by the load paths, which never restamp a persisted kind.
    pub(crate) session_kind: Option<String>,
}

pub(crate) async fn new(
    info: &Info,
    model_id: acp::ModelId,
    deps: SessionDeps,
) -> io::Result<(PersistenceHandle, SessionIdentity)> {
    let SessionDeps {
        sampling_client,
        storage_mode,
        auth_manager,
        relay_sync,
        gateway,
        session_summary_model,
        registry_title_sync,
        search_index,
        session_kind,
    } = deps;
    #[cfg(test)]
    let root_dir = effective_grok_home();
    #[cfg(not(test))]
    let root_dir = grok_home();
    let mut opening = store_actor::Opening::reserve(&session_dir(info)).await?;
    // A2: Duplicate session/new must not retire or destroy an already-active owner.
    if opening.live().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("session '{}' is already active", info.id.0),
        ));
    }
    opening.retire().await;
    let storage = JsonlStorageAdapter::with_root(root_dir);

    let mut summary = storage.init_session(info, model_id.clone()).await?;
    touch_worktree_for_session(info).await;
    // Mint under the summary lock against the live on-disk id, not the pre-lock snapshot:
    // a concurrent cold-spawn stamp that already persisted a parseable agent must survive
    let identity = stamp_session_identity(&storage, info, summary.agent_id.as_deref()).await?;
    summary.agent_id = Some(identity.agent_id.clone());
    summary.attempt_id = Some(identity.attempt_id.clone());

    // Stamp the claimed kind only on a summary that has none yet: a dir left by a crash keeps its persisted kind (init_session already loaded it)
    // Goes through the locked atomic summary writer so it cannot clobber a concurrent writer's fields or leave a torn summary.json
    if summary.session_kind.is_none()
        && let Some(kind) = session_kind
    {
        storage
            .set_session_kind_if_absent(info, kind.clone())
            .await?;
        summary.session_kind = Some(kind);
    }

    if summary.current_model_id != model_id {
        storage.update_current_model(info, &model_id).await?;
        summary.current_model_id = model_id;
    }

    let (handle, rx, summary_tx, disk_full_tx) = actor_channel();
    let legacy_sync_registration = register_legacy_sync(info, &handle.tx);
    let legacy_sync_generation = legacy_sync_registration.generation();

    let remote_sync = init_remote_sync(
        &summary,
        storage_mode,
        auth_manager,
        Some(legacy_sync_generation),
    )?;
    let mut input = SessionPersistence::local(
        info.clone(),
        Arc::new(storage),
        rx,
        disk_full_tx,
        crate::session::summary::SummaryGenerator::new(crate::session::summary::SummaryConfig {
            sampling_client,
            model: session_summary_model,
            persistence_tx: summary_tx,
        }),
    );
    input.created_fresh = true;
    input.remote_sync = remote_sync;
    input.relay_sync = relay_sync;
    input.registry_title_sync = registry_title_sync;
    input.gateway = gateway;
    input.search_index = search_index;
    input.spawn(legacy_sync_registration, opening.publish(&handle));

    Ok((handle, identity))
}

pub(crate) enum ExplicitSessionOpen {
    New {
        identity: Option<ExplicitSessionIdentity>,
        next_trace_turn: Option<u64>,
    },
    Wake,
}

/// Used for subagent child sessions (top-level `sessions-v2/<cwd>/<id>` dirs; only their metadata nests under the parent's session dir).
/// Skips remote and relay sync; lifecycle notifications are handled by the coordinator.
pub(crate) async fn new_with_explicit_dir(
    info: &Info,
    target_dir: PathBuf,
    model_id: acp::ModelId,
    sampling_client: OaiCompatClient,
    session_summary_model: String,
    open: ExplicitSessionOpen,
) -> io::Result<PersistenceHandle> {
    let mut opening = store_actor::Opening::reserve(&target_dir).await?;
    opening.retire().await;
    let storage = JsonlStorageAdapter::with_explicit_session_dir(target_dir);
    if matches!(open, ExplicitSessionOpen::Wake) {
        storage.open_writer(info).await?;
    }

    let is_wake = matches!(open, ExplicitSessionOpen::Wake);
    let (identity, next_trace_turn) = match open {
        ExplicitSessionOpen::New {
            identity,
            next_trace_turn,
        } => (identity, next_trace_turn),
        ExplicitSessionOpen::Wake => (None, None),
    };
    let mut summary = if is_wake {
        storage.load_summary(info).await?
    } else {
        storage.init_session(info, model_id.clone()).await?
    };
    touch_worktree_for_session(info).await;
    if !is_wake {
        if summary
            .session_kind
            .as_deref()
            .is_none_or(|kind| kind == WORKTREE_SESSION_KIND)
        {
            summary.session_kind = Some("subagent".to_string());
            summary.source_workspace_dir = None;
        }
        storage.write_summary_sync(info, &summary)?;
    }

    if let Some(identity) = identity {
        let required_agent_id = identity.agent_id.to_string();
        let identity = SessionIdentity {
            agent_id: required_agent_id.clone(),
            attempt_id: identity.attempt_id.to_string(),
        };
        let identity = storage
            .stamp_session_identity_if_absent(info, Some(required_agent_id), move |_| identity)
            .await?;
        summary.agent_id = Some(identity.agent_id);
        summary.attempt_id = Some(identity.attempt_id);
    }

    if !is_wake && summary.current_model_id != model_id {
        storage.update_current_model(info, &model_id).await?;
        summary.current_model_id = model_id;
    }
    if let Some(next_trace_turn) = next_trace_turn
        && next_trace_turn > summary.next_trace_turn
    {
        storage
            .update_next_trace_turn(info, next_trace_turn, None)
            .await?;
        summary.next_trace_turn = next_trace_turn;
    }

    let (handle, rx, summary_tx, disk_full_tx) = actor_channel();
    let legacy_sync_registration = register_legacy_sync_without_remote(info, &handle.tx);
    let input = SessionPersistence::local(
        info.clone(),
        Arc::new(storage),
        rx,
        disk_full_tx,
        crate::session::summary::SummaryGenerator::new_disabled(
            crate::session::summary::SummaryConfig {
                sampling_client,
                model: session_summary_model,
                persistence_tx: summary_tx,
            },
        ),
    );
    input.spawn(
        legacy_sync_registration,
        opening.publish_with_owner(&handle, store_actor::WriterOwner::Child),
    );

    Ok(handle)
}

/// Restore payload without updates in memory, for streaming replay.
pub struct PersistedInfo {
    pub summary: Summary,
    pub chat_history: Vec<ConversationItem>,
    pub plan_state: Option<TodoState>,
    pub plan_mode_state: Option<crate::session::plan_mode::PlanModeSnapshot>,
    /// Path to updates file for streaming reads
    pub updates_file_path: Option<std::path::PathBuf>,
    /// Adapter-owned path to `rewind_points.jsonl` for the session's `FileStateTracker` to load lazily.
    /// `None` if the backend doesn't persist rewind points to a streamable file.
    pub rewind_points_file_path: Option<std::path::PathBuf>,
    /// Persisted session signals (None for old sessions without signals file)
    pub signals: Option<SessionSignals>,
    /// Persisted announcement tracking state (None for sessions before this feature)
    pub announcement_state: Option<crate::session::announcement_state::AnnouncementState>,
    /// Persisted goal mode orchestration state (None for sessions without goal mode)
    pub goal_mode_state: Option<crate::session::goal_tracker::GoalOrchestration>,
    pub workflow_runs: Vec<crate::session::workflow::store::RestoredWorkflowRun>,
}

impl PersistedInfo {
    fn loaded(
        persisted: crate::session::storage::PersistedDataLight,
        storage: &dyn StorageAdapter,
        info: &Info,
    ) -> Self {
        Self {
            summary: persisted.summary,
            chat_history: persisted.chat_history,
            plan_state: persisted.plan_state,
            plan_mode_state: persisted.plan_mode_state,
            updates_file_path: storage.updates_file_path(info),
            rewind_points_file_path: storage.rewind_points_file_path(info),
            signals: persisted.signals,
            announcement_state: persisted.announcement_state,
            goal_mode_state: persisted.goal_mode_state,
            workflow_runs: persisted.workflow_runs,
        }
    }
}

/// Load a session without reading updates into memory.
/// Instead, provides the path to the updates file for streaming reads.
/// `starts_attempt` is false unless the caller already won cold actor creation.
/// R-pr80-fence D3: the user-facing error for resuming or loading a tombstoned id.
fn deleted_session_error(session_id: &str) -> io::Error {
    io::Error::other(format!(
        "session id {session_id} was deleted and cannot be resumed"
    ))
}

pub(crate) fn retire_writer(tx: &mpsc::UnboundedSender<PersistenceMsg>) {
    store_actor::retire_writer(tx);
}

pub(crate) async fn defer_retire_until(
    info: &Info,
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    done_rx: tokio::sync::watch::Receiver<()>,
) {
    store_actor::defer_retire_until(&session_dir(info), tx, done_rx).await;
}

#[cfg(test)]
pub(crate) async fn load_light(
    info: &Info,
    backend: Option<&crate::remote::BackendClient>,
    starts_attempt: bool,
    deps: SessionDeps,
) -> io::Result<(PersistedInfo, PersistenceHandle)> {
    let (persisted, handle, _) = load_session_owner(
        info,
        backend,
        starts_attempt,
        || Ok(None),
        !starts_attempt,
        deps,
    )
    .await?;
    Ok((persisted, handle))
}

pub(crate) async fn load_for_attach(
    info: &Info,
    backend: Option<&crate::remote::BackendClient>,
    resident: impl Fn() -> io::Result<Option<mpsc::UnboundedSender<PersistenceMsg>>>,
    deps: SessionDeps,
) -> io::Result<(PersistedInfo, PersistenceHandle)> {
    let (persisted, handle, _) =
        load_session_owner(info, backend, false, resident, false, deps).await?;
    Ok((persisted, handle))
}

/// Like [`load_for_attach`], additionally returning `true` when the returned
/// [`PersistenceHandle`] was joined warm from an already-running writer (F6).
pub(crate) async fn load_for_attach_detailed(
    info: &Info,
    backend: Option<&crate::remote::BackendClient>,
    resident: impl Fn() -> io::Result<Option<mpsc::UnboundedSender<PersistenceMsg>>>,
    deps: SessionDeps,
) -> io::Result<(PersistedInfo, PersistenceHandle, bool)> {
    load_session_owner(info, backend, false, resident, false, deps).await
}

async fn load_session_owner(
    info: &Info,
    backend: Option<&crate::remote::BackendClient>,
    starts_attempt: bool,
    resident: impl Fn() -> io::Result<Option<mpsc::UnboundedSender<PersistenceMsg>>>,
    join_open: bool,
    deps: SessionDeps,
) -> io::Result<(PersistedInfo, PersistenceHandle, bool)> {
    if crate::session::tombstone::is_deleted(info.id.0.as_ref()) {
        return Err(deleted_session_error(info.id.0.as_ref()));
    }
    let SessionDeps {
        sampling_client,
        storage_mode,
        auth_manager,
        relay_sync,
        gateway,
        session_summary_model,
        registry_title_sync,
        search_index,
        session_kind: _,
    } = deps;
    #[cfg(test)]
    let root_dir = effective_grok_home();
    #[cfg(not(test))]
    let root_dir = grok_home();
    let storage = JsonlStorageAdapter::with_root(root_dir.clone());

    let mut loaded_info = info.clone();
    let mut opening = store_actor::Opening::reserve(&session_dir(info)).await?;
    let mut source = backend;
    let mut persisted = loop {
        // Check the winning attach under the physical-directory reservation.
        // A sender kept by background work does not imply a resident chat.
        let warm = resident()?;
        if let Some(handle) = opening.live()
            && (join_open || warm.is_some_and(|tx| tx.same_channel(&handle.tx)))
        {
            let (respond_to, response) = tokio::sync::oneshot::channel();
            if handle
                .tx
                .send(PersistenceMsg::Resume { respond_to })
                .is_ok()
                && let Ok(result) = response.await
            {
                match result {
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
                    result => {
                        let data = result?;
                        drop(opening);
                        touch_worktree_for_session(&loaded_info).await;
                        return Ok((
                            PersistedInfo::loaded(data, &storage, &loaded_info),
                            handle,
                            true,
                        ));
                    }
                }
            }
        }
        // A1: Never retire a directory actively owned by a live child worker on a cold root attach.
        if opening.is_child_owned() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "session '{}' is currently owned by an active child worker",
                    loaded_info.id.0
                ),
            ));
        }
        opening.retire().await;
        match storage.load_summary(&loaded_info).await {
            Ok(_) => {
                storage.open_writer(&loaded_info).await?;
                break storage.load_session_without_updates(&loaded_info).await?;
            }
            Err(error) => {
                let Some(client) = source.take() else {
                    return Err(error);
                };
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
                if client.auth_manager.is_none()
                    || crate::session::tombstone::is_deleted(info.id.0.as_ref())
                {
                    return Err(error);
                }
                // F5: Fetch remote metadata first without writing to disk, then acquire
                // `Opening` for `fetched.info`'s directory before checking local presence or hydrating.
                let fetched = match crate::remote::pull::fetch_remote_session(
                    &info.id.0, client,
                )
                .await
                {
                    Ok(Some(fetched)) => fetched,
                    Ok(None) => return Err(error),
                    Err(e) => {
                        tracing::warn!(session_id = %info.id, error = %e, "Backend pull fetch failed");
                        return Err(error);
                    }
                };
                let target_dir = session_dir(&fetched.info);
                if target_dir != session_dir(&loaded_info) {
                    drop(opening);
                    loaded_info = fetched.info.clone();
                    opening = store_actor::Opening::reserve(&target_dir).await?;
                    let warm = resident()?;
                    if let Some(handle) = opening.live()
                        && (join_open || warm.is_some_and(|tx| tx.same_channel(&handle.tx)))
                    {
                        let (respond_to, response) = tokio::sync::oneshot::channel();
                        if handle
                            .tx
                            .send(PersistenceMsg::Resume { respond_to })
                            .is_ok()
                            && let Ok(result) = response.await
                        {
                            match result {
                                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                                result => {
                                    let data = result?;
                                    drop(opening);
                                    touch_worktree_for_session(&loaded_info).await;
                                    return Ok((
                                        PersistedInfo::loaded(data, &storage, &loaded_info),
                                        handle,
                                        true,
                                    ));
                                }
                            }
                        }
                    }
                    if opening.is_child_owned() {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!(
                                "session '{}' is currently owned by an active child worker",
                                loaded_info.id.0
                            ),
                        ));
                    }
                    opening.retire().await;
                    if storage.load_summary(&loaded_info).await.is_ok() {
                        storage.open_writer(&loaded_info).await?;
                        break storage.load_session_without_updates(&loaded_info).await?;
                    }
                }
                if crate::session::tombstone::is_deleted(info.id.0.as_ref()) {
                    return Err(deleted_session_error(info.id.0.as_ref()));
                }
                match crate::remote::pull::hydrate_fetched_session(fetched).await {
                    Ok(pulled_info) => {
                        loaded_info = pulled_info;
                    }
                    Err(e) => {
                        tracing::warn!(session_id = %info.id, error = %e, "Backend pull hydration failed");
                        return Err(error);
                    }
                }
            }
        }
    };
    // Touch on load too: resuming must reset the worktree's gc expiry clock.
    touch_worktree_for_session(&loaded_info).await;
    if starts_attempt {
        let identity = stamp_session_identity(
            &storage,
            &loaded_info,
            persisted.summary.agent_id.as_deref(),
        )
        .await?;
        persisted.summary.agent_id = Some(identity.agent_id);
        persisted.summary.attempt_id = Some(identity.attempt_id);
    }

    let persisted_info = PersistedInfo::loaded(persisted, &storage, &loaded_info);

    let (handle, rx, summary_tx, disk_full_tx) = actor_channel();
    let legacy_sync_registration = register_legacy_sync(&loaded_info, &handle.tx);
    let legacy_sync_generation = legacy_sync_registration.generation();

    let storage: Arc<dyn StorageAdapter> = Arc::new(storage);
    let remote_sync = init_remote_sync(
        &persisted_info.summary,
        storage_mode,
        auth_manager,
        Some(legacy_sync_generation),
    )?;

    let mut summary =
        crate::session::summary::SummaryGenerator::new(crate::session::summary::SummaryConfig {
            sampling_client,
            model: session_summary_model,
            persistence_tx: summary_tx,
        });
    if !persisted_info.summary.display_title().is_empty() {
        summary.mark_done();
    }
    let mut input = SessionPersistence::local(loaded_info, storage, rx, disk_full_tx, summary);
    input.resumed_search_route_check =
        ResumedSearchRouteCheck::new(persisted_info.summary.search_route);
    input.remote_sync = remote_sync;
    input.relay_sync = relay_sync;
    input.registry_title_sync = registry_title_sync;
    input.gateway = gateway;
    input.search_index = search_index;
    input.spawn(legacy_sync_registration, opening.publish(&handle));

    Ok((persisted_info, handle, false))
}

/// List session summaries, optionally filtered by cwd (absolute path string).
/// Returns summaries sorted by `last_active_at` (else `updated_at`) descending.
pub async fn list_summaries(cwd: Option<&str>) -> io::Result<Vec<Summary>> {
    let root_dir = crate::util::grok_home::grok_home();
    let storage: Box<dyn StorageAdapter> = Box::new(JsonlStorageAdapter::with_root(root_dir));
    storage.list_sessions(cwd).await
}

/// Failure modes of [`delete_session_history`].
/// Kept distinct so callers can report a precise message.
/// A remote failure is reported separately from a local-disk failure: the remote delete runs first and aborts the whole operation.
#[derive(Debug, thiserror::Error)]
pub enum DeleteSessionError {
    /// Listing local summaries (to resolve the on-disk session dir) failed.
    #[error("failed to list sessions: {0}")]
    List(#[source] io::Error),
    /// The remote (writeback) copy could not be deleted (its data or its row); local bits were left untouched so the operation can be retried.
    #[error("failed to delete remote session data: {0}")]
    Remote(#[source] crate::remote::client::BackendError),
    /// The local on-disk session directory could not be removed.
    #[error("failed to delete session: {0}")]
    Local(#[source] io::Error),
    /// The deletion tombstone could not be written, so nothing was deleted (R-pr80-fence fail-closed).
    #[error("failed to record the session deletion: {0}")]
    Tombstone(#[source] io::Error),
    /// R-pr80-fence D1: the tombstone is written, so the id is fenced, but a later step failed and the delete is incomplete.
    #[error(
        "session is marked deleted but the delete is incomplete ({0}); retry the delete to finish it"
    )]
    Incomplete(#[source] Box<DeleteSessionError>),
}

impl DeleteSessionError {
    fn incomplete(self) -> Self {
        Self::Incomplete(Box::new(self))
    }
}

/// Where a session copy was actually removed by [`delete_session_history`].
/// Both fields are `false` when nothing existed to delete (still a success).
/// Callers use [`Self::any_removed`] to decide between a "deleted" and a "not found" message without conflating a remote-only delete with a no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionDeletion {
    /// A local on-disk session directory was found and removed.
    pub local_removed: bool,
    /// A remote (writeback) copy was found and removed.
    /// `false` when `needs_remote` was not set, or the remote copy was already absent (the backend returned `404`).
    pub remote_removed: bool,
}

impl SessionDeletion {
    pub fn any_removed(self) -> bool {
        self.local_removed || self.remote_removed
    }
}

/// Idempotent: a session that is missing locally still succeeds.
/// A remote `404` (copy already gone) on either remote call, the data or the row, is treated as success rather than an error.
/// When `needs_remote` is set the remote delete runs *first* and is authoritative: only on its success (or a `404`) are the local bits removed.
pub async fn delete_session_history(
    session_id: &str,
    cwd: Option<&str>,
    needs_remote: bool,
    auth_manager: Arc<xai_grok_login::AuthManager>,
    search_index: Option<&xai_grok_session_search::SearchIndexManager>,
) -> Result<SessionDeletion, DeleteSessionError> {
    let sid = acp::SessionId::new(Arc::from(session_id));

    // R-pr80-fence: the tombstone is written before anything is deleted; if it cannot be written, nothing is deleted
    crate::session::tombstone::mark_deleted(session_id).map_err(DeleteSessionError::Tombstone)?;

    // Resolve the local session info, scoping to cwd if provided
    // A remote-only session won't be found here; that's fine, the remote delete (if applicable) still runs
    #[cfg(test)]
    let root = effective_grok_home();
    #[cfg(not(test))]
    let root = grok_home();
    let local_info = RelocationView::find_for_delete(&root, session_id)
        .map_err(|e| DeleteSessionError::List(io::Error::other(e)).incomplete())?
        .map(|dir| {
            crate::session::SessionTranscriptReader::open_for_delete(&dir)
                .and_then(|view| view.summary())
        })
        .transpose()
        .map_err(|e| DeleteSessionError::List(e).incomplete())?
        .filter(|s| s.info.id == sid && cwd.is_none_or(|cwd| s.info.cwd == cwd))
        .map(|s| s.info);

    // Remote delete first (authoritative for cloud history)
    // A genuine failure aborts before any local mutation so the row does not reappear
    // A `404` means the copy is already gone, so deletion stays idempotent and falls through to local cleanup
    let remote_removed = if needs_remote {
        #[cfg(test)]
        let client = match crate::remote::client::test_backend_base_url_override() {
            Some(url) => crate::remote::client::BackendClient::with_base_url(url),
            None => crate::remote::client::BackendClient::new(),
        }
        .with_auth_manager(auth_manager);
        #[cfg(not(test))]
        let client = crate::remote::client::BackendClient::new().with_auth_manager(auth_manager);
        delete_remote_session(&client, session_id)
            .await
            .map_err(DeleteSessionError::incomplete)?
    } else {
        false
    };

    let removed = match local_info {
        Some(info) => {
            // F7: Reserve the session directory and retire any live SessionStoreActor
            // before removing files on disk so background I/O cannot race remove_dir_all.
            let mut opening = store_actor::Opening::reserve(&session_dir(&info))
                .await
                .map_err(DeleteSessionError::Local)
                .map_err(DeleteSessionError::incomplete)?;
            opening.retire().await;
            let delete_res = JsonlStorageAdapter::with_root(root)
                .delete_session(&info)
                .await
                .map_err(DeleteSessionError::Local)
                .map_err(DeleteSessionError::incomplete);
            drop(opening);
            delete_res?;
            Some(info)
        }
        None => None,
    };
    let local_removed = removed.is_some();

    // Also evict when no workspace was named: that row outlives the directory and nothing else prunes it
    if local_removed || cwd.is_none() {
        crate::session::storage::search::evict_session(
            &crate::util::grok_home::grok_home(),
            session_id,
        )
        .await;
    }
    // The eviction above is a point in time
    // Queue the indexer too so an upsert already under way, which would otherwise write the row back, is followed by a re-read that finds nothing
    if let Some(info) = removed {
        crate::session::storage::search::notify_session_updated(
            search_index,
            &info.id.to_string(),
            &info.cwd,
        );
    }

    Ok(SessionDeletion {
        local_removed,
        remote_removed,
    })
}

/// Delete the remote copy of a session, reporting whether a remote copy was actually removed.
/// The backend keeps the session row readable after `DELETE /sessions/{id}/data`, so a full delete clears the data first and then removes the row.
/// Data first: if the row went first and the data call then failed, the data would be left with no row to find it by or retry from.
/// Each call is classified on its own: a `404` on either means that part is already gone and the next step still runs (a data `404` must not skip the row, which is the orphan to remove).
/// Any other error aborts at once, so a failure on the data call leaves the row alone and a retry redoes both calls.
async fn delete_remote_session(
    client: &crate::remote::client::BackendClient,
    session_id: &str,
) -> Result<bool, DeleteSessionError> {
    let data_removed = classify_remote_delete(client.delete_session_data(session_id).await)?;
    let row_removed = classify_remote_delete(client.delete_session_row(session_id).await)?;
    Ok(data_removed || row_removed)
}

/// Classify the result of one remote delete call (`delete_session_data` or `delete_session_row`), reporting whether a remote copy was actually removed.
/// A `2xx` means a copy was deleted (`Ok(true)`); a `404` means it was already gone so deletion stays idempotent (`Ok(false)`).
/// Any other backend error aborts the delete (`Err`) so local bits are left untouched and it can be retried.
fn classify_remote_delete(
    result: Result<(), crate::remote::client::BackendError>,
) -> Result<bool, DeleteSessionError> {
    use crate::remote::client::BackendError;
    match result {
        Ok(()) => Ok(true),
        Err(BackendError::RequestFailed { status: 404, .. }) => Ok(false),
        Err(e) => Err(DeleteSessionError::Remote(e)),
    }
}

#[cfg(test)]
#[path = "persistence_actor_pause.rs"]
pub(crate) mod actor_pause;

#[cfg(test)]
#[path = "persistence_tests.rs"]
mod durable_update_tests;

#[cfg(test)]
#[path = "persistence_delete_session_history_tests.rs"]
mod delete_session_history_tests;

#[cfg(test)]
#[path = "persistence_worktree_stamp_tests.rs"]
mod worktree_stamp_tests;

/// List the `limit` most recently modified session summaries across all workspaces.
/// Uses stat-based mtime sorting to avoid reading every summary file on disk; final order uses `last_active_at` else `updated_at`.
pub async fn list_recent_summaries(limit: usize) -> io::Result<Vec<Summary>> {
    let root_dir = crate::util::grok_home::grok_home();
    let storage = JsonlStorageAdapter::with_root(root_dir);
    storage.list_sessions_recent(limit).await
}

// Session folder TTL cleanup

static CLEANUP_SESSIONS_ONCE: std::sync::Once = std::sync::Once::new();

/// The only files swept inside a live session: everything else there is a write-once artifact
/// `updates.jsonl` still references, so its own age says nothing about whether it is needed.
const SWEPT_BLOB_DIRS: [&str; 4] = ["images", "videos", "downloads", archive_logs::TERMINAL_DIR];

/// Mid-attach `live_session_dir` is never deleted whole; callers `mark_session_live` first so
/// other processes do not treat it as idle.
#[tracing::instrument(skip_all)]
pub(crate) fn cleanup_stale_sessions(live_session_dir: &Path) {
    CLEANUP_SESSIONS_ONCE.call_once(|| {
        let Some(ttl_days) = resolve_cleanup_ttl_days() else {
            return;
        };
        let sessions_root = grok_home().join("sessions-v2");

        tracing::info!(
            target: "xai_grok_shell::session::persistence",
            sessions_root = %sessions_root.display(),
            ttl_days,
            live = %live_session_dir.display(),
            "SESSION_CLEANUP_START: scanning for stale sessions"
        );

        let stats = cleanup_stale_sessions_inner(
            &sessions_root,
            ttl_days,
            live_session_dir,
            CleanupLevel::SessionsRoot,
        );

        tracing::info!(
            target: "xai_grok_shell::session::persistence",
            sessions_root = %sessions_root.display(),
            files_deleted = stats.files_deleted,
            dirs_removed = stats.dirs_removed,
            sessions_removed = stats.sessions_removed,
            errors = stats.errors,
            "SESSION_CLEANUP_DONE"
        );
    });
}

pub(crate) fn session_sweep_done() -> bool {
    CLEANUP_SESSIONS_ONCE.is_completed()
}

/// Bumps `summary.json`'s mtime so `session_last_activity` sees the attach that is about to
/// read this dir. Must run synchronously before the sweep is spawned: the sweep's live-dir
/// exclusion only covers one dir in one process, and neither `load_light` nor `init_session`
/// rewrites the summary. A dir without a summary (fresh `session/new`, stub) has nothing to bump.
pub(crate) fn mark_session_live(session_dir: &Path) {
    let summary = session_dir.join("summary.json");
    if session_dir
        .parent()
        .and_then(Path::parent)
        .is_some_and(|root| root.ends_with("sessions"))
    {
        return;
    }
    let Ok(file) = xai_grok_config::session_io::open(&summary) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !file.metadata().is_ok_and(|metadata| metadata.nlink() == 1) {
            return;
        }
    }
    let touched = file.set_modified(std::time::SystemTime::now());
    if let Err(error) = touched {
        tracing::debug!(
            target: "xai_grok_shell::session::persistence",
            file = %summary.display(),
            %error,
            "SESSION_MARK_LIVE_ERROR"
        );
    }
}

/// Config load failure is `None` (no sweep), not a fallback TTL.
fn resolve_cleanup_ttl_days() -> Option<u32> {
    match crate::config::ConfigLayers::load() {
        Ok(layers) => {
            let ttl = cleanup_ttl_days_from_effective(&layers.effective_config_disk_only());
            if ttl.is_none() {
                tracing::info!(
                    target: "xai_grok_shell::session::persistence",
                    "SESSION_CLEANUP_SKIPPED: no positive [storage] cleanup_ttl_days"
                );
            }
            ttl
        }
        Err(error) => {
            tracing::info!(
                target: "xai_grok_shell::session::persistence",
                %error,
                "SESSION_CLEANUP_SKIPPED: config load failed"
            );
            None
        }
    }
}

fn cleanup_ttl_days_from_effective(effective: &toml::Value) -> Option<u32> {
    effective
        .get("storage")
        .and_then(|storage| storage.get("cleanup_ttl_days"))
        .and_then(toml::Value::as_integer)
        .and_then(|days| u32::try_from(days).ok())
        .filter(|&days| days > 0)
}

#[derive(Debug, Default, PartialEq)]
struct CleanupStats {
    files_deleted: u32,
    dirs_removed: u32,
    sessions_removed: u32,
    errors: u32,
}

impl CleanupStats {
    fn absorb(&mut self, other: CleanupStats) {
        self.files_deleted += other.files_deleted;
        self.dirs_removed += other.dirs_removed;
        self.sessions_removed += other.sessions_removed;
        self.errors += other.errors;
    }
}

/// `sessions/` holds one dir per encoded cwd, each holding session dirs.
#[derive(Clone, Copy)]
enum CleanupLevel {
    SessionsRoot,
    Cwd,
}

/// Stray files at these two levels (`session_search.sqlite`, `prompt_history.jsonl`) keep the
/// per-file mtime rule; dot entries are the `.cwd` markers.
fn cleanup_stale_sessions_inner(
    root: &Path,
    ttl_days: u32,
    live_session_dir: &Path,
    level: CleanupLevel,
) -> CleanupStats {
    let mut stats = CleanupStats::default();

    let Ok(entries) = std::fs::read_dir(root) else {
        return stats;
    };

    for entry_result in entries {
        let entry = match entry_result {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(
                    target: "xai_grok_shell::session::persistence",
                    error = %e,
                    "SESSION_CLEANUP_READ_ERROR"
                );
                stats.errors += 1;
                continue;
            }
        };
        let entry_name = entry.file_name();
        let entry_name_str = entry_name.to_string_lossy();
        if entry_name_str.starts_with('.') && !entry_name_str.starts_with(".expiring-") {
            continue;
        }
        let path = entry.path();

        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            match level {
                CleanupLevel::SessionsRoot => {
                    let child = cleanup_stale_sessions_inner(
                        &path,
                        ttl_days,
                        live_session_dir,
                        CleanupLevel::Cwd,
                    );
                    let removed_session = child.sessions_removed > 0;
                    stats.absorb(child);
                    // A cwd dir we did not empty may belong to a session being created right now
                    if removed_session && std::fs::remove_dir(&path).is_ok() {
                        stats.dirs_removed += 1;
                        tracing::debug!(
                            target: "xai_grok_shell::session::persistence",
                            dir = %path.display(),
                            "SESSION_CLEANUP_RMDIR"
                        );
                    }
                }
                CleanupLevel::Cwd => {
                    if path == live_session_dir {
                        // Interactive grok usually has one session and it is this one, so
                        // skipping the prune here would mean its media never ages out
                        prune_blob_dirs(&path, ttl_days, &mut stats);
                    } else {
                        stats.absorb(cleanup_session_dir(&path, ttl_days));
                    }
                }
            }
        } else if let Ok(mtime) = metadata.modified()
            && is_stale(mtime, ttl_days)
            && !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(".lock-"))
        {
            remove_stale_file(&path, &mut stats);
        }
    }

    stats
}

fn cleanup_session_dir(session_dir: &Path, ttl_days: u32) -> CleanupStats {
    let mut stats = CleanupStats::default();
    if session_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with(".expiring-"))
    {
        if std::fs::remove_dir_all(session_dir).is_ok() {
            stats.sessions_removed += 1;
        }
        return stats;
    }
    let last_activity = match session_last_activity(session_dir) {
        Ok(t) => t,
        Err(error) => {
            stats.errors += 1;
            tracing::debug!(
                target: "xai_grok_shell::session::persistence",
                dir = %session_dir.display(),
                %error,
                "SESSION_CLEANUP_METADATA_ERROR"
            );
            return stats;
        }
    };
    if is_stale(last_activity, ttl_days) {
        // B1: Serialize expiration with writer acquisition using a stable lock outside
        // `session_dir`, recheck activity and lease eligibility under the lock, then
        // atomically move the expired directory aside before recursive removal.
        let dir_lock =
            match crate::session::storage::journal_v2::try_lock_session_dir_for_expiration(
                session_dir,
            ) {
                Ok(Some(lock)) => lock,
                Ok(None) => return stats,
                Err(error) => {
                    stats.errors += 1;
                    tracing::debug!(
                        target: "xai_grok_shell::session::persistence",
                        dir = %session_dir.display(),
                        %error,
                        "SESSION_CLEANUP_LOCK_ERROR"
                    );
                    return stats;
                }
            };
        let rechecked = match session_last_activity(session_dir) {
            Ok(t) => t,
            Err(_) => return stats,
        };
        if !is_stale(rechecked, ttl_days) {
            return stats;
        }
        if !crate::session::storage::journal_v2::eligible_for_expiration(session_dir)
            .unwrap_or(false)
        {
            return stats;
        }
        let staged = session_dir.parent().and_then(|parent| {
            let name = session_dir.file_name()?.to_str()?;
            Some(parent.join(format!(".expiring-{name}-{}", uuid::Uuid::now_v7())))
        });
        let remove_target = if let Some(staged_dir) = staged {
            match std::fs::rename(session_dir, &staged_dir) {
                Ok(()) => staged_dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return stats,
                Err(error) => {
                    stats.errors += 1;
                    tracing::warn!(
                        target: "xai_grok_shell::session::persistence",
                        dir = %session_dir.display(),
                        %error,
                        "SESSION_CLEANUP_RM_SESSION_ERROR"
                    );
                    return stats;
                }
            }
        } else {
            session_dir.to_path_buf()
        };
        crate::session::storage::journal_v2::cleanup_external_lock(session_dir);
        drop(dir_lock);
        match std::fs::remove_dir_all(&remove_target) {
            Ok(()) => {
                stats.sessions_removed += 1;
                tracing::info!(
                    target: "xai_grok_shell::session::persistence",
                    dir = %session_dir.display(),
                    "SESSION_CLEANUP_RM_SESSION"
                );
            }
            Err(error) => {
                stats.errors += 1;
                tracing::warn!(
                    target: "xai_grok_shell::session::persistence",
                    dir = %remove_target.display(),
                    %error,
                    "SESSION_CLEANUP_RM_SESSION_ERROR"
                );
            }
        }
        return stats;
    }

    prune_blob_dirs(session_dir, ttl_days, &mut stats);
    stats
}

/// Deletes regular files older than `ttl_days` from the session's `SWEPT_BLOB_DIRS`.
/// Never rmdir: `SessionFileWriter::save` may sit between its `create_dir_all` and `persist`.
fn prune_blob_dirs(session_dir: &Path, ttl_days: u32, stats: &mut CleanupStats) {
    for dir_name in SWEPT_BLOB_DIRS {
        let Ok(entries) = std::fs::read_dir(session_dir.join(dir_name)) else {
            continue;
        };
        for entry_result in entries {
            let Ok(entry) = entry_result else {
                stats.errors += 1;
                continue;
            };
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                stats.errors += 1;
                continue;
            };
            if metadata.file_type().is_file()
                && let Ok(mtime) = metadata.modified()
                && is_stale(mtime, ttl_days)
            {
                remove_stale_file(&path, stats);
            }
        }
    }
}

/// Newest mtime among the session dir's own regular files and `journal/` segments
/// (the dir's own mtime if it has none). Including `journal/` ensures sessions whose
/// best-effort top-level `summary.json` is stale or absent are never expired early (B1/F18).
fn session_last_activity(session_dir: &Path) -> io::Result<std::time::SystemTime> {
    let mut newest: Option<std::time::SystemTime> = None;
    for entry in std::fs::read_dir(session_dir)? {
        let path = entry?.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_file()
            && let Ok(mtime) = metadata.modified()
        {
            newest = Some(newest.map_or(mtime, |n| n.max(mtime)));
        }
    }
    let journal_dir = session_dir.join("journal");
    if let Ok(journal_meta) = std::fs::symlink_metadata(&journal_dir)
        && journal_meta.file_type().is_dir()
    {
        if let Ok(mtime) = journal_meta.modified() {
            newest = Some(newest.map_or(mtime, |n| n.max(mtime)));
        }
        if let Ok(entries) = std::fs::read_dir(&journal_dir) {
            for entry in entries.flatten() {
                if let Ok(metadata) = std::fs::symlink_metadata(entry.path())
                    && metadata.file_type().is_file()
                    && let Ok(mtime) = metadata.modified()
                {
                    newest = Some(newest.map_or(mtime, |n| n.max(mtime)));
                }
            }
        }
    }
    match newest {
        Some(mtime) => Ok(mtime),
        None => std::fs::symlink_metadata(session_dir)?.modified(),
    }
}

fn remove_stale_file(path: &Path, stats: &mut CleanupStats) {
    match std::fs::remove_file(path) {
        Ok(()) => {
            stats.files_deleted += 1;
            tracing::debug!(
                target: "xai_grok_shell::session::persistence",
                file = %path.display(),
                "SESSION_CLEANUP_DELETE"
            );
        }
        Err(error) => {
            stats.errors += 1;
            tracing::debug!(
                target: "xai_grok_shell::session::persistence",
                file = %path.display(),
                %error,
                "SESSION_CLEANUP_DELETE_ERROR"
            );
        }
    }
}

fn is_stale(mtime: std::time::SystemTime, ttl_days: u32) -> bool {
    let ttl = std::time::Duration::from_secs(u64::from(ttl_days) * 86400);
    mtime.elapsed().is_ok_and(|age| age > ttl)
}

#[cfg(test)]
#[path = "persistence_cleanup_stale_sessions_tests.rs"]
mod cleanup_stale_sessions_tests;

#[cfg(test)]
#[path = "persistence_agent_name_persistence_tests.rs"]
mod agent_name_persistence_tests;

#[cfg(test)]
#[path = "persistence_collect_session_files_tests.rs"]
mod collect_session_files_tests;

#[cfg(test)]
#[path = "persistence_session_exists_tests.rs"]
mod session_exists_tests;

#[cfg(test)]
#[path = "persistence_find_summary_by_session_id_tests.rs"]
mod find_summary_by_session_id_tests;

#[cfg(test)]
#[path = "persistence_resumed_sandbox_profile_tests.rs"]
mod resumed_sandbox_profile_tests;

#[cfg(test)]
#[path = "persistence_session_exists_for_cwd_tests.rs"]
mod session_exists_for_cwd_tests;

#[cfg(test)]
#[path = "persistence_find_local_child_tests.rs"]
mod find_local_child_tests;

#[cfg(test)]
#[path = "persistence_resolve_local_session_tests.rs"]
mod resolve_local_session_tests;

#[cfg(test)]
#[path = "persistence_repo_wide_resolution_tests.rs"]
mod repo_wide_resolution_tests;

#[cfg(test)]
#[path = "persistence_actor_lifetime_tests.rs"]
mod actor_lifetime_tests;

type LegacySyncChannels =
    std::collections::HashMap<String, (u64, mpsc::WeakUnboundedSender<PersistenceMsg>)>;
static LEGACY_SYNC_CHANNELS: std::sync::OnceLock<std::sync::Mutex<LegacySyncChannels>> =
    std::sync::OnceLock::new();
static LEGACY_SYNC_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// Highest generation ever registered per session. Never removed, so a superseded actor stays superseded after the
/// newer actor exits (S-m1-2). Guarded by the `LEGACY_SYNC_CHANNELS` lock.
static LEGACY_SYNC_HIGH_WATER: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, u64>>,
> = std::sync::OnceLock::new();

struct LegacySyncRegistration {
    session: String,
    generation: u64,
}
impl Drop for LegacySyncRegistration {
    fn drop(&mut self) {
        if let Some(channels) = LEGACY_SYNC_CHANNELS.get() {
            let mut channels = channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if channels
                .get(&self.session)
                .is_some_and(|(generation, _)| *generation == self.generation)
            {
                channels.remove(&self.session);
            }
        }
    }
}
impl LegacySyncRegistration {
    fn generation(&self) -> u64 {
        self.generation
    }
}

/// True once a newer actor than the one registered under `generation` has registered for `session` (a reattach
/// displaced it): `generation` is below the highest generation ever registered for the session. The high-water mark
/// is never removed, so the answer never flips back when the newer actor exits.
pub(crate) fn legacy_sync_superseded(session: &str, generation: u64) -> bool {
    let _channels = LEGACY_SYNC_CHANNELS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    LEGACY_SYNC_HIGH_WATER
        .get()
        .and_then(|high| {
            high.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(session)
                .map(|highest| generation < *highest)
        })
        .unwrap_or(false)
}

/// Registration for an actor that owns a `RemoteSync` (`new`, `load_light`): it raises the session's high-water
/// generation, so every older actor's sync task is fenced.
fn register_legacy_sync(
    info: &Info,
    sender: &mpsc::UnboundedSender<PersistenceMsg>,
) -> LegacySyncRegistration {
    register_legacy_sync_inner(info, sender, true)
}

/// Registration for an actor with no `RemoteSync` (`new_with_explicit_dir`): it takes the channel slot but does not
/// raise the high-water generation, so a resident `RemoteSync` actor stays live (R-m1-n4b).
fn register_legacy_sync_without_remote(
    info: &Info,
    sender: &mpsc::UnboundedSender<PersistenceMsg>,
) -> LegacySyncRegistration {
    register_legacy_sync_inner(info, sender, false)
}

fn register_legacy_sync_inner(
    info: &Info,
    sender: &mpsc::UnboundedSender<PersistenceMsg>,
    fences_older: bool,
) -> LegacySyncRegistration {
    let session = info.id.to_string();
    // The generation is taken under the lock, so registrations insert in generation order (N-m1-1).
    let mut channels = LEGACY_SYNC_CHANNELS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let generation = LEGACY_SYNC_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if fences_older {
        let mut high = LEGACY_SYNC_HIGH_WATER
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let highest = high.entry(session.clone()).or_insert(generation);
        *highest = (*highest).max(generation);
    }
    channels.insert(session.clone(), (generation, sender.downgrade()));
    LegacySyncRegistration {
        session,
        generation,
    }
}

#[cfg(test)]
#[path = "tombstone_writer_tests.rs"]
mod tombstone_writer_tests;
