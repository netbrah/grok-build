//! One public mailbox orders chat commands, read views and persistence requests.
//! The reducer may wait for local I/O during bootstrap and after any command.
//! Its private port never sends work back to that mailbox.

use super::*;
use crate::session::SessionTranscriptReader;
use crate::session::chat_persistence::ChannelChatPersistence;
use crate::session::storage::{AppendUpdateError, PersistedDataLight};
use crate::session::usage_file::{SessionUsageFile, UsageSummary};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;
use xai_chat_state::{
    ChatStateActor, ChatStateEvent, ChatStateHandle, PruningConfig, StrictAppendAck,
    StrictAppendError, commands::ChatStateCommand,
};
use xai_grok_sampling_types::SamplingConfig;

type Reply<T> = oneshot::Sender<io::Result<T>>;
type Backfill = (Summary, Vec<SessionUpdate>);

pub struct AttachChat {
    conversation: Vec<ConversationItem>,
    sampling: SamplingConfig,
    pruning: PruningConfig,
    events: mpsc::UnboundedSender<ChatStateEvent>,
    ready: Reply<()>,
}

pub struct DispatchChat(ChatStateCommand);

#[derive(Debug)]
pub struct Retire(());

pub(crate) fn retire_writer(tx: &mpsc::UnboundedSender<PersistenceMsg>) {
    let _ = tx.send(PersistenceMsg::Retire(Retire(())));
}

impl std::fmt::Debug for DispatchChat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DispatchChat")
    }
}
impl std::fmt::Debug for AttachChat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttachChat")
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "session store closed")
}

impl PersistenceHandle {
    pub(crate) async fn attach_chat(
        &self,
        conversation: Vec<ConversationItem>,
        sampling: SamplingConfig,
        pruning: PruningConfig,
        events: mpsc::UnboundedSender<ChatStateEvent>,
    ) -> io::Result<ChatStateHandle> {
        let tx = if self.is_noop() {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(SessionStoreActor::memory_only(rx));
            tx
        } else {
            self.tx.clone()
        };
        let (ready, response) = oneshot::channel();
        tx.send(PersistenceMsg::AttachChat(Box::new(AttachChat {
            conversation,
            sampling,
            pruning,
            events,
            ready,
        })))
        .map_err(|_| closed())?;
        response.await.map_err(|_| closed())??;
        let dispatch = move |command| {
            let message = PersistenceMsg::DispatchChat(Box::new(DispatchChat(command)));
            tx.send(message)
                .map_err(|mpsc::error::SendError(envelope)| {
                    let PersistenceMsg::DispatchChat(command) = envelope else {
                        unreachable!()
                    };
                    mpsc::error::SendError(command.0)
                })
        };
        Ok(ChatStateHandle::from_dispatch(dispatch))
    }
}

pub struct ReceiptWrite {
    id: String,
    bytes: Vec<u8>,
    reply: Reply<()>,
}

impl std::fmt::Debug for ReceiptWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceiptWrite")
            .field("size", &self.bytes.len())
            .finish()
    }
}

/// The reply acknowledges the synced fact. Losing the reply leaves its ID
/// available for an identical retry, including after writer handover.
pub(crate) async fn record_receipt(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    id: &str,
    bytes: Vec<u8>,
) -> io::Result<()> {
    enqueue_receipt(tx, id, bytes)?
        .await
        .map_err(|_| closed())?
}

pub(crate) fn enqueue_receipt(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    id: &str,
    bytes: Vec<u8>,
) -> io::Result<oneshot::Receiver<io::Result<()>>> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::RecordReceipt(Box::new(ReceiptWrite {
        id: id.to_owned(),
        bytes,
        reply,
    })))
    .map_err(|_| closed())?;
    Ok(response)
}

pub struct OutputWrite {
    reference: String,
    bytes: Vec<u8>,
    ticket: crate::session::compaction_config::StopTicket,
    reply: Reply<()>,
}

impl std::fmt::Debug for OutputWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputWrite")
            .field("size", &self.bytes.len())
            .finish()
    }
}

pub(crate) async fn publish_spill(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    bytes: Vec<u8>,
    ticket: crate::session::compaction_config::StopTicket,
) -> io::Result<String> {
    let reference = format!("grok-output:{}", uuid::Uuid::new_v4().simple());
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::PublishOutput(Box::new(OutputWrite {
        reference: reference.clone(),
        bytes,
        ticket,
        reply,
    })))
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())??;
    Ok(reference)
}

pub(crate) async fn read_spill(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    reference: &str,
) -> io::Result<Vec<u8>> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::ReadOutput {
        reference: reference.to_owned(),
        reply,
    })
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())?
}

/// Layer 4A durable step execution and immutable CAS blob operations routed through
/// `SessionStoreActor` so every mutation remains single-writer and ordered.
pub enum StepStoreOp {
    PutBlob {
        bytes: Vec<u8>,
        reply: Reply<xai_grok_session_kernel::frame::Blake3Hash>,
    },
    GetBlob {
        hash: xai_grok_session_kernel::frame::Blake3Hash,
        reply: Reply<Vec<u8>>,
    },
    ResolvePayload {
        payload: xai_grok_session_kernel::frame::Payload,
        reply: Reply<Vec<u8>>,
    },
    AppendFrame {
        class: xai_grok_session_kernel::frame::FrameClass,
        entry: Box<xai_grok_session_kernel::frame::JournalEntryKind>,
        max_crash_restarts: u8,
        reply: Reply<xai_grok_session_kernel::step_fold::StepFoldState>,
    },
    ReadState {
        reply: Reply<xai_grok_session_kernel::step_fold::StepFoldState>,
    },
}

impl std::fmt::Debug for StepStoreOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PutBlob { bytes, .. } => f
                .debug_struct("StepStoreOp::PutBlob")
                .field("len", &bytes.len())
                .finish(),
            Self::GetBlob { .. } => f.write_str("StepStoreOp::GetBlob"),
            Self::ResolvePayload { .. } => f.write_str("StepStoreOp::ResolvePayload"),
            Self::AppendFrame { class, .. } => f
                .debug_struct("StepStoreOp::AppendFrame")
                .field("class", class)
                .finish(),
            Self::ReadState { .. } => f.write_str("StepStoreOp::ReadState"),
        }
    }
}

impl StepStoreOp {
    fn fail(self, error: io::Error) {
        match self {
            Self::PutBlob { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::GetBlob { reply, .. } | Self::ResolvePayload { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::AppendFrame { reply, .. } | Self::ReadState { reply } => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

pub(crate) async fn put_cas_blob(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    bytes: Vec<u8>,
) -> io::Result<xai_grok_session_kernel::frame::Blake3Hash> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::StepStore(Box::new(StepStoreOp::PutBlob {
        bytes,
        reply,
    })))
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())?
}

pub(crate) async fn get_cas_blob(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    hash: xai_grok_session_kernel::frame::Blake3Hash,
) -> io::Result<Vec<u8>> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::StepStore(Box::new(StepStoreOp::GetBlob {
        hash,
        reply,
    })))
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())?
}

pub(crate) async fn resolve_step_payload(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    payload: xai_grok_session_kernel::frame::Payload,
) -> io::Result<Vec<u8>> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::StepStore(Box::new(
        StepStoreOp::ResolvePayload { payload, reply },
    )))
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())?
}

pub(crate) async fn append_step_frame(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    class: xai_grok_session_kernel::frame::FrameClass,
    entry: xai_grok_session_kernel::frame::JournalEntryKind,
    max_crash_restarts: u8,
) -> io::Result<xai_grok_session_kernel::step_fold::StepFoldState> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::StepStore(Box::new(
        StepStoreOp::AppendFrame {
            class,
            entry: Box::new(entry),
            max_crash_restarts,
            reply,
        },
    )))
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())?
}

pub(crate) async fn step_fold_state(
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
) -> io::Result<xai_grok_session_kernel::step_fold::StepFoldState> {
    let (reply, response) = oneshot::channel();
    tx.send(PersistenceMsg::StepStore(Box::new(
        StepStoreOp::ReadState { reply },
    )))
    .map_err(|_| closed())?;
    response.await.map_err(|_| closed())?
}

enum Barrier {
    Drain,
    SyncDirty,
    SyncAllForExport,
}

enum SessionChange {
    Receipt {
        id: String,
        bytes: Vec<u8>,
    },
    Output {
        reference: String,
        bytes: Vec<u8>,
        ticket: crate::session::compaction_config::StopTicket,
    },
    Update(SessionUpdate),
    Chat(ConversationItem),
    PublishCompaction {
        expected: xai_chat_state::CompactionSnapshot,
        commit: Box<xai_chat_state::persistence::CompactionCommit>,
    },
    CheckedReplace {
        expected: xai_chat_state::CompactionSnapshot,
        items: Vec<ConversationItem>,
        target: Option<usize>,
    },
    RecordToolIntent(
        Vec<ConversationItem>,
        xai_chat_state::persistence::AttemptFence,
    ),
    ReplaceChatHistory(Vec<ConversationItem>),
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
    SearchRoute(PersistedSearchRoute),
    GoalModeState(Box<crate::session::goal_tracker::GoalOrchestration>),
    WorkflowRunState(crate::session::workflow::store::WorkflowRunManifest),
    DeleteWorkflowRunState(String),
    GeneratedTitle(String),
    RegenerateTitle(String),
    LastRecap(Option<String>),
    LastTurnSummary(Option<(String, String)>),
    RewindPoint(RewindPoint),
    TruncateRewindPoints {
        from_index: usize,
    },
    MergeRewindPointsFrom {
        target_index: usize,
    },
    CollectionId(String),
    NextTraceTurn {
        next_trace_turn: u64,
        request_id: Option<String>,
    },
    Signals(Box<SessionSignals>),
    AnnouncementState(crate::session::announcement_state::AnnouncementState),
    Feedback(Box<LocalFeedbackEntry>),
    Btw(BtwEntry),
    GitHead {
        commit: Option<String>,
        branch: Option<String>,
    },
    CompactionCheckpoint(crate::extensions::notification::CompactionCheckpointFile),
    CompactionRequest(crate::extensions::notification::CompactionRequestFile),
    RecapRequest(crate::extensions::notification::RecapRequestFile),
    CompactionSegment(crate::extensions::notification::CompactionSegmentFile),

    WakeStart(WakeStart, tokio_util::sync::CancellationToken),
    WakeAbort(WakeSummaryState),
    DeleteGoalModeState,
    ProbeWritable,
    Usage(Box<SessionUsageFile>),
    CloseMemoryExport,
}

enum ExternalEffect {
    SetRemoteAgentId(String),
    ContentChunk(PersistenceContentChunk),
    ManualTitleRenamed(String),
    ResetTitleToAuto,
    ShareToBackend {
        messages: Vec<crate::session::export::ExportedMessage>,
        respond_to: tokio::sync::oneshot::Sender<
            Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
        >,
    },
    CloseMemoryExport {
        session_id: String,
        respond_to: tokio::sync::oneshot::Sender<io::Result<()>>,
    },

    DiskFull,
    Acp(Box<acp::SessionNotification>),
    Title(String),
    Model(String),
    Flush,
    Upgrade {
        auth_manager: Arc<xai_grok_login::AuthManager>,
        cut: Box<Backfill>,
    },
}

#[async_trait::async_trait]
trait SessionStorageBackend: Send + 'static {
    async fn recover(&mut self) -> io::Result<PersistedDataLight>;
    async fn commit(&mut self, change: SessionChange) -> io::Result<()>;
    async fn append_durably(&mut self, update: SessionUpdate) -> Result<(), AppendUpdateError>;
    async fn append_cwd(
        &mut self,
        item: ConversationItem,
    ) -> Result<StrictAppendAck, StrictAppendError>;
    async fn stamp(&mut self, identity: SessionIdentity) -> io::Result<SessionIdentity>;
    async fn usage(&mut self) -> io::Result<Option<SessionUsageFile>>;
    async fn barrier(&mut self, kind: Barrier) -> io::Result<()>;
    async fn pin(&mut self) -> io::Result<SessionTranscriptReader>;
    async fn snapshot(&mut self) -> anyhow::Result<SessionStateCopy>;

    async fn best_effort_export(&mut self) -> anyhow::Result<SessionStateCopy> {
        if let Err(error) = self.barrier(Barrier::SyncAllForExport).await {
            tracing::warn!(%error, "exporting the available session files after a sync failure");
        }
        self.snapshot().await
    }

    async fn backfill(&mut self) -> io::Result<Backfill>;
    async fn step_op(&mut self, op: StepStoreOp) {
        op.fail(io::Error::new(
            io::ErrorKind::Unsupported,
            "Layer 4A step operations are unsupported on this backend",
        ));
    }
    async fn close(&mut self) -> io::Result<()>;
}

enum Commit {
    Write(Box<SessionChange>, Option<Reply<()>>),
    Durable(
        SessionUpdate,
        oneshot::Sender<Result<(), AppendUpdateError>>,
    ),
    Cwd(
        ConversationItem,
        oneshot::Sender<Result<StrictAppendAck, StrictAppendError>>,
    ),
    Stamp(SessionIdentity, Reply<SessionIdentity>),
}

impl Commit {
    fn write(change: SessionChange, reply: Option<Reply<()>>) -> Self {
        Self::Write(Box::new(change), reply)
    }
}

enum Snapshot {
    Pin(Reply<SessionTranscriptReader>),
    Export(oneshot::Sender<anyhow::Result<SessionStateCopy>>),
    Resume(Reply<PersistedDataLight>),
    Backfill(Reply<Backfill>),
    Usage(Reply<Option<SessionUsageFile>>),
}

enum LocalJob {
    Commit(Commit),
    Barrier(Barrier, Option<Reply<()>>),
    Snapshot(Snapshot),
    Step(Box<StepStoreOp>),
    #[cfg(test)]
    HoldForTest {
        entered: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
    Forward(Box<ExternalEffect>),
    Close(Reply<()>),
}

#[derive(Clone)]
pub(crate) struct LocalIoPort {
    jobs: mpsc::UnboundedSender<(u64, LocalJob)>,
    admission: Arc<AtomicU64>,
}

impl LocalIoPort {
    fn submit(&self, job: LocalJob) -> io::Result<()> {
        let sequence = self.admission.load(Ordering::Relaxed);
        self.jobs.send((sequence, job)).map_err(|_| closed())
    }

    fn commit(&self, job: Commit) -> io::Result<()> {
        self.submit(LocalJob::Commit(job))
    }

    async fn read<T>(&self, request: impl FnOnce(Reply<T>) -> Snapshot) -> io::Result<T> {
        let (reply, response) = oneshot::channel();
        self.submit(LocalJob::Snapshot(request(reply)))?;
        response.await.map_err(|_| closed())?
    }

    pub(crate) fn send(&self, msg: PersistenceMsg) -> io::Result<()> {
        let change = match msg {
            PersistenceMsg::RecordReceipt(write) => {
                let ReceiptWrite { id, bytes, reply } = *write;
                return self.commit(Commit::write(
                    SessionChange::Receipt { id, bytes },
                    Some(reply),
                ));
            }
            PersistenceMsg::StepStore(op) => {
                return self.submit(LocalJob::Step(op));
            }
            PersistenceMsg::PublishOutput(write) => {
                let OutputWrite {
                    reference,
                    bytes,
                    ticket,
                    reply,
                } = *write;
                return ticket
                    .with_current(|| {
                        self.commit(Commit::write(
                            SessionChange::Output {
                                reference,
                                bytes,
                                ticket: ticket.clone(),
                            },
                            Some(reply),
                        ))
                    })
                    .unwrap_or_else(|| Err(io::ErrorKind::Interrupted.into()));
            }
            PersistenceMsg::ReadOutput { .. } => unreachable!("read at the owner cut"),
            PersistenceMsg::Update(update) => SessionChange::Update(update),
            PersistenceMsg::Chat(chat_msg) => SessionChange::Chat(chat_msg),
            PersistenceMsg::PublishCompaction {
                expected,
                commit,
                respond_to,
            } => {
                return self.commit(Commit::write(
                    SessionChange::PublishCompaction { expected, commit },
                    Some(respond_to),
                ));
            }
            PersistenceMsg::PersistHistoryRewriteAndAck {
                expected,
                items,
                respond_to,
            } => {
                return self.commit(Commit::write(
                    SessionChange::CheckedReplace {
                        expected,
                        items,
                        target: None,
                    },
                    Some(respond_to),
                ));
            }
            PersistenceMsg::RecordToolIntent {
                items,
                fence,
                respond_to,
            } => {
                return self.commit(Commit::write(
                    SessionChange::RecordToolIntent(items, fence),
                    Some(respond_to),
                ));
            }
            PersistenceMsg::Rewind {
                expected,
                items,
                target,
                respond_to,
            } => {
                return self.commit(Commit::write(
                    SessionChange::CheckedReplace {
                        expected,
                        items,
                        target: Some(target),
                    },
                    Some(respond_to),
                ));
            }
            PersistenceMsg::SyncAndPin { respond_to } => {
                return self.submit(LocalJob::Snapshot(Snapshot::Pin(respond_to)));
            }
            PersistenceMsg::ReplaceChatHistory(messages) => {
                SessionChange::ReplaceChatHistory(messages)
            }
            PersistenceMsg::CurrentModel {
                model_id,
                agent,
                reasoning_effort,
                context_window,
            } => SessionChange::CurrentModel {
                model_id,
                agent,
                reasoning_effort,
                context_window,
            },
            PersistenceMsg::PlanState(state) => SessionChange::PlanState(state),
            PersistenceMsg::PlanModeState(state) => SessionChange::PlanModeState(state),
            PersistenceMsg::SearchRoute(route) => SessionChange::SearchRoute(route),
            PersistenceMsg::GoalModeState(state) => SessionChange::GoalModeState(Box::new(state)),
            PersistenceMsg::WorkflowRunState(manifest) => SessionChange::WorkflowRunState(manifest),
            PersistenceMsg::DeleteWorkflowRunState(run_id) => {
                SessionChange::DeleteWorkflowRunState(run_id)
            }
            PersistenceMsg::GeneratedTitle(title) => SessionChange::GeneratedTitle(title),
            PersistenceMsg::RegenerateTitle(title) => SessionChange::RegenerateTitle(title),
            PersistenceMsg::LastRecap(recap) => SessionChange::LastRecap(recap),
            PersistenceMsg::LastTurnSummary(summary) => SessionChange::LastTurnSummary(summary),
            PersistenceMsg::RewindPoint(point) => SessionChange::RewindPoint(point),
            PersistenceMsg::TruncateRewindPoints { from_index } => {
                SessionChange::TruncateRewindPoints { from_index }
            }
            PersistenceMsg::MergeRewindPointsFrom { target_index } => {
                SessionChange::MergeRewindPointsFrom { target_index }
            }
            PersistenceMsg::CollectionId(collection_id) => {
                SessionChange::CollectionId(collection_id)
            }
            PersistenceMsg::NextTraceTurn {
                next_trace_turn,
                request_id,
            } => SessionChange::NextTraceTurn {
                next_trace_turn,
                request_id,
            },
            PersistenceMsg::Signals(signals) => SessionChange::Signals(Box::new(signals)),
            PersistenceMsg::AnnouncementState(state) => SessionChange::AnnouncementState(state),
            PersistenceMsg::Feedback(entry) => SessionChange::Feedback(Box::new(entry)),
            PersistenceMsg::Btw(entry) => SessionChange::Btw(entry),
            PersistenceMsg::GitHead { commit, branch } => SessionChange::GitHead { commit, branch },
            PersistenceMsg::CompactionCheckpoint(checkpoint) => {
                SessionChange::CompactionCheckpoint(checkpoint)
            }
            PersistenceMsg::CompactionRequest(request) => SessionChange::CompactionRequest(request),
            PersistenceMsg::RecapRequest(request) => SessionChange::RecapRequest(request),
            PersistenceMsg::CompactionSegment(segment) => SessionChange::CompactionSegment(segment),
            PersistenceMsg::SetRemoteAgentId(agent_id) => {
                return self.submit(LocalJob::Forward(Box::new(
                    ExternalEffect::SetRemoteAgentId(agent_id),
                )));
            }
            PersistenceMsg::ContentChunk(content_chunks) => {
                return self.submit(LocalJob::Forward(Box::new(ExternalEffect::ContentChunk(
                    content_chunks,
                ))));
            }
            PersistenceMsg::ManualTitleRenamed(title) => {
                return self.submit(LocalJob::Forward(Box::new(
                    ExternalEffect::ManualTitleRenamed(title),
                )));
            }
            PersistenceMsg::ResetTitleToAuto => {
                return self.submit(LocalJob::Forward(Box::new(
                    ExternalEffect::ResetTitleToAuto,
                )));
            }
            PersistenceMsg::ShareToBackend {
                messages,
                respond_to,
            } => {
                return self.submit(LocalJob::Forward(Box::new(
                    ExternalEffect::ShareToBackend {
                        messages,
                        respond_to,
                    },
                )));
            }
            PersistenceMsg::CloseMemoryExport {
                session_id,
                respond_to,
            } => {
                return self.submit(LocalJob::Forward(Box::new(
                    ExternalEffect::CloseMemoryExport {
                        session_id,
                        respond_to,
                    },
                )));
            }
            PersistenceMsg::AppendUpdateDurablyAndAck { update, respond_to } => {
                return self.commit(Commit::Durable(update, respond_to));
            }
            PersistenceMsg::AppendCwdSwitchAndAck { item, respond_to } => {
                return self.commit(Commit::Cwd(item, respond_to));
            }
            PersistenceMsg::StampSessionIdentity {
                identity,
                respond_to,
            } => return self.commit(Commit::Stamp(identity, respond_to)),
            PersistenceMsg::Flush => return self.submit(LocalJob::Barrier(Barrier::Drain, None)),
            PersistenceMsg::FlushAndAck { respond_to } => {
                return self.submit(LocalJob::Barrier(Barrier::SyncDirty, Some(respond_to)));
            }
            PersistenceMsg::CopyFile { one_shot } => {
                return self.submit(LocalJob::Snapshot(Snapshot::Export(one_shot)));
            }
            PersistenceMsg::ProbeWritable { respond_to } => {
                return self.commit(Commit::write(
                    SessionChange::ProbeWritable,
                    Some(respond_to),
                ));
            }
            PersistenceMsg::WorkflowRunStateAndAck {
                manifest,
                respond_to,
            } => {
                return self.commit(Commit::write(
                    SessionChange::WorkflowRunState(manifest),
                    Some(respond_to),
                ));
            }
            PersistenceMsg::DeleteGoalModeState { respond_to } => {
                return self.commit(Commit::write(
                    SessionChange::DeleteGoalModeState,
                    Some(respond_to),
                ));
            }
            PersistenceMsg::WakeStart {
                start,
                abort,
                respond_to,
            } => {
                return self.commit(Commit::write(
                    SessionChange::WakeStart(start, abort),
                    Some(respond_to),
                ));
            }
            PersistenceMsg::WakeAbort { prior, respond_to } => {
                return self.commit(Commit::write(
                    SessionChange::WakeAbort(prior),
                    Some(respond_to),
                ));
            }
            #[cfg(test)]
            PersistenceMsg::HoldForTest { entered, release } => {
                return self.submit(LocalJob::HoldForTest { entered, release });
            }
            #[cfg(test)]
            PersistenceMsg::WorkerForTest(_) => unreachable!("handled by the session owner"),
            PersistenceMsg::AttachChat(_)
            | PersistenceMsg::DispatchChat(_)
            | PersistenceMsg::UsageTurn { .. }
            | PersistenceMsg::UpgradeToWriteback { .. }
            | PersistenceMsg::Resume { .. }
            | PersistenceMsg::Retire(_) => unreachable!("handled by the session owner"),
        };
        self.commit(Commit::write(change, None))
    }

    async fn close(self) {
        let (reply, response) = oneshot::channel();
        if self.submit(LocalJob::Close(reply)).is_ok() {
            let _ = response.await;
        }
    }
}

async fn run_io(
    mut backend: impl SessionStorageBackend,
    mut jobs: mpsc::UnboundedReceiver<(u64, LocalJob)>,
    effects: mpsc::UnboundedSender<ExternalEffect>,
    _lease: Option<WriterLease>,
) {
    let mut applied = 0;
    let mut ordinal = 0u64;
    while let Some((sequence, job)) = jobs.recv().await {
        debug_assert!(
            sequence >= applied,
            "local writes overtook a preceding command"
        );
        if sequence != applied {
            applied = sequence;
            ordinal = 0;
        }
        ordinal += 1;
        tracing::trace!(sequence, ordinal, "ordered session I/O");
        match job {
            LocalJob::Commit(commit) => match commit {
                Commit::Write(change, reply) => {
                    let result = backend.commit(*change).await;
                    if let Some(reply) = reply {
                        let _ = reply.send(result);
                    } else if let Err(error) = result {
                        tracing::warn!(%error, "session write failed");
                    }
                }
                Commit::Durable(update, reply) => {
                    let result = backend.append_durably(update).await;
                    if let Err(Err(error)) = reply.send(result) {
                        tracing::warn!(%error, "failed to write durable update");
                    }
                }
                Commit::Cwd(item, reply) => {
                    let _ = reply.send(backend.append_cwd(item).await);
                }
                Commit::Stamp(identity, reply) => {
                    let _ = reply.send(backend.stamp(identity).await);
                }
            },
            LocalJob::Barrier(kind, reply) => {
                let result = backend.barrier(kind).await;
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            LocalJob::Snapshot(request) => match request {
                Snapshot::Pin(reply) => {
                    let _ = reply.send(backend.pin().await);
                }
                Snapshot::Export(reply) => {
                    let _ = reply.send(backend.best_effort_export().await);
                }
                Snapshot::Resume(reply) => {
                    let _ = backend.barrier(Barrier::Drain).await;
                    let _ = reply.send(backend.recover().await);
                }
                Snapshot::Backfill(reply) => {
                    let _ = backend.barrier(Barrier::Drain).await;
                    let _ = reply.send(backend.backfill().await);
                }
                Snapshot::Usage(reply) => {
                    let _ = reply.send(backend.usage().await);
                }
            },
            LocalJob::Step(op) => {
                backend.step_op(*op).await;
            }
            #[cfg(test)]
            LocalJob::HoldForTest { entered, release } => {
                let _ = entered.send(());
                let _ = release.await;
            }
            LocalJob::Forward(effect) => {
                let _ = effects.send(*effect);
            }
            LocalJob::Close(reply) => {
                let _ = reply.send(backend.close().await);
                return;
            }
        }
    }
    let _ = backend.close().await;
}

pub(super) struct SessionStoreActor {
    session_id: String,
    chat: Option<ChatStateActor>,
    io: Option<LocalIoPort>,
    last_usage_live: Option<UsageSummary>,
    last_usage_turn: Option<u32>,
    last_incoming_turn: Option<u32>,
    resumed_search_route_check: ResumedSearchRouteCheck,
}

impl SessionStoreActor {
    async fn memory_only(mut rx: mpsc::UnboundedReceiver<PersistenceMsg>) {
        let mut owner = Self {
            chat: None,
            io: None,
            session_id: String::new(),
            last_usage_live: None,
            last_usage_turn: None,
            last_incoming_turn: None,
            resumed_search_route_check: Default::default(),
        };
        while let Some(msg) = rx.recv().await {
            owner.dispatch(msg).await;
        }
    }

    async fn attach(&mut self, init: AttachChat) {
        let AttachChat {
            conversation,
            sampling,
            pruning,
            events,
            ready,
        } = init;
        if self.chat.is_some() {
            let _ = ready.send(Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "chat already attached",
            )));
            return;
        }
        if ready.is_closed() {
            return;
        }
        // A fork can supply a transformed image. The initial guarded write
        // must compare against the journal before that transformation.
        let conversation = if let Some(port) = &self.io {
            match port
                .read(Snapshot::Pin)
                .await
                .and_then(|view| view.chat_history())
            {
                Ok(items) => items,
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            }
        } else {
            conversation
        };
        let persistence: Box<dyn xai_chat_state::ChatPersistence> = match &self.io {
            Some(port) => Box::new(ChannelChatPersistence::local(port.clone())),
            None => Box::new(xai_chat_state::NullChatPersistence),
        };
        let chat = ChatStateActor::embedded(conversation, sampling, pruning, persistence, events);
        if self.io.as_ref().is_some_and(|io| io.jobs.is_closed()) {
            let _ = ready.send(Err(closed()));
        } else if ready.send(Ok(())).is_ok() {
            self.chat = Some(chat);
        }
    }

    async fn dispatch(&mut self, msg: PersistenceMsg) {
        match msg {
            PersistenceMsg::AttachChat(init) => self.attach(*init).await,
            PersistenceMsg::DispatchChat(command) => {
                if let Some(chat) = &mut self.chat {
                    chat.dispatch_embedded(command.0).await;
                }
            }
            msg => {
                let Some(io) = &self.io else {
                    if let PersistenceMsg::StepStore(op) = msg {
                        op.fail(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "noop persistence store does not support Layer 4A step storage",
                        ));
                    }
                    return;
                };
                match msg {
                    PersistenceMsg::ReadOutput { reference, reply } => {
                        let result = match io.read(Snapshot::Pin).await {
                            Ok(cut) => {
                                tokio::task::spawn_blocking(move || cut.read_spill(&reference))
                                    .await
                                    .map_err(io::Error::other)
                                    .and_then(|r| r)
                            }
                            Err(error) => Err(error),
                        };
                        let _ = reply.send(result);
                    }
                    PersistenceMsg::Resume { respond_to } => {
                        let mut data = io.read(Snapshot::Resume).await;
                        if let (Ok(view), Some(chat)) = (&mut data, &mut self.chat) {
                            let (reply, response) = oneshot::channel();
                            chat.dispatch_embedded(ChatStateCommand::GetConversation { reply })
                                .await;
                            if let Ok(items) = response.await {
                                view.chat_history = items;
                            }
                        }
                        let _ = respond_to.send(data);
                    }
                    PersistenceMsg::UsageTurn {
                        turn_number,
                        live,
                        respond_to,
                    } => {
                        let result = self.persist_usage_turn(turn_number, live).await;
                        if let Err(error) = &result {
                            tracing::warn!(?error, turn_number, "failed to write session usage");
                        }
                        let _ = respond_to.send(result);
                    }
                    msg => {
                        if let PersistenceMsg::SearchRoute(route) = &msg {
                            self.resumed_search_route_check.observe(*route);
                        }
                        let _ = io.send(msg);
                    }
                }
            }
        }
    }

    async fn persist_usage_turn(&mut self, turn_number: u32, live: UsageSummary) -> io::Result<()> {
        let io = self.io.as_ref().ok_or_else(closed)?;
        let mut file = io
            .read(Snapshot::Usage)
            .await?
            .unwrap_or_else(|| SessionUsageFile::new(self.session_id.clone()));
        file.session_id = self.session_id.clone();
        file.restore_apply_cursor(self.last_incoming_turn, self.last_usage_turn);
        file.apply_turn(
            turn_number,
            Utc::now().to_rfc3339(),
            &live,
            self.last_usage_live.as_ref(),
        );
        let (incoming, written) = file.apply_cursor();
        let (reply, result) = oneshot::channel();
        io.commit(Commit::write(
            SessionChange::Usage(Box::new(file)),
            Some(reply),
        ))?;
        result.await.map_err(|_| closed())??;
        self.last_usage_live = Some(live);
        self.last_incoming_turn = incoming;
        self.last_usage_turn = written;
        Ok(())
    }

    pub(super) async fn run(input: SessionPersistence, lease: Option<WriterLease>) {
        let (effects, outbox) = mpsc::unbounded_channel();
        let (jobs, inbox) = mpsc::unbounded_channel();
        let admission = Arc::new(AtomicU64::new(0));
        let port = LocalIoPort {
            jobs,
            admission: Arc::clone(&admission),
        };
        let (closed_exports, mut markers) = mpsc::unbounded_channel();
        let mut rx = input.rx;
        let session_id = input.info.id.to_string();
        let info = input.info;
        let manager = EffectManager {
            info: info.clone(),
            remote_sync: input.remote_sync,
            relay_sync: input.relay_sync,
            summary: input.summary,
            registry_title_sync: input.registry_title_sync,
            gateway: input.gateway,
            search_index: input.search_index,
            legacy_sync_generation: input.legacy_sync_generation,
            created_fresh: input.created_fresh,
            closed_exports,
        };
        let mut had_remote = manager.remote_sync.is_some();
        tokio::spawn(manager.run(outbox));
        let storage = LocalJsonlCasStore {
            info: info.clone(),
            storage: input.storage,
            pending_notification: input.pending_notification,
            dirty_files: input.dirty_files,
            pending_write_error: input.pending_write_error,
            persisted_search_route: input.persisted_search_route,
            disk_full_tx: input.disk_full_tx,
            disk_full_notified: input.disk_full_notified,
            effects: effects.clone(),
        };
        let worker = tokio::spawn(run_io(storage, inbox, effects.clone(), lease));
        let mut owner = Self {
            chat: None,
            session_id,
            io: Some(port.clone()),
            last_usage_live: input.last_usage_live,
            last_usage_turn: input.last_usage_turn,
            last_incoming_turn: input.last_incoming_turn,
            resumed_search_route_check: input.resumed_search_route_check,
        };
        let mut last_worktree_touch = std::time::Instant::now();
        let retired = loop {
            let msg = tokio::select! {
                biased;
                _ = port.jobs.closed() => break false,
                Some(reply) = markers.recv() => {
                    admission.fetch_add(1, Ordering::Relaxed);
                    let _ = port.commit(Commit::write(SessionChange::CloseMemoryExport, Some(reply)));
                    continue;
                }
                msg = rx.recv() => match msg {
                    Some(PersistenceMsg::Retire(Retire(()))) => break true,
                    Some(msg) => msg,
                    None => break false,
                },
            };
            #[cfg(test)]
            if let PersistenceMsg::WorkerForTest(reply) = msg {
                let _ = reply.send(worker.abort_handle());
                continue;
            }
            #[cfg(test)]
            actor_pause::maybe_pause(&owner.session_id, &msg).await;
            if last_worktree_touch.elapsed() >= WORKTREE_TOUCH_INTERVAL {
                last_worktree_touch = std::time::Instant::now();
                spawn_worktree_touch(&info);
            }
            admission.fetch_add(1, Ordering::Relaxed);
            if let PersistenceMsg::UpgradeToWriteback { auth_manager } = msg {
                match port.read(Snapshot::Backfill).await {
                    Ok(cut) => {
                        had_remote = true;
                        let _ = effects.send(ExternalEffect::Upgrade {
                            auth_manager,
                            cut: Box::new(cut),
                        });
                    }
                    Err(error) => {
                        tracing::warn!(%error, "writeback upgrade failed to read the session")
                    }
                }
            } else {
                owner.dispatch(msg).await;
            }
        };
        rx.close();
        while let Some(msg) = rx.recv().await {
            if let PersistenceMsg::AppendUpdateDurablyAndAck { respond_to, .. } = msg {
                let _ = respond_to.send(Err(AppendUpdateError::NotCommitted(closed())));
            }
        }
        drop(owner);
        port.close().await;
        if let Err(error) = worker.await {
            tracing::error!(%error, "local session writer stopped");
        }
        // Flush only updates that were persisted before Retire; never forward
        // unpersisted post-Retire ACP updates to remote after WriterLease drops.
        if retired && had_remote {
            let _ = effects.send(ExternalEffect::Flush);
        }
    }
}

type Slot = tokio::sync::Mutex<Option<Resident>>;
type Slots = std::collections::HashMap<PathBuf, std::sync::Weak<Slot>>;
static SLOTS: std::sync::LazyLock<std::sync::Mutex<Slots>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriterOwner {
    Root,
    Child,
}

struct Resident {
    tx: mpsc::WeakUnboundedSender<PersistenceMsg>,
    disk_full_rx: watch::Receiver<bool>,
    finished: watch::Receiver<()>,
    owner: WriterOwner,
    draining: Option<watch::Receiver<()>>,
}

pub(super) struct WriterLease {
    _slot: Arc<Slot>,
    _finish: watch::Sender<()>,
}

pub(super) struct Opening(tokio::sync::OwnedMutexGuard<Option<Resident>>);

impl Opening {
    pub(super) async fn reserve(path: &Path) -> io::Result<Self> {
        let absolute = std::path::absolute(path)?;
        let (parent, suffix) = absolute
            .ancestors()
            .find_map(|ancestor| {
                let resolved = dunce::canonicalize(ancestor).ok()?;
                Some((resolved, absolute.strip_prefix(ancestor).ok()?))
            })
            .ok_or_else(|| io::Error::other("could not resolve session directory"))?;
        let mut key = parent;
        for part in suffix.components() {
            match part {
                std::path::Component::ParentDir => {
                    key.pop();
                }
                std::path::Component::Normal(name) => key.push(name),
                _ => {}
            }
        }
        let slot = {
            let mut slots = SLOTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.retain(|_, entry| entry.strong_count() != 0);
            let entry = slots.entry(key).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let slot = Arc::new(Slot::new(None));
                *entry = Arc::downgrade(&slot);
                slot
            })
        };
        Ok(Self(slot.lock_owned().await))
    }

    pub(super) fn live(&self) -> Option<PersistenceHandle> {
        let entry = self.0.as_ref()?;
        let tx = entry.tx.upgrade()?;
        if tx.is_closed() || entry.finished.has_changed().is_err() {
            return None;
        }
        Some(PersistenceHandle {
            tx,
            noop: false,
            disk_full_rx: entry.disk_full_rx.clone(),
        })
    }

    pub(super) fn is_child_owned(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|entry| entry.owner == WriterOwner::Child && self.live().is_some())
    }

    pub(super) async fn retire(&mut self) {
        if let Some(entry) = self.0.as_mut() {
            // A3: If a timed-out close transferred retirement to an exit watcher,
            // wait for the exiting session thread to finish cancellation repair
            // before retiring the store actor.
            if let Some(mut draining) = entry.draining.take() {
                let _ = draining.changed().await;
            }
            if let Some(tx) = entry.tx.upgrade() {
                let _ = tx.send(PersistenceMsg::Retire(Retire(())));
            }
            let _ = entry.finished.changed().await;
            *self.0 = None;
        }
    }

    pub(super) fn publish(self, handle: &PersistenceHandle) -> WriterLease {
        self.publish_with_owner(handle, WriterOwner::Root)
    }

    pub(super) fn publish_with_owner(
        mut self,
        handle: &PersistenceHandle,
        owner: WriterOwner,
    ) -> WriterLease {
        let (finish, finished) = watch::channel(());
        *self.0 = Some(Resident {
            tx: handle.tx.downgrade(),
            disk_full_rx: handle.disk_full_rx.clone(),
            finished,
            owner,
            draining: None,
        });
        WriterLease {
            _slot: tokio::sync::OwnedMutexGuard::mutex(&self.0).clone(),
            _finish: finish,
        }
    }
}

/// Mark the live directory resident as draining until `done_rx` closes so a
/// concurrent re-open waits for cancellation repair instead of retiring early (A3).
pub(super) async fn defer_retire_until(
    path: &Path,
    tx: &mpsc::UnboundedSender<PersistenceMsg>,
    done_rx: watch::Receiver<()>,
) {
    if let Ok(mut opening) = Opening::reserve(path).await
        && let Some(entry) = opening.0.as_mut()
        && entry
            .tx
            .upgrade()
            .is_some_and(|current| current.same_channel(tx))
    {
        entry.draining = Some(done_rx);
    }
}

struct EffectManager {
    info: Info,
    remote_sync: Option<RemoteSync>,
    relay_sync: Option<crate::relay::RelaySync>,
    summary: crate::session::summary::SummaryGenerator,
    registry_title_sync: Option<RegistryGeneratedTitleSync>,
    gateway: Option<GatewaySender>,
    search_index: crate::session::storage::search::SharedSearchIndex,
    legacy_sync_generation: Option<u64>,
    created_fresh: bool,
    closed_exports: mpsc::UnboundedSender<Reply<()>>,
}
impl EffectManager {
    fn emit_disk_full_notification(&self) {
        let Some(gateway) = &self.gateway else {
            return;
        };
        let notification = XaiSessionNotification {
            session_id: self.info.id.clone(),
            update: XaiSessionUpdate::RetryState(RetryState::Failed {
                error_type: DISK_FULL_ERROR_TYPE.to_string(),
                message: DISK_FULL_USER_MESSAGE.to_string(),
            }),
            meta: None,
        };
        if let Ok(params) = serde_json::value::to_raw_value(&notification) {
            gateway.forward_fire_and_forget(acp::ExtNotification::new(
                "x.ai/session_notification",
                params.into(),
            ));
        }
    }
    fn queue_acp_sync(&self, notification: acp::SessionNotification) {
        if let Some(sync) = &self.remote_sync {
            sync.queue(notification.clone());
        }
        if let Some(relay) = &self.relay_sync {
            relay.queue(notification);
        }
    }
    /// Announce a newly adopted auto title (first generation or refresh) to the client, remote store, and session registry.
    /// Called only after the title actually landed on disk, so a title rejected for racing a manual `/rename` is never announced.
    fn announce_adopted_title(&self, title: String) {
        crate::session::summary::notify_client(&self.gateway, &self.info, &title);
        if let Some(sync) = &self.remote_sync {
            sync.set_title(title.clone());
        }
        if let Some(reg) = self.registry_title_sync.as_ref()
            && !reg.suppress_for_zdr
        {
            let client = reg.client.clone();
            let sid = self.info.id.to_string();
            tokio::spawn(async move {
                let req = crate::agent::session_registry_client::UpdateRequest {
                    summary: Some(title),
                    first_prompt: None,
                    last_turn_number: None,
                    repo_head_at_end: None,
                    restorable_turn_number: None,
                };
                if let Err(e) = client.update(&sid, &req).await {
                    tracing::warn!(
                        error = %e,
                        session_id = %sid,
                        "session registry summary sync failed after title update"
                    );
                }
            });
        }
    }

    fn upgrade_to_writeback(
        &mut self,
        auth_manager: Arc<xai_grok_login::AuthManager>,
        (summary, updates): Backfill,
    ) {
        if self.remote_sync.is_some() {
            return;
        }
        let remote_sync = match init_remote_sync(
            &summary,
            StorageMode::Writeback,
            Some(auth_manager),
            self.legacy_sync_generation,
        ) {
            Ok(Some(remote_sync)) => remote_sync,
            // ZDR team, or nothing to do: leave the session local-only.
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "writeback upgrade: remote sync init failed");
                return;
            }
        };
        // Fresh-only backfill; see `backfill_updates_to_sync`.
        let backfilled = backfill_updates_to_sync(self.created_fresh, updates, &remote_sync);
        if self.created_fresh {
            tracing::info!(
                session_id = %self.info.id,
                backfilled,
                "writeback enabled after settings arrival; backfilled local-only history",
            );
        } else {
            tracing::info!(
                session_id = %self.info.id,
                "writeback enabled for resumed session; forward-only, no backfill",
            );
        }
        self.remote_sync = Some(remote_sync);
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<ExternalEffect>) {
        while let Some(effect) = rx.recv().await {
            match effect {
                ExternalEffect::Upgrade { auth_manager, cut } => {
                    self.upgrade_to_writeback(auth_manager, *cut)
                }
                ExternalEffect::DiskFull => self.emit_disk_full_notification(),
                ExternalEffect::Acp(notification) => self.queue_acp_sync(*notification),
                ExternalEffect::Title(title) => self.announce_adopted_title(title),
                ExternalEffect::Model(model) => {
                    if let Some(sync) = &self.remote_sync {
                        sync.set_model_id(model);
                    }
                }
                ExternalEffect::Flush => {
                    if let Some(sync) = &self.remote_sync {
                        sync.flush();
                    }
                    if let Some(relay) = &self.relay_sync {
                        relay.flush();
                    }
                }
                ExternalEffect::SetRemoteAgentId(agent_id) => {
                    if let Some(sync) = &self.remote_sync {
                        sync.set_agent_id(agent_id);
                    }
                }
                ExternalEffect::ContentChunk(content_chunks) => {
                    let content_part = content_chunks
                        .content_chunks
                        .into_iter()
                        .filter_map(|content_chunk| match content_chunk {
                            acp::ContentBlock::Text(text) => Some(text.text),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.summary.update(content_part);

                    // Notify session search index so this turn becomes searchable
                    crate::session::storage::search::notify_session_updated(
                        self.search_index.decision().writer(),
                        &self.info.id.to_string(),
                        &self.info.cwd,
                    );
                }
                ExternalEffect::ManualTitleRenamed(title) => {
                    if let Some(sync) = &self.remote_sync {
                        sync.set_manual_title(title);
                    }
                }
                ExternalEffect::ResetTitleToAuto => {
                    self.summary.reset();
                    if let Some(sync) = &self.remote_sync {
                        sync.clear_title();
                    }
                }
                ExternalEffect::ShareToBackend {
                    messages,
                    respond_to,
                } => {
                    let reply = self.remote_sync.as_ref().map(|sync| {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        sync.share(messages, tx);
                        rx
                    });
                    let _ = respond_to.send(reply);
                }
                ExternalEffect::CloseMemoryExport {
                    session_id,
                    respond_to,
                } => {
                    let superseded = || {
                        self.legacy_sync_generation.is_some_and(|generation| {
                            legacy_sync_superseded(&session_id, generation)
                        })
                    };
                    let result = if self.info.id.0.as_ref() != session_id || superseded() {
                        Err(io::Error::other("memory export session mismatch"))
                    } else {
                        let sync = self.remote_sync.take();
                        async {
                            if let Some(sync) = sync {
                                sync.close_for_memory().await?;
                            }
                            if superseded() {
                                return Err(io::Error::other("memory export session changed"));
                            }
                            let (reply, result) = oneshot::channel();
                            self.closed_exports.send(reply).map_err(|_| closed())?;
                            result.await.map_err(|_| closed())??;
                            if superseded() {
                                return Err(io::Error::other("memory export session changed"));
                            }
                            Ok(())
                        }
                        .await
                    };
                    let _ = respond_to.send(result);
                }
            }
        }
    }
}

struct LocalJsonlCasStore {
    info: Info,
    storage: Arc<dyn StorageAdapter>,
    pending_notification: Option<acp::SessionNotification>,
    persisted_search_route: Option<PersistedSearchRoute>,
    disk_full_tx: watch::Sender<bool>,
    disk_full_notified: bool,
    dirty_files: crate::session::storage::SessionFileSet,
    pending_write_error: Option<io::Error>,
    effects: mpsc::UnboundedSender<ExternalEffect>,
}
impl LocalJsonlCasStore {
    fn session_dir(&self) -> PathBuf {
        self.storage
            .updates_file_path(&self.info)
            .and_then(|path| path.parent().map(Path::to_owned))
            .unwrap_or_else(|| session_dir(&self.info))
    }

    fn try_merge_text(prev: &mut acp::ContentBlock, new: &acp::ContentBlock) -> bool {
        match (prev, new) {
            (acp::ContentBlock::Text(prev_text), acp::ContentBlock::Text(new_text))
                if prev_text.annotations.is_none()
                    && prev_text.meta.is_none()
                    && new_text.annotations.is_none()
                    && new_text.meta.is_none() =>
            {
                prev_text.text.push_str(&new_text.text);
                true
            }
            _ => false,
        }
    }

    fn is_empty_chunk(update: &acp::SessionUpdate) -> bool {
        match update {
            acp::SessionUpdate::AgentMessageChunk(chunk)
            | acp::SessionUpdate::AgentThoughtChunk(chunk) => {
                let empty_text =
                    matches!(&chunk.content, acp::ContentBlock::Text(t) if t.text.is_empty());
                let no_meta = chunk.meta.is_none();
                empty_text && no_meta
            }
            _ => false,
        }
    }

    /// Attempt to merge consecutive ACP text notifications to reduce storage writes.
    /// Returns Some(notification) if the pending notification should be written now.
    fn maybe_merge_notification(
        &mut self,
        incoming: &acp::SessionNotification,
    ) -> Option<acp::SessionNotification> {
        // Always skip empty chunks: don't store them at all
        if Self::is_empty_chunk(&incoming.update) {
            return None;
        }

        let Some(pending) = self.pending_notification.take() else {
            self.pending_notification = Some(incoming.clone());
            return None;
        };

        let pending_update = pending.update.clone();
        match (&incoming.update, pending_update) {
            (
                acp::SessionUpdate::AgentMessageChunk(new_chunk),
                acp::SessionUpdate::AgentMessageChunk(mut pending_chunk),
            )
            | (
                acp::SessionUpdate::AgentThoughtChunk(new_chunk),
                acp::SessionUpdate::AgentThoughtChunk(mut pending_chunk),
            ) => {
                let did_merge = pending_chunk.meta.is_none()
                    && new_chunk.meta.is_none()
                    && Self::try_merge_text(&mut pending_chunk.content, &new_chunk.content);

                if did_merge {
                    let merged_update = match &incoming.update {
                        acp::SessionUpdate::AgentMessageChunk(_) => {
                            acp::SessionUpdate::AgentMessageChunk(pending_chunk)
                        }
                        acp::SessionUpdate::AgentThoughtChunk(_) => {
                            acp::SessionUpdate::AgentThoughtChunk(pending_chunk)
                        }
                        _ => unreachable!(),
                    };
                    self.pending_notification = Some(
                        acp::SessionNotification::new(incoming.session_id.clone(), merged_update)
                            .meta(incoming.meta.clone()),
                    );
                    None
                } else {
                    self.pending_notification = Some(incoming.clone());
                    Some(pending)
                }
            }
            _ => {
                self.pending_notification = Some(incoming.clone());
                Some(pending)
            }
        }
    }

    async fn write_update(
        &mut self,
        update: &SessionUpdate,
    ) -> Result<(), crate::session::storage::AppendUpdateError> {
        let result = self
            .storage
            .append_update_commit_aware(&self.info, update)
            .await;
        self.observe_append_update(&result);
        match &result {
            Ok(()) | Err(crate::session::storage::AppendUpdateError::Committed(_)) => {
                self.dirty_files.updates = true;
            }
            Err(crate::session::storage::AppendUpdateError::NotCommitted(error)) => {
                self.note_write_failure(error);
            }
        }
        result
    }

    fn note_write_failure(&mut self, error: &io::Error) {
        if self.pending_write_error.is_none() {
            self.pending_write_error = Some(io::Error::new(error.kind(), error.to_string()));
        }
    }

    fn take_pending_write_error(&mut self) -> io::Result<()> {
        match self.pending_write_error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn observe_io<T>(&mut self, result: &io::Result<T>) {
        match result {
            Ok(_) => self.clear_disk_full(),
            Err(error) if is_disk_full_io_error(error) => self.mark_disk_full(),
            Err(_) => {}
        }
    }

    fn observe_append_update(
        &mut self,
        result: &Result<(), crate::session::storage::AppendUpdateError>,
    ) {
        match result {
            Ok(()) => self.clear_disk_full(),
            Err(
                crate::session::storage::AppendUpdateError::NotCommitted(error)
                | crate::session::storage::AppendUpdateError::Committed(error),
            ) if is_disk_full_io_error(error) => self.mark_disk_full(),
            Err(_) => {}
        }
    }

    fn observe_append_chat(
        &mut self,
        result: &Result<(), crate::session::storage::AppendChatError>,
    ) {
        match result {
            Ok(()) => self.clear_disk_full(),
            Err(
                crate::session::storage::AppendChatError::NotCommitted(error)
                | crate::session::storage::AppendChatError::Committed(error),
            ) if is_disk_full_io_error(error) => self.mark_disk_full(),
            Err(_) => {}
        }
    }

    fn mark_disk_full(&mut self) {
        if !*self.disk_full_tx.borrow() {
            let _ = self.disk_full_tx.send(true);
        }
        if self.disk_full_notified {
            return;
        }
        self.disk_full_notified = true;
        self.emit(ExternalEffect::DiskFull);
    }

    fn clear_disk_full(&mut self) {
        if *self.disk_full_tx.borrow() {
            let _ = self.disk_full_tx.send(false);
        }
        self.disk_full_notified = false;
    }

    async fn probe_writable(&self) -> io::Result<()> {
        let dir = self
            .storage
            .updates_file_path(&self.info)
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "session directory is unknown; cannot probe disk space",
                )
            })?;
        tokio::task::spawn_blocking(move || {
            use xai_grok_config::session_io;
            let probe = dir.join(format!(".disk-{}", uuid::Uuid::new_v4()));
            session_io::publish(&probe, b"ok", false)?;
            session_io::remove(&probe)?;
            io::Result::Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Restore uncommitted failures; sync committed records before returning errors.
    async fn drain_pending(&mut self) -> Result<(), crate::session::storage::AppendUpdateError> {
        if let Some(notification) = self.pending_notification.take() {
            // Only this pending record can be retried. Preserve any earlier miss.
            let had_prior_latch = self.pending_write_error.is_some();
            let result = self
                .write_update(&SessionUpdate::Acp(Box::new(notification.clone())))
                .await;
            match SessionPersistence::finish_pending_append(notification, result) {
                PendingAppendOutcome::CommittedOk(notification) => {
                    self.queue_acp_sync(notification);
                }
                PendingAppendOutcome::CommittedErr(notification, error) => {
                    self.queue_acp_sync(notification);
                    return Err(crate::session::storage::AppendUpdateError::Committed(error));
                }
                PendingAppendOutcome::NotCommittedErr(notification, error) => {
                    self.pending_notification = Some(notification);
                    if !had_prior_latch {
                        self.pending_write_error = None;
                    }
                    return Err(crate::session::storage::AppendUpdateError::NotCommitted(
                        error,
                    ));
                }
            }
        }
        Ok(())
    }

    async fn handle_durable_append(
        &mut self,
        update: SessionUpdate,
    ) -> Result<(), crate::session::storage::AppendUpdateError> {
        match self.drain_pending().await {
            Ok(()) => {}
            // Pending is already in the file / page cache
            // Aborting here would drop a fire-and-forget TurnCompleted (the ack is dropped after the turn pre-flush) with no retry
            Err(crate::session::storage::AppendUpdateError::Committed(_)) => {}
            Err(error) => return Err(error),
        }
        let result = self
            .storage
            .append_update_durable_commit_aware(&self.info, &update)
            .await;
        self.observe_append_update(&result);
        match &result {
            // Already fsynced at write time; stay off the dirty set.
            Ok(()) => {}
            // `write_all` reached the page cache (file barrier or bookkeeping failed)
            // A later idle FlushAndAck must retry the fsync; TurnCompleted drops the ack after the turn's pre-flush, so this is the only retry path
            Err(crate::session::storage::AppendUpdateError::Committed(_)) => {
                self.dirty_files.updates = true;
            }
            // The latch is for buffered chat/update/rewind misses.
            // This path already reports via AppendUpdateDurablyAndAck
            // Latching would make the next FlushAndAck fail after it has already synced later prompt bytes (TurnCompleted drops its ack)
            Err(crate::session::storage::AppendUpdateError::NotCommitted(_)) => {}
        }
        match (&update, &result) {
            (SessionUpdate::Acp(notification), Ok(()))
            | (
                SessionUpdate::Acp(notification),
                Err(crate::session::storage::AppendUpdateError::Committed(_)),
            ) => self.queue_acp_sync((**notification).clone()),
            _ => {}
        }
        result
    }

    /// Flush any pending merged ACP notification to disk and remote sync.
    /// A no-op drain must not clear the disk-full latch.
    async fn flush_pending(&mut self) -> io::Result<()> {
        let result = match self.drain_pending().await {
            Ok(()) => Ok(()),
            // JSONL reached the page cache; `write_update` already dirtied updates so the barrier sync retries fsync
            // Returning Err here would withhold persist_ack after a successful prompt-byte sync (the same contract as chat Committed misses)
            Err(crate::session::storage::AppendUpdateError::Committed(error)) => {
                tracing::warn!(%error, "failed to write pending update");
                Ok(())
            }
            Err(error) => Err(error.into_io_error()),
        };
        if let Err(error) = &result {
            tracing::warn!(%error, "failed to write pending update");
        }
        self.emit(ExternalEffect::Flush);
        result
    }

    /// Flush pending writes and sync the files dirtied since the last successful barrier to stable media; an idle barrier syncs nothing.
    /// First error wins: a NotCommitted drain outranks a failed sync.
    /// A Committed drain is already on the dirty set and does not fail the ack.
    async fn flush_and_sync(&mut self) -> io::Result<()> {
        let flushed = self.flush_pending().await;
        let prior_write = self.take_pending_write_error();
        let synced = self.sync_files_and_clear(self.dirty_files).await;
        flushed.and(prior_write).and(synced)
    }

    /// [`Self::flush_and_sync`] over the full barrier file set: `CopyFile` snapshots the whole session directory regardless of dirtiness.
    /// Does not consume `pending_write_error`: CopyFile is not the durability barrier.
    /// Stealing the latch would let a later FlushAndAck ack after a buffered write never reached disk.
    async fn flush_and_sync_all(&mut self) -> io::Result<()> {
        let flushed = self.flush_pending().await;
        let synced = self
            .sync_files_and_clear(crate::session::storage::SessionFileSet::ALL)
            .await;
        flushed.and(synced)
    }

    async fn sync_files_and_clear(
        &mut self,
        files: crate::session::storage::SessionFileSet,
    ) -> io::Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let synced = self
            .storage
            .sync_session_files_selected(&self.info, files)
            .await;
        match &synced {
            Ok(()) => self.dirty_files = Default::default(),
            Err(e) => tracing::warn!(?e, "Failed to sync session files to disk"),
        }
        synced
    }

    fn emit(&self, effect: ExternalEffect) {
        let _ = self.effects.send(effect);
    }
    fn queue_acp_sync(&self, notification: acp::SessionNotification) {
        self.emit(ExternalEffect::Acp(Box::new(notification)));
    }
}
#[async_trait::async_trait]
impl SessionStorageBackend for LocalJsonlCasStore {
    async fn recover(&mut self) -> io::Result<PersistedDataLight> {
        self.storage.load_session_without_updates(&self.info).await
    }

    async fn commit(&mut self, change: SessionChange) -> io::Result<()> {
        match change {
            SessionChange::Receipt { id, bytes } => {
                self.flush_and_sync().await?;
                let result = self.storage.record_receipt(&self.info, id, bytes).await;
                self.observe_io(&result);
                return result;
            }
            SessionChange::Output {
                reference,
                bytes,
                ticket,
            } => {
                return self
                    .storage
                    .publish_output(
                        &self.info,
                        reference,
                        bytes,
                        Box::new(move || ticket.is_current()),
                    )
                    .await;
            }
            SessionChange::Update(update) => {
                match update {
                    SessionUpdate::Acp(notification) => {
                        // ACP notifications use merging to coalesce consecutive text chunks
                        if let Some(to_write) = self.maybe_merge_notification(&notification) {
                            match self
                                .write_update(&SessionUpdate::Acp(Box::new(to_write.clone())))
                                .await
                            {
                                Ok(())
                                | Err(crate::session::storage::AppendUpdateError::Committed(_)) => {
                                    self.queue_acp_sync(to_write);
                                }
                                Err(error) => tracing::warn!(%error, "failed to write update"),
                            }
                        }
                    }
                    SessionUpdate::Xai(_) => {
                        // xAI notifications are written directly without merging
                        if let Err(error) = self.write_update(&update).await {
                            tracing::warn!(%error, "failed to write update");
                        }
                    }
                }
            }
            SessionChange::Chat(chat_msg) => {
                let result = self
                    .storage
                    .append_chat_message_commit_aware(&self.info, &chat_msg)
                    .await;
                self.observe_append_chat(&result);
                match &result {
                    Ok(()) => self.dirty_files.chat = true,
                    Err(crate::session::storage::AppendChatError::Committed(error)) => {
                        tracing::warn!(
                            %error,
                            "failed to write chat bookkeeping after append"
                        );
                        self.dirty_files.chat = true;
                    }
                    Err(crate::session::storage::AppendChatError::NotCommitted(error)) => {
                        tracing::warn!(%error, "failed to write chat message");
                        self.note_write_failure(error);
                    }
                }
            }
            SessionChange::PublishCompaction { expected, commit } => {
                self.flush_and_sync().await?;
                if !(commit.current)() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                return self
                    .storage
                    .publish_compaction(&self.info, expected, *commit)
                    .await;
            }
            SessionChange::CheckedReplace {
                expected,
                items,
                target,
            } => {
                self.flush_and_sync().await?;
                return self
                    .storage
                    .checked_replace(&self.info, expected, items, target)
                    .await;
            }
            SessionChange::RecordToolIntent(items, fence) => {
                self.flush_and_sync().await?;
                return self.storage.record_attempt(&self.info, items, fence).await;
            }
            SessionChange::ReplaceChatHistory(messages) => {
                tracing::info!(
                    num_messages = messages.len(),
                    "Replacing chat history (compaction)"
                );
                let result = self
                    .storage
                    .replace_chat_history(&self.info, &messages)
                    .await;
                self.observe_io(&result);
                if let Err(e) = result {
                    tracing::warn!(?e, "failed to replace chat history");
                }
            }
            SessionChange::CurrentModel {
                model_id,
                agent,
                reasoning_effort,
                context_window,
            } => {
                if let Err(e) = self
                    .storage
                    .update_current_model_and_agent(
                        &self.info,
                        &model_id,
                        Some(&agent),
                        reasoning_effort,
                        context_window,
                    )
                    .await
                {
                    tracing::warn!(?e, "failed to update current model");
                }
                self.emit(ExternalEffect::Model(model_id.0.to_string()));
            }
            SessionChange::PlanState(state) => {
                // Atomic-rename: durable at write time, never on the dirty set A failed plan write must not latch into `pending_write_error`.
                // Latching here would make the next.
                // FlushAndAck fail after it has already synced those bytes.
                let result = self.storage.write_plan_state(&self.info, &state).await;
                self.observe_io(&result);
                if let Err(e) = result {
                    tracing::warn!(?e, "failed to write plan state");
                }
            }
            SessionChange::PlanModeState(state) => {
                if let Err(e) = self.storage.write_plan_mode_state(&self.info, &state).await {
                    tracing::warn!(?e, "failed to write plan mode state");
                }
            }
            SessionChange::SearchRoute(route) => {
                if self.persisted_search_route != Some(route) {
                    match self.storage.update_search_route(&self.info, route).await {
                        Ok(()) => self.persisted_search_route = Some(route),
                        Err(e) => tracing::warn!(?e, "failed to write search route"),
                    }
                }
            }
            SessionChange::GoalModeState(state) => {
                if let Err(e) = self.storage.write_goal_mode_state(&self.info, &state).await {
                    tracing::warn!(?e, "failed to write goal mode state");
                }
            }
            SessionChange::WorkflowRunState(manifest) => {
                let result = self
                    .storage
                    .write_workflow_run_state(&self.info, &manifest)
                    .await;
                if let Err(error) = &result {
                    tracing::warn!(run_id = %manifest.state.run_id, ?error, "failed to write workflow run state");
                }
                return result;
            }
            SessionChange::DeleteWorkflowRunState(run_id) => {
                if let Err(e) = self
                    .storage
                    .delete_workflow_run_state(&self.info, &run_id)
                    .await
                {
                    tracing::warn!(%run_id, ?e, "failed to delete workflow run state");
                }
            }
            SessionChange::GeneratedTitle(title) => {
                // Auto-generated titles must never overwrite a title the user set via `/rename`
                // `set_generated_title_if_absent` writes only when the session still has no title (checked atomically under the summary lock)
                // A manual rename that raced this generation thus wins, and its title is not clobbered locally or on remotes
                match self
                    .storage
                    .set_generated_title_if_absent(&self.info, title.clone())
                    .await
                {
                    Ok(true) => self.emit(ExternalEffect::Title(title)),
                    Ok(false) => {
                        tracing::debug!(
                            "skipped auto-generated title; session already has a title"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(?e, "failed to persist generated session title");
                    }
                }
            }
            SessionChange::RegenerateTitle(title) => {
                // Overwrites an existing auto title but never a manual `/rename` (enforced atomically under the summary lock)
                match self
                    .storage
                    .regenerate_generated_title(&self.info, title.clone())
                    .await
                {
                    Ok(true) => self.emit(ExternalEffect::Title(title)),
                    Ok(false) => {
                        tracing::debug!("skipped title refresh; session has a manual title");
                    }
                    Err(e) => {
                        tracing::warn!(?e, "failed to persist refreshed session title");
                    }
                }
            }
            SessionChange::LastRecap(recap) => {
                if let Err(e) = self.storage.set_last_recap(&self.info, recap).await {
                    tracing::warn!(?e, "failed to persist session recap");
                }
            }
            SessionChange::LastTurnSummary(summary) => {
                if let Err(e) = self
                    .storage
                    .set_last_turn_summary(&self.info, summary)
                    .await
                {
                    tracing::warn!(?e, "failed to persist last turn summary");
                }
            }
            SessionChange::RewindPoint(point) => {
                let result = self.storage.append_rewind_point(&self.info, &point).await;
                self.observe_io(&result);
                match result {
                    Ok(()) => self.dirty_files.rewind_points = true,
                    Err(e) => {
                        tracing::warn!(?e, "failed to write rewind point");
                        self.note_write_failure(&e);
                    }
                }
            }
            SessionChange::TruncateRewindPoints { from_index } => {
                if let Err(e) = self
                    .storage
                    .truncate_rewind_points_from(&self.info, from_index)
                    .await
                {
                    tracing::warn!(?e, from_index, "failed to truncate rewind points");
                }
            }
            SessionChange::MergeRewindPointsFrom { target_index } => {
                if let Err(e) = self
                    .storage
                    .merge_rewind_points_from(&self.info, target_index)
                    .await
                {
                    tracing::warn!(?e, target_index, "failed to merge rewind points");
                }
            }
            SessionChange::CollectionId(collection_id) => {
                if let Err(e) = self
                    .storage
                    .update_collection_id(&self.info, &collection_id)
                    .await
                {
                    tracing::warn!(?e, "failed to write collection id");
                }
            }
            SessionChange::NextTraceTurn {
                next_trace_turn,
                request_id,
            } => {
                if let Err(e) = self
                    .storage
                    .update_next_trace_turn(&self.info, next_trace_turn, request_id.as_deref())
                    .await
                {
                    tracing::warn!(?e, "failed to write next trace turn");
                }
            }
            SessionChange::Signals(signals) => {
                if let Err(e) = self.storage.write_signals(&self.info, &signals).await {
                    tracing::warn!(?e, "failed to write session signals");
                }
            }
            SessionChange::AnnouncementState(state) => {
                if let Err(e) = self
                    .storage
                    .write_announcement_state(&self.info, &state)
                    .await
                {
                    tracing::warn!(?e, "failed to write announcement state");
                }
            }
            SessionChange::Feedback(entry) => {
                if let Err(e) = self.storage.append_feedback(&self.info, &entry).await {
                    tracing::warn!(?e, "failed to write feedback entry");
                }
            }
            SessionChange::Btw(entry) => {
                if let Err(e) = self.storage.append_btw(&self.info, &entry).await {
                    tracing::warn!(?e, "failed to write btw entry");
                }
            }
            SessionChange::GitHead { commit, branch } => {
                if let Err(e) = self
                    .storage
                    .update_git_head(&self.info, commit, branch)
                    .await
                {
                    tracing::warn!(?e, "failed to persist git HEAD");
                }
            }
            SessionChange::CompactionCheckpoint(checkpoint) => {
                if let Err(e) = self
                    .storage
                    .write_compaction_checkpoint(&self.info, &checkpoint)
                    .await
                {
                    tracing::warn!(?e, "failed to write compaction checkpoint file");
                }
            }
            SessionChange::CompactionRequest(request) => {
                if let Err(e) = self
                    .storage
                    .write_compaction_request(&self.info, &request)
                    .await
                {
                    tracing::warn!(?e, "failed to write compaction request artifact");
                }
            }
            SessionChange::RecapRequest(request) => {
                if let Err(e) = self.storage.write_recap_request(&self.info, &request).await {
                    tracing::warn!(?e, "failed to write recap request artifact");
                }
            }
            SessionChange::CompactionSegment(segment) => {
                if let Err(e) = self
                    .storage
                    .write_compaction_segment(&self.info, &segment)
                    .await
                {
                    tracing::warn!(?e, "failed to write compaction segment");
                }
            }

            SessionChange::CloseMemoryExport => {
                let dir = self.session_dir();
                return tokio::task::spawn_blocking(move || persist_memory_export_closure(&dir))
                    .await
                    .map_err(io::Error::other)?;
            }
            SessionChange::WakeStart(start, abort) => {
                self.storage
                    .update_wake_start(&self.info, start, abort)
                    .await?;
                return self.flush_and_sync().await;
            }
            SessionChange::WakeAbort(prior) => {
                self.storage.restore_wake_summary(&self.info, prior).await?;
                return self.flush_and_sync().await;
            }
            SessionChange::Usage(file) => return self.storage.write_usage(&self.info, &file).await,
            SessionChange::DeleteGoalModeState => {
                return self.storage.delete_goal_mode_state(&self.info).await;
            }
            SessionChange::ProbeWritable => {
                let result = self.probe_writable().await;
                self.observe_io(&result);
                return result;
            }
        }
        Ok(())
    }

    async fn append_durably(&mut self, update: SessionUpdate) -> Result<(), AppendUpdateError> {
        self.handle_durable_append(update).await
    }

    async fn append_cwd(
        &mut self,
        item: ConversationItem,
    ) -> Result<StrictAppendAck, StrictAppendError> {
        self.storage
            .append_cwd_switch_commit_aware(&self.info, &item)
            .await
            .map_err(|error| match error {
                crate::session::storage::AppendCwdSwitchError::NotCommitted(error) => {
                    xai_chat_state::StrictAppendError::NotCommitted(error)
                }
                crate::session::storage::AppendCwdSwitchError::Committed {
                    acknowledgement,
                    source,
                } => xai_chat_state::StrictAppendError::Committed {
                    acknowledgement,
                    source,
                },
            })
    }

    async fn stamp(&mut self, identity: SessionIdentity) -> io::Result<SessionIdentity> {
        #[cfg(test)]
        {
            STAMPS_SERVED.set(STAMPS_SERVED.get() + 1);
            if FAIL_NEXT_STAMP.replace(false) {
                return Err(io::Error::other("injected stamp failure"));
            }
        }
        let result = self
            .storage
            .stamp_session_identity(&self.info, identity)
            .await;
        self.observe_io(&result);
        if let Ok(identity) = &result {
            self.emit(ExternalEffect::SetRemoteAgentId(identity.agent_id.clone()));
        }
        result
    }

    async fn usage(&mut self) -> io::Result<Option<SessionUsageFile>> {
        self.storage.read_usage(&self.info).await
    }

    async fn barrier(&mut self, kind: Barrier) -> io::Result<()> {
        match kind {
            Barrier::Drain => self.flush_pending().await,
            Barrier::SyncDirty => self.flush_and_sync().await,
            Barrier::SyncAllForExport => self.flush_and_sync_all().await,
        }
    }

    async fn backfill(&mut self) -> io::Result<Backfill> {
        let persisted = self.storage.load_session(&self.info).await?;

        Ok((persisted.summary, persisted.updates))
    }

    async fn close(&mut self) -> io::Result<()> {
        let result = self.flush_pending().await;
        let close = self.storage.close_writer(&self.info).await;
        result.and(close)
    }
    async fn pin(&mut self) -> io::Result<SessionTranscriptReader> {
        self.flush_and_sync().await?;
        self.storage.sync_and_pin(&self.info).await
    }
    async fn snapshot(&mut self) -> anyhow::Result<SessionStateCopy> {
        let view = self.storage.sync_and_pin(&self.info).await?;
        let dir = self.session_dir();
        let files = tokio::task::spawn_blocking(move || {
            let mut files = collect_session_files(&dir, &view);
            collect_mcp_stderr_logs(&mut files);
            files
        })
        .await?;
        Ok(SessionStateCopy { files })
    }
    async fn step_op(&mut self, op: StepStoreOp) {
        match op {
            StepStoreOp::PutBlob { bytes, reply } => {
                let res = self.storage.put_cas_blob(&self.info, bytes).await;
                self.observe_io(&res);
                let _ = reply.send(res);
            }
            StepStoreOp::GetBlob { hash, reply } => {
                let res = self.storage.get_cas_blob(&self.info, hash).await;
                let _ = reply.send(res);
            }
            StepStoreOp::ResolvePayload { payload, reply } => {
                let res = self.storage.resolve_step_payload(&self.info, payload).await;
                let _ = reply.send(res);
            }
            StepStoreOp::AppendFrame {
                class,
                entry,
                max_crash_restarts,
                reply,
            } => {
                if let Err(err) = self.flush_and_sync().await {
                    let _ = reply.send(Err(err));
                    return;
                }
                let res = self
                    .storage
                    .append_step_frame(&self.info, class, *entry, max_crash_restarts)
                    .await;
                self.observe_io(&res);
                let _ = reply.send(res);
            }
            StepStoreOp::ReadState { reply } => {
                let res = self.storage.step_fold_state(&self.info).await;
                let _ = reply.send(res);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    fn projected_text(path: impl AsRef<Path>) -> io::Result<String> {
        String::from_utf8(projected(path)?).map_err(io::Error::other)
    }
    fn projected(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let path = path.as_ref();
        let reader = SessionTranscriptReader::open(path.parent().unwrap())?;
        Ok(reader
            .bytes(path.file_name().unwrap().to_str().unwrap())
            .ok_or(io::ErrorKind::NotFound)?
            .to_vec())
    }

    fn start_store(
        info: Info,
        storage: Arc<dyn StorageAdapter>,
        remote_sync: Option<RemoteSync>,
    ) -> PersistenceHandle {
        let (handle, rx, persistence_tx, disk_full_tx) = actor_channel();
        let summary = crate::session::summary::SummaryGenerator::new_disabled(
            crate::session::summary::SummaryConfig {
                sampling_client: deps().sampling_client,
                model: String::new(),
                persistence_tx,
            },
        );
        let mut input = SessionPersistence::local(info, storage, rx, disk_full_tx, summary);
        input.remote_sync = remote_sync;
        tokio::spawn(input.run());
        handle
    }

    fn user(text: &str) -> ConversationItem {
        ConversationItem::user(text.to_owned())
    }

    async fn attach(
        handle: &PersistenceHandle,
        conversation: Vec<ConversationItem>,
    ) -> io::Result<ChatStateHandle> {
        handle
            .attach_chat(
                conversation,
                SamplingConfig {
                    model: "test-model".into(),
                    context_window: std::num::NonZeroU64::new(128_000).unwrap(),
                    ..Default::default()
                },
                PruningConfig::default(),
                mpsc::unbounded_channel().0,
            )
            .await
    }

    async fn attach_for_test(handle: &PersistenceHandle) -> ChatStateHandle {
        attach(handle, vec![]).await.unwrap()
    }

    pub(crate) async fn test_store() -> (
        tempfile::TempDir,
        PersistenceHandle,
        ChatStateHandle,
        PathBuf,
    ) {
        let store = IoStore::open("parity", false).await;
        let dir = store.dir.path().to_owned();
        (store.dir, store.handle, store.chat, dir)
    }

    pub(crate) async fn reopen_test_store(dir: &Path) -> PersistenceHandle {
        let info = Info {
            id: acp::SessionId::new("parity".to_owned()),
            cwd: dir.to_string_lossy().into_owned(),
        };
        let storage = JsonlStorageAdapter::with_probes(
            dir.to_owned(),
            |_| Ok(()),
            |_| Ok(()),
        );
        start_store(info, Arc::new(storage), None)
    }

    async fn sync(handle: &PersistenceHandle) -> io::Result<()> {
        let (respond_to, reply) = oneshot::channel();
        handle
            .tx
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .map_err(|_| closed())?;
        reply.await.map_err(|_| closed())?
    }

    fn deps() -> SessionDeps {
        SessionDeps {
            sampling_client: OaiCompatClient::new(xai_grok_sampler::SamplerConfig::default())
                .unwrap(),
            storage_mode: StorageMode::Local,
            auth_manager: None,
            relay_sync: None,
            gateway: None,
            session_summary_model: String::new(),
            registry_title_sync: None,
            search_index: crate::session::storage::search::SharedSearchIndex::never_indexed(),
            session_kind: None,
        }
    }

    use crate::session::storage::{SessionFileSet, jsonl::AppendDurability};
    use tokio::sync::oneshot::{self, error::TryRecvError};

    const CHAT_ONLY: SessionFileSet = SessionFileSet {
        chat: true,
        updates: false,
        rewind_points: false,
        summary: false,
        plan: false,
    };
    const UPDATES_ONLY: SessionFileSet = SessionFileSet {
        chat: false,
        updates: true,
        ..CHAT_ONLY
    };

    #[derive(Default)]
    struct IoProbe {
        appends: Vec<AppendDurability>,
        syncs: Vec<SessionFileSet>,
        append_errors: std::collections::VecDeque<io::ErrorKind>,
        file_error: Option<io::Error>,
        sync_error: Option<io::Error>,
        pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    }

    struct IoStore {
        dir: tempfile::TempDir,
        info: Info,
        handle: PersistenceHandle,
        chat: xai_chat_state::ChatStateHandle,
        remote: mpsc::UnboundedReceiver<acp::SessionNotification>,
        probe: Arc<std::sync::Mutex<IoProbe>>,
    }

    async fn io_timeout<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), future)
            .await
            .expect("store did not make progress")
    }

    impl IoStore {
        async fn open(id: &str, observe_remote: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let info = Info {
                id: acp::SessionId::new(id.to_owned()),
                cwd: dir.path().to_string_lossy().into_owned(),
            };
            let probe = Arc::new(std::sync::Mutex::new(IoProbe::default()));
            let append = probe.clone();
            let barrier = probe.clone();
            let file = probe.clone();
            let storage = JsonlStorageAdapter::with_probes(
                dir.path().to_owned(),
                move |durability| {
                    let mut p = append.lock().unwrap();
                    p.appends.push(durability);
                    p.append_errors
                        .pop_front()
                        .map_or(Ok(()), |kind| Err(kind.into()))
                },
                move |files| {
                    let mut p = barrier.lock().unwrap();
                    p.syncs.push(files);
                    let result = p.sync_error.take().map_or(Ok(()), Err);
                    let pause = p.pause.take();
                    drop(p);
                    if let Some((entered, release)) = pause {
                        let _ = entered.send(());
                        let _ = release.blocking_recv();
                    }
                    result
                },
            )
            .with_file_sync_probe(move || {
                file.lock().unwrap().file_error.take().map_or(Ok(()), Err)
            });
            storage
                .init_session(&info, default_model_id())
                .await
                .unwrap();
            let (observer, remote) = RemoteSync::test_observer();
            let handle = start_store(
                info.clone(),
                Arc::new(storage),
                observe_remote.then_some(observer),
            );
            let chat = io_timeout(attach_for_test(&handle)).await;
            Self {
                dir,
                info,
                handle,
                chat,
                remote,
                probe,
            }
        }

        fn probe(&self) -> std::sync::MutexGuard<'_, IoProbe> {
            self.probe.lock().unwrap()
        }

        fn pause_sync(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered, reached) = oneshot::channel();
            let (release, wait) = oneshot::channel();
            self.probe().pause = Some((entered, wait));
            (reached, release)
        }

        async fn sync(&self) -> io::Result<()> {
            io_timeout(sync(&self.handle)).await
        }

        fn request_sync(&self) -> oneshot::Receiver<io::Result<()>> {
            let (respond_to, response) = oneshot::channel();
            self.send(PersistenceMsg::FlushAndAck { respond_to });
            response
        }

        async fn accept(&self, text: &str) {
            io_timeout(self.chat.push_user_message_and_ack(user(text)))
                .await
                .unwrap();
        }

        fn send(&self, msg: PersistenceMsg) {
            self.handle.tx.send(msg).unwrap();
        }

        fn acp(&self, event: &str, update: acp::SessionUpdate) -> SessionUpdate {
            let mut meta = acp::Meta::new();
            meta.insert("eventId".into(), event.into());
            SessionUpdate::Acp(Box::new(
                acp::SessionNotification::new(self.info.id.clone(), update).meta(Some(meta)),
            ))
        }

        fn message(&self, text: &str) -> SessionUpdate {
            self.acp(text, acp::SessionUpdate::AgentMessageChunk(io_text(text)))
        }

        fn xai(&self, event: &str, update: XaiSessionUpdate) -> SessionUpdate {
            SessionUpdate::Xai(Box::new(XaiSessionNotification {
                session_id: self.info.id.clone(),
                update,
                meta: Some(serde_json::json!({"eventId": event})),
            }))
        }

        fn terminal(&self, reason: &str) -> SessionUpdate {
            self.xai(
                reason,
                XaiSessionUpdate::TurnCompleted {
                    prompt_id: "prompt".into(),
                    stop_reason: reason.into(),
                    agent_result: None,
                    error_kind: None,
                    usage: None,
                    elapsed_ms: None,
                },
            )
        }

        fn drop_terminal_waiter(&self, reason: &str) {
            let (respond_to, _) = oneshot::channel();
            self.send(PersistenceMsg::AppendUpdateDurablyAndAck {
                update: self.terminal(reason),
                respond_to,
            });
        }

        fn break_bookkeeping(&self) {
            // A rebuildable cache cannot veto the transaction.
            let summary = self.dir.path().join("summary.json");
            std::fs::write(summary, b"stale").unwrap();
        }

        async fn assert_updates(mut self, expected: &[SessionUpdate]) {
            drop(self.chat);
            drop(self.handle);
            let bytes = projected_text(self.dir.path().join("updates.jsonl")).unwrap();
            assert!(bytes.ends_with('\n'));
            assert_eq!(bytes.lines().count(), expected.len());
            for (line, update) in bytes.lines().zip(expected) {
                let mut record: serde_json::Value = serde_json::from_str(line).unwrap();
                let timestamp = record.as_object_mut().unwrap().remove("timestamp").unwrap();
                assert!(timestamp.is_u64());
                assert_eq!(record, serde_json::json!(update));
                if let SessionUpdate::Acp(notification) = update {
                    let delivered = io_timeout(self.remote.recv()).await.unwrap();
                    assert_eq!(
                        serde_json::json!(delivered),
                        serde_json::json!(notification)
                    );
                }
            }
            assert!(io_timeout(self.remote.recv()).await.is_none());
        }
    }

    fn io_text(text: &str) -> acp::ContentChunk {
        acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(text)))
    }

    #[tokio::test]
    async fn accept_then_sync() {
        let store = IoStore::open("accept-then-sync", false).await;
        let path = store.dir.path().join("chat_history.jsonl");

        let batch = vec![
            ConversationItem::system_reminder("hook context"),
            user("prompt"),
        ];
        let chat = store.chat.clone();
        io_timeout(chat.push_user_messages_batch_and_ack(batch.clone()))
            .await
            .unwrap();
        io_timeout(store.chat.push_user_messages_batch_and_ack(Vec::new()))
            .await
            .unwrap();
        let applied = io_timeout(store.chat.get_conversation()).await;
        assert_eq!(serde_json::json!(applied), serde_json::json!(batch));
        assert!(!path.exists());

        let (reached, release) = store.pause_sync();
        let mut ack = store.request_sync();
        assert!(matches!(ack.try_recv(), Err(TryRecvError::Empty)));

        io_timeout(reached).await.unwrap();
        let before_sync = projected_text(&path).unwrap();
        let expected: String = batch
            .iter()
            .map(|item| format!("{}\n", serde_json::to_string(item).unwrap()))
            .collect();
        assert_eq!(before_sync, expected);
        assert!(matches!(ack.try_recv(), Err(TryRecvError::Empty)));
        release.send(()).unwrap();
        io_timeout(ack).await.unwrap().unwrap();
        assert_eq!(store.probe().syncs, [CHAT_ONLY]);

        store.send(PersistenceMsg::Retire(Retire(())));
        io_timeout(store.handle.tx.closed()).await;
        assert!(chat.try_push_user_messages_batch(batch.clone()).is_err());
        assert_eq!(chat.push_user_messages_batch_and_ack(batch).await, None);
        assert_eq!(
            chat.push_user_messages_batch_and_ack(Vec::new()).await,
            None
        );
        assert_eq!(projected_text(&path).unwrap(), before_sync);
    }

    #[tokio::test]
    async fn pending_acp_order() {
        use acp::SessionUpdate::{AgentMessageChunk, AgentThoughtChunk};
        let store = IoStore::open("pending-acp-order", true).await;
        store.accept("prompt").await;
        let thought = store.acp("thought", AgentThoughtChunk(io_text("one")));
        let mut meta = acp::Meta::new();
        meta.insert("boundary".into(), true.into());
        let boundary = store.acp(
            "boundary",
            AgentThoughtChunk(io_text("two").meta(Some(meta))),
        );
        let direct = store.xai("direct", XaiSessionUpdate::PlanExecuting);
        for update in [
            store.acp("first", AgentMessageChunk(io_text("hé"))),
            store.acp("second", AgentMessageChunk(io_text("llo"))),
            store.acp("empty", AgentMessageChunk(io_text(""))),
            thought.clone(),
            boundary.clone(),
            direct.clone(),
        ] {
            store.send(PersistenceMsg::Update(update));
        }
        store.drop_terminal_waiter("end_turn");
        store.sync().await.unwrap();
        let expected = [
            store.acp("second", AgentMessageChunk(io_text("héllo"))),
            thought,
            direct,
            boundary,
            store.terminal("end_turn"),
        ];
        let reopened = JsonlStorageAdapter::with_explicit_session_dir(store.dir.path().to_owned())
            .load_session(&store.info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::json!(reopened.updates),
            serde_json::json!(expected)
        );
        store.assert_updates(&expected).await;
    }

    #[tokio::test]
    async fn buffered_failure_and_retry() {
        use io::ErrorKind::{PermissionDenied, TimedOut};
        let store = IoStore::open("buffered-retry", true).await;
        let dir = store.dir.path();
        let chat = dir.join("chat_history.jsonl");
        let rewind = dir.join("rewind_points.jsonl");
        for path in [&chat, &rewind] {
            let lease = dir.join("lease");
            std::fs::rename(&lease, dir.join("parked-lease")).unwrap();
            if path == &chat {
                store.accept("missed").await;
            } else {
                store.send(PersistenceMsg::RewindPoint(RewindPoint::new(0)));
            }
            assert!(store.sync().await.is_err());
            store.sync().await.unwrap();
            std::fs::rename(dir.join("parked-lease"), lease).unwrap();
        }
        assert!(store.probe().syncs.is_empty());
        assert_eq!(
            store
                .chat
                .get_conversation()
                .await
                .first()
                .unwrap()
                .text_content(),
            "missed"
        );

        store.probe().append_errors.push_back(PermissionDenied);
        store.send(PersistenceMsg::Update(
            store.xai("missed", XaiSessionUpdate::PlanExecuting),
        ));
        let (one_shot, copied) = oneshot::channel();
        store.send(PersistenceMsg::CopyFile { one_shot });
        io_timeout(copied).await.unwrap().unwrap();
        assert_eq!(store.sync().await.unwrap_err().kind(), PermissionDenied);
        std::fs::create_dir(dir.join("plan.json")).unwrap();
        store.send(PersistenceMsg::PlanState(TodoState::default()));
        store.sync().await.unwrap();
        std::fs::remove_dir(dir.join("plan.json")).unwrap();
        assert_eq!(store.probe().syncs, [SessionFileSet::ALL]);

        store.break_bookkeeping();
        store.probe().sync_error = Some(TimedOut.into());
        store.accept("landed").await;
        store.send(PersistenceMsg::RewindPoint(RewindPoint::new(1)));
        let landed = store.message("landed");
        store.send(PersistenceMsg::Update(landed.clone()));
        assert_eq!(store.sync().await.unwrap_err().kind(), TimedOut);
        store.sync().await.unwrap();
        store.sync().await.unwrap();
        let dirty = SessionFileSet {
            chat: true,
            updates: true,
            rewind_points: true,
            ..Default::default()
        };
        assert_eq!(store.probe().syncs, [SessionFileSet::ALL, dirty, dirty]);
        assert_eq!(
            projected_text(chat).unwrap(),
            format!("{}\n", serde_json::to_string(&user("landed")).unwrap())
        );
        assert_eq!(projected_text(rewind).unwrap().lines().count(), 1);
        store.assert_updates(&[landed]).await;
    }

    #[tokio::test]
    async fn pending_drain_errors() {
        use AppendDurability::{Buffered, Durable};
        use io::ErrorKind::{InvalidData, PermissionDenied, TimedOut, WouldBlock};

        let store = IoStore::open("pending-drain", true).await;
        let mut expected = Vec::new();
        for (text, barrier_error) in [
            ("single", None),
            ("older miss", Some(InvalidData)),
            ("both", Some(WouldBlock)),
        ] {
            if barrier_error.is_some() {
                store.probe().append_errors.push_back(InvalidData);
                store.send(PersistenceMsg::Update(
                    store.xai("prior", XaiSessionUpdate::PlanExecuting),
                ));
            }
            let pending = store.message(text);
            store.send(PersistenceMsg::Update(pending.clone()));
            store.probe().append_errors.push_back(PermissionDenied);
            assert!(matches!(
                store.handle.append_update_durably(store.terminal("skipped")).await,
                Err(DurableAppendError::NotCommitted(error)) if error.kind() == PermissionDenied
            ));
            assert!(store.probe().appends.iter().all(|d| matches!(d, Buffered)));
            expected.push(pending);
            if let Some(expected) = barrier_error {
                store.accept(text).await;
                store.probe().sync_error = Some(TimedOut.into());
                if expected == WouldBlock {
                    store.probe().append_errors.push_back(WouldBlock);
                }
                assert_eq!(store.sync().await.unwrap_err().kind(), expected);
            }
            store.sync().await.unwrap();
        }
        let both = SessionFileSet {
            updates: true,
            ..CHAT_ONLY
        };

        store.probe().file_error = Some(io::ErrorKind::TimedOut.into());
        let pending = store.message("committed pending");
        let terminal = store.message("committed durable");
        store.send(PersistenceMsg::Update(pending.clone()));
        assert!(matches!(
            store.handle.append_update_durably(terminal.clone()).await,
            Err(DurableAppendError::Committed(_))
        ));
        store.sync().await.unwrap();
        store.sync().await.unwrap();
        assert!(matches!(
            store.probe().appends.as_slice(),
            [.., Buffered, Durable]
        ));
        assert_eq!(
            store.probe().syncs,
            [UPDATES_ONLY, both, both, CHAT_ONLY, both, UPDATES_ONLY]
        );
        expected.extend([pending, terminal]);
        store.assert_updates(&expected).await;
    }

    #[tokio::test]
    async fn durable_reply_loss() {
        use io::ErrorKind::{BrokenPipe, PermissionDenied, TimedOut, Unsupported};
        let store = IoStore::open("durable-reply", true).await;
        let update = store.message("durable");
        assert!(matches!(
            PersistenceHandle::noop().append_update_durably(update.clone()).await,
            Err(DurableAppendError::NotCommitted(e)) if e.kind() == Unsupported
        ));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = PersistenceHandle::from_sender_for_test(tx);
        let (result, ()) = io_timeout(async {
            tokio::join!(handle.append_update_durably(update.clone()), async {
                let Some(PersistenceMsg::AppendUpdateDurablyAndAck { respond_to, .. }) =
                    rx.recv().await
                else {
                    panic!("expected durable update")
                };
                drop(respond_to);
            })
        })
        .await;
        assert!(
            matches!(result, Err(DurableAppendError::AcknowledgementLost(e)) if e.kind() == BrokenPipe)
        );
        drop(rx);
        assert!(matches!(
            handle.append_update_durably(update.clone()).await,
            Err(DurableAppendError::NotCommitted(e)) if e.kind() == BrokenPipe
        ));

        store.probe().append_errors.push_back(PermissionDenied);
        assert!(matches!(
            store.handle.append_update_durably(update.clone()).await,
            Err(DurableAppendError::NotCommitted(e)) if e.kind() == PermissionDenied
        ));
        store.accept("next prompt").await;
        store.sync().await.unwrap();
        store.probe().file_error = Some(TimedOut.into());
        assert!(matches!(
            store.handle.append_update_durably(update.clone()).await,
            Err(DurableAppendError::Committed(e)) if e.kind() == TimedOut
        ));
        store.sync().await.unwrap();
        store.drop_terminal_waiter("end_turn");
        store.sync().await.unwrap();
        assert_eq!(store.probe().syncs, [CHAT_ONLY, UPDATES_ONLY]);
        let terminal = store.terminal("end_turn");
        store.assert_updates(&[update, terminal]).await;
    }

    #[tokio::test]
    async fn disk_full_and_memory() {
        use crate::session::memory::transcript_reader::{
            JsonlTranscriptReader, SessionTranscriptReader, TranscriptRead, TranscriptReadError,
        };
        use io::ErrorKind::StorageFull;
        let store = IoStore::open("disk-full", true).await;
        let mut full = store.handle.subscribe_disk_full();
        for reason in ["end_turn", "cancelled"] {
            store.probe().append_errors.push_back(StorageFull);
            let update = store.xai("progress", XaiSessionUpdate::PlanExecuting);
            store.send(PersistenceMsg::Update(update));
            assert_eq!(store.sync().await.unwrap_err().kind(), StorageFull);
            assert!(*full.borrow_and_update());
            store.sync().await.unwrap();
            assert!(store.handle.is_disk_full());
            let (respond_to, result) = oneshot::channel();
            store.send(PersistenceMsg::ProbeWritable { respond_to });
            io_timeout(result).await.unwrap().unwrap();
            assert!(!*full.borrow_and_update());
            store.drop_terminal_waiter(reason);
            store.sync().await.unwrap();
        }

        for (index, text) in [(2, "old"), (9, "selected"), (18, "later")] {
            let mut item = user(text);
            item.set_prompt_index(index);
            store.chat.push_user_message(item);
            store
                .chat
                .push_assistant_response(ConversationItem::assistant(format!("{text} answer")));
        }
        let head = store.chat.capture_turn_snapshot().await.unwrap().head;
        let mut read = TranscriptRead {
            session_id: store.info.id.to_string(),
            session_dir: store.dir.path().to_owned(),
            head,
            source_prompt_index: 9,
            max_bytes: 4096,
            max_items: 16,
            cancel: tokio_util::sync::CancellationToken::new(),
        };

        let (reached, release) = store.pause_sync();
        store.probe().sync_error = Some(StorageFull.into());
        let mut barrier = store.request_sync();
        io_timeout(reached).await.unwrap();
        assert!(matches!(barrier.try_recv(), Err(TryRecvError::Empty)));
        read.cancel.cancel();
        drop(barrier);
        release.send(()).unwrap();
        assert!(matches!(
            JsonlTranscriptReader.read_turn(&read),
            Err(TranscriptReadError::Cancelled)
        ));

        store.sync().await.unwrap();
        assert_eq!(store.probe().syncs, [CHAT_ONLY, CHAT_ONLY]);
        read.cancel = tokio_util::sync::CancellationToken::new();
        let turn = JsonlTranscriptReader.read_turn(&read).unwrap();
        assert_eq!(
            turn.iter()
                .map(ConversationItem::text_content)
                .collect::<Vec<_>>(),
            ["selected", "selected answer"]
        );
        read.source_prompt_index = 1;
        assert!(matches!(
            JsonlTranscriptReader.read_turn(&read),
            Err(TranscriptReadError::MissingSource(1))
        ));
        let terminals = [store.terminal("end_turn"), store.terminal("cancelled")];
        store.assert_updates(&terminals).await;
    }

    fn chat_bytes(items: &[ConversationItem]) -> Vec<u8> {
        crate::session::storage::to_jsonl_bytes(items).unwrap()
    }

    async fn assert_chat_image(
        chat: &xai_chat_state::ChatStateHandle,
        dir: &std::path::Path,
        expected: &[ConversationItem],
    ) {
        let expected = chat_bytes(expected);
        assert_eq!(chat_bytes(&chat.get_conversation().await), expected);
        assert_eq!(projected(dir.join("chat_history.jsonl")).unwrap(), expected);
    }

    #[tokio::test]
    async fn cwd_generation_retry() {
        use std::{fs, num::NonZeroU64};
        use xai_chat_state::{
            StrictAppendAck::{AlreadyPresent, Appended},
            StrictAppendError::NotCommitted,
        };

        let (_root, handle, chat, dir) = test_store().await;
        let append = |text: &str, generation| {
            chat.append_working_directory_switch_and_ack(
                text.to_owned(),
                NonZeroU64::new(generation).unwrap(),
            )
        };
        chat.push_user_message(user("start"));
        chat.push_user_message(ConversationItem::length_continue_reminder("continue"));
        assert!(matches!(append("first", 1).await, Ok(Appended)));
        assert!(
            matches!(append("duplicate", 1).await, Ok(AlreadyPresent(item)) if item.text_content() == "first")
        );
        let mut expected = vec![
            user("start"),
            ConversationItem::working_directory_switch("first", 1),
        ];
        assert_chat_image(&chat, &dir, &expected).await;

        let summary = dir.join("summary.json");
        let saved = fs::read(&summary).unwrap();
        fs::write(&summary, b"invalid").unwrap();
        assert!(matches!(append("second", 2).await, Ok(Appended)));
        expected.push(ConversationItem::working_directory_switch("second", 2));
        assert_chat_image(&chat, &dir, &expected).await;
        let mut stale = chat.snapshot().await.unwrap();
        *stale.conversation.last_mut().unwrap() =
            ConversationItem::working_directory_switch("stale", 2);
        chat.restore_snapshot(stale);
        assert!(
            matches!(append("retry", 2).await, Ok(AlreadyPresent(item)) if item.text_content() == "second")
        );
        assert_chat_image(&chat, &dir, &expected).await;
        fs::write(&summary, saved).unwrap();
        assert!(
            matches!(append("retry again", 2).await, Ok(AlreadyPresent(item)) if item.text_content() == "second")
        );

        let path = dir.join("lease");
        let parked = dir.join("parked");
        fs::rename(&path, &parked).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(append("failed", 3).await, Err(NotCommitted(_))));
        fs::remove_dir(&path).unwrap();
        fs::rename(&parked, &path).unwrap();
        assert_chat_image(&chat, &dir, &expected).await;
        assert!(matches!(append("third", 3).await, Ok(Appended)));
        expected.push(ConversationItem::working_directory_switch("third", 3));

        let mut abandoned = Box::pin(append("fourth", 4));
        assert!(futures::poll!(&mut abandoned).is_pending());
        drop(abandoned);
        assert!(
            matches!(append("after cancellation", 4).await, Ok(AlreadyPresent(item)) if item.text_content() == "fourth")
        );
        expected.push(ConversationItem::working_directory_switch("fourth", 4));
        sync(&handle).await.unwrap();
        assert_chat_image(&chat, &dir, &expected).await;
        let reader =
            crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
        assert_eq!(
            chat_bytes(&reader.load_chat_history_from_dir(&dir).unwrap()),
            chat_bytes(&expected)
        );
    }

    fn lookup_call(id: &str) -> xai_grok_sampling_types::ToolCall {
        xai_grok_sampling_types::ToolCall {
            id: id.into(),
            namespace: None,
            name: "alpha__lookup".into(),
            arguments: "{}".into(),
        }
    }

    async fn capture_waiting_client(
        chat: &xai_chat_state::ChatStateHandle,
    ) -> [ConversationItem; 2] {
        use serde_json::json;
        use xai_grok_sampling_types::tool_search::ToolSearchItem;

        let blocks = [
            json!({"type":"server_tool_use","id":"search","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
            json!({"type":"tool_use","id":"call","name":"alpha__lookup","input":{}}),
        ];
        let items = [
            ConversationItem::Discovery {
                item: ToolSearchItem::from_wire(blocks.first().unwrap().clone()).unwrap(),
            },
            ConversationItem::assistant_tool_calls(vec![lookup_call("call")]),
        ];
        for item in &items {
            chat.push_model_output(item.clone());
        }
        items
    }

    #[tokio::test]
    async fn tool_result_stop_between_dequeue_and_writer_admission_preserves_pending_call() {
        use crate::session::compaction_config::{CompactCancelGate, StopTicket};
        #[derive(Debug)]
        struct ObservedTicket(StopTicket, Arc<tokio::sync::Notify>);
        impl xai_chat_state::persistence::ToolResultFence for ObservedTicket {
            fn is_current(&self) -> bool {
                let current = self.0.is_current();
                self.1.notify_one();
                current
            }
        }
        let (_root, handle, chat, dir) = test_store().await;
        let gate = CompactCancelGate::default();
        let head = chat.capture_turn_snapshot().await.unwrap().head;
        let mut expected = vec![ConversationItem::assistant_tool_calls(vec![lookup_call(
            "call",
        )])];
        chat.push_attempt_response(expected.clone(), false, head, Default::default())
            .await
            .unwrap();
        let position = xai_chat_state::commands::ToolCallPosition {
            branch: head.branch,
            entry: head.item_count,
            ordinal: 0,
        };
        let release = hold_writer(&handle).await;
        let checked = Arc::new(tokio::sync::Notify::new());
        let fence = ObservedTicket(gate.ticket(), checked.clone());
        let actor = chat.clone();
        let response = tokio::spawn(async move {
            actor
                .accept_tool_result(
                    ConversationItem::tool_result("call", "late"),
                    position,
                    Box::new(fence),
                )
                .await
        });
        checked.notified().await;
        gate.request_cancel();
        release.send(()).unwrap();
        assert!(!response.await.unwrap().unwrap());
        assert_chat_image(&chat, &dir, &expected).await;
        let answer = ConversationItem::tool_result("call", "accepted");
        assert!(
            chat.accept_tool_result(answer.clone(), position, Box::new(gate.ticket()))
                .await
                .unwrap()
        );
        gate.request_cancel();
        expected.push(answer);
        assert_chat_image(&chat, &dir, &expected).await;
    }

    #[tokio::test]
    async fn guarded_rewrite_truth() {
        let (_root, handle, chat, dir) = test_store().await;
        let first = vec![user("base")];
        assert!(chat.replace_conversation_guarded_acked(first.clone()).await);
        let (respond_to, response) = oneshot::channel();
        handle
            .tx
            .send(PersistenceMsg::PersistHistoryRewriteAndAck {
                expected: xai_chat_state::CompactionSnapshot::of(&[]),
                items: vec![user("stale")],
                respond_to,
            })
            .unwrap();
        assert!(response.await.unwrap().is_err());
        assert_chat_image(&chat, &dir, &first).await;
    }

    #[tokio::test(start_paused = true)]
    async fn compaction_and_spill_stopped_behind_writer_do_not_publish_after_grace() {
        use crate::session::compaction_config::CompactCancelGate;
        use xai_chat_state::persistence::{CompactionChange, CompactionCommit};
        use xai_chat_state::{CompactionInstall, CompactionSnapshot};
        use xai_grok_sampling_types::HistoryProjector;

        let (_root, handle, chat, dir) = test_store().await;
        let original = vec![user("request"), ConversationItem::assistant("accepted")];
        assert!(
            chat.replace_conversation_guarded_acked(original.clone())
                .await
        );
        let head = chat.capture_turn_snapshot().await.unwrap().head;
        let release = hold_writer(&handle).await;
        let control = CompactCancelGate::default();
        let worker = control.worker();
        let ticket = control.ticket();
        let checked = Arc::new(tokio::sync::Notify::new());
        let arrival = checked.clone();
        let mut items = original.clone();
        HistoryProjector::prefix_rewritten(&mut items, 1);
        let overlay = xai_grok_session_kernel::compaction::shake(0, 2).unwrap();
        let candidate = CompactionCommit {
            operation_id: "shake:delayed".into(),
            current: Box::new(move || {
                arrival.notify_one();
                ticket.is_current()
            }),
            items,
            change: CompactionChange::Shake(overlay),
        };
        let snapshot = CompactionSnapshot::of(&original);
        let actor = chat.clone();
        let pending =
            tokio::spawn(async move { actor.publish_compaction(head, snapshot, candidate).await });
        checked.notified().await;
        let mut output = Box::pin(publish_spill(
            &handle.tx,
            vec![b'c'; 20000],
            control.ticket(),
        ));
        assert!(futures::poll!(&mut output).is_pending());
        let drain = control.request_cancel();
        let mut settled = Box::pin(drain.wait());
        tokio::time::advance(std::time::Duration::from_millis(4999)).await;
        assert!(futures::poll!(&mut settled).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert!(futures::poll!(&mut settled).is_ready());
        release.send(()).unwrap();
        assert_eq!(pending.await.unwrap(), CompactionInstall::NotAcked);
        assert!(output.await.is_err());
        assert_chat_image(&chat, &dir, &original).await;
        assert_eq!(chat.capture_turn_snapshot().await.unwrap().head, head);
        assert_eq!(chat.get_last_compaction_prompt_index().await, None);
        drop(worker);
    }

    #[tokio::test]
    async fn compaction_race() {
        use xai_chat_state::{CompactionInstall, CompactionSnapshot};

        let (_root, handle, chat, dir) = test_store().await;
        let inherited = ConversationItem::system("inherited");
        let source = vec![inherited.clone(), user("old")];
        assert!(
            chat.replace_conversation_guarded_acked(source.clone())
                .await
        );
        let read = CompactionSnapshot::of(&chat.get_conversation().await);
        let current = vec![inherited.clone(), user("new")];
        assert!(
            chat.replace_conversation_guarded_acked(current.clone())
                .await
        );
        chat.record_compaction_at(1);
        chat.begin_turn_capture();
        chat.record_token_usage(700);
        assert_eq!(
            chat.install_compaction(vec![user("stale")], read).await,
            CompactionInstall::PrefixChanged
        );
        assert_eq!(chat.get_last_compaction_prompt_index().await, Some(1));
        assert_chat_image(&chat, &dir, &current).await;

        chat.begin_turn_capture();
        let group = capture_waiting_client(&chat).await;
        let read = CompactionSnapshot::of(&chat.get_conversation().await);
        let result = ConversationItem::tool_result("call", "answer");
        chat.clone().push_tool_result(result.clone());
        chat.push_tool_result(ConversationItem::tool_result("call", "duplicate"));
        let retained = chat.live_pending_discovery_items(read.len).await;
        assert_eq!(chat_bytes(&retained), chat_bytes(&group));
        let tail = ConversationItem::assistant("later");
        chat.push_model_output(tail.clone());
        let mut image = vec![inherited.clone()];
        image.extend(retained);
        image.push(user("summary"));
        assert_eq!(
            chat.install_compaction(image, read).await,
            CompactionInstall::Installed
        );
        let [search, call] = group;
        let expected = [
            inherited,
            search.clone(),
            call.clone(),
            result.clone(),
            user("summary"),
            tail.clone(),
        ];
        assert_chat_image(&chat, &dir, &expected).await;
        let snapshot = chat.snapshot().await.unwrap();
        assert_eq!(
            snapshot.estimate_at_last_response,
            xai_chat_state::estimate_conversation_tokens(&expected)
        );
        assert_eq!(
            chat.get_estimated_total_tokens().await,
            snapshot.total_tokens
        );
        let capture = chat.take_turn_messages().await.unwrap();
        assert!(capture.compaction_occurred);
        assert_eq!(
            chat_bytes(&capture.messages),
            chat_bytes(&[search, call, result, tail])
        );
        sync(&handle).await.unwrap();
    }

    fn inactive_tools() -> xai_chat_state::NativeToolCandidates {
        xai_chat_state::NativeToolCandidates::builtins_only(vec![])
    }

    #[tokio::test]
    async fn repair_and_request() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use xai_chat_state::commands::RepairHistoryBlocked;

        let (_root, handle, chat, dir) = test_store().await;
        let original = [
            ConversationItem::system("base"),
            user("question"),
            ConversationItem::tool_result("lost", "orphan"),
        ];
        assert!(
            chat.replace_conversation_guarded_acked(original.to_vec())
                .await
        );
        let active = Arc::new(AtomicBool::new(false));
        let mut repair = Box::pin(chat.repair_history(false, Some(active.clone())));
        assert!(futures::poll!(&mut repair).is_pending());
        active.store(true, Ordering::SeqCst);
        assert!(matches!(repair.await, Some(Err(RepairHistoryBlocked))));
        active.store(false, Ordering::SeqCst);
        let report = chat
            .repair_history(true, Some(active.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.stripped_tool_result_ids, ["lost"]);
        assert_chat_image(&chat, &dir, &original).await;
        let report = chat
            .repair_history(false, Some(active))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.stripped_tool_result_ids, ["lost"]);
        assert_chat_image(
            &chat,
            &dir,
            &[ConversationItem::system("base"), user("question")],
        )
        .await;

        chat.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            lookup_call("answered"),
            lookup_call("waiting"),
        ]));
        chat.push_tool_result(ConversationItem::tool_result("answered", "first"));
        chat.push_tool_result(ConversationItem::tool_result("answered", "duplicate"));
        sync(&handle).await.unwrap();
        let waiting = chat.get_conversation().await;
        let build = |tools, text: &str, persist| {
            chat.build_request_with_binding(
                tools,
                Some(text.to_owned()),
                persist,
                None,
                "conversation".into(),
                "request".into(),
            )
        };
        assert!(chat.has_dangling_tool_calls().await);
        assert_chat_image(&chat, &dir, &waiting).await;
        chat.repair_dangling_after_harness_halt(
            "stopped",
            [("answered".into(), "ignored".into())].into(),
        );
        chat.push_tool_result(ConversationItem::tool_result("waiting", "too late"));
        sync(&handle).await.unwrap();
        let repaired = chat.get_conversation().await;
        let answers: Vec<_> = repaired
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(result) => {
                    Some((result.tool_call_id.as_str(), result.content.as_ref()))
                }
                _ => None,
            })
            .collect();
        assert!(
            matches!(answers.as_slice(), [("answered", "first"), ("waiting", text)] if text.contains("halted by the harness"))
        );
        let (request, _) = build(inactive_tools(), "temporary", false).await.unwrap();
        assert!(
            request
                .items
                .first()
                .unwrap()
                .text_content()
                .contains("temporary")
        );
        assert_chat_image(&chat, &dir, &repaired).await;
        let memory = "<memory-context>\nretained\n</memory-context>";
        for _ in 0..2 {
            let (request, _) = build(inactive_tools(), memory, true).await.unwrap();
            assert_eq!(
                request
                    .items
                    .first()
                    .unwrap()
                    .text_content()
                    .matches("retained")
                    .count(),
                1
            );
        }
        sync(&handle).await.unwrap();
        let mut expected = repaired;
        *expected.first_mut().unwrap() = ConversationItem::system(format!("base\n\n{memory}"));
        assert_chat_image(&chat, &dir, &expected).await;
    }

    #[tokio::test]
    async fn binding_and_trace() {
        use xai_chat_state::{
            CompactionInstall, CompactionSnapshot, SamplingFieldPatch, SwitchInstall,
        };
        use xai_grok_sampling_types::ReasoningEffort::{High, Low};

        let (_root, handle, chat, dir) = test_store().await;
        chat.push_user_message(user("initial"));
        let first = chat.capture_turn_snapshot().await.unwrap();
        let mut latest = first.binding.clone();
        latest.config.model = "second".into();
        latest.config.reasoning_effort = Some(Low);
        let marker = uuid::Uuid::now_v7().to_string();
        assert_eq!(
            chat.publish_turn_binding(first.clone(), 2, latest.clone(), Some("active".into()))
                .await,
            Some(SwitchInstall::Installed)
        );
        assert_eq!(
            chat.publish_turn_binding(
                first.clone(),
                1,
                first.binding.clone(),
                Some("stale".into())
            )
            .await,
            Some(SwitchInstall::Stale)
        );
        assert_eq!(chat.patch_api_key(first.binding, None).await, Some(false));
        let stale_summary = CompactionSnapshot::of(&chat.get_conversation().await);
        assert_eq!(
            chat.install_compaction_at(
                vec![user("stale")],
                stale_summary,
                first.head,
                tokio_util::sync::CancellationToken::new()
            )
            .await,
            CompactionInstall::OwnerChanged
        );
        let pinned = chat.capture_turn_snapshot().await.unwrap();
        assert_eq!(pinned.head.switch_gen, 2);
        let change = SamplingFieldPatch {
            reasoning_effort: Some(Some(High)),
            ..Default::default()
        };
        assert_eq!(
            chat.patch_sampling_fields(latest.clone(), change.clone())
                .await,
            Some(true)
        );
        assert_eq!(
            chat.patch_sampling_fields(latest.clone(), change).await,
            Some(false)
        );
        assert_eq!(
            chat.patch_api_key(latest, Some(marker.clone())).await,
            Some(true)
        );
        let (request, pair, head) = chat
            .build_pinned_conversation(
                &pinned,
                Some(pinned.head),
                inactive_tools(),
                None,
                false,
                None,
                "conversation".into(),
                "request".into(),
            )
            .await
            .unwrap();
        assert_eq!(head, pinned.head);
        assert_eq!(request.items.first().unwrap().text_content(), "active");
        assert_eq!(pair.config.model, "second");
        assert_eq!(pair.config.reasoning_effort, Some(Low));
        assert_eq!(pair.credentials.api_key.as_deref(), Some(marker.as_str()));
        assert_eq!(
            chat.get_sampling_config().await.unwrap().reasoning_effort,
            Some(High)
        );

        let original = chat.snapshot().await.unwrap();
        chat.begin_turn_capture();
        chat.push_user_message(user("before"));
        chat.append_harness_trace_items(vec![user("sealed")]);
        chat.flush_harness_trace_turn();
        let base = CompactionSnapshot::of(&chat.get_conversation().await);
        assert_eq!(
            chat.install_compaction(vec![user("summary")], base).await,
            CompactionInstall::Installed
        );
        chat.push_model_output(ConversationItem::assistant("after"));
        sync(&handle).await.unwrap();
        assert_chat_image(
            &chat,
            &dir,
            &[user("summary"), ConversationItem::assistant("after")],
        )
        .await;
        assert!(
            !std::fs::read_to_string(dir.join("summary.json"))
                .unwrap()
                .contains(&marker)
        );
        // Restore the non-history state without fabricating a stale durable baseline.
        let mut restored = original;
        restored.conversation = chat.get_conversation().await;
        chat.restore_snapshot(restored);
        let capture = chat.take_turn_messages().await.unwrap();
        assert!(capture.compaction_occurred);
        assert_eq!(
            chat_bytes(&capture.messages),
            chat_bytes(&[user("before"), ConversationItem::assistant("after")])
        );
        assert!(chat.take_turn_messages().await.is_none());
        chat.increment_prompt_index();
        chat.begin_turn_capture();
        chat.append_harness_trace_items(vec![user("open")]);
        chat.truncate_to_prompt_index(0).await;
        assert!(chat.take_turn_messages().await.is_none());
        let turns = chat.take_harness_trace_turns().await;
        assert!(
            matches!(turns.as_slice(), [sealed, open] if chat_bytes(sealed) == chat_bytes(&[user("sealed")]) && chat_bytes(open) == chat_bytes(&[user("open")]))
        );
        assert!(chat.take_harness_trace_turns().await.is_empty());
        sync(&handle).await.unwrap();
        assert_chat_image(&chat, &dir, &[]).await;
    }

    #[tokio::test]
    async fn billing_and_closure() {
        use crate::session::{
            storage::{JsonlStorageAdapter, StorageAdapter},
            usage_file::{SessionUsageFile, UsageSummary},
        };
        use std::fs;
        use xai_chat_state::{StrictAppendError, UsageTotals};
        use xai_grok_sampling_types::TokenUsage;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("child");
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("child"),
            cwd: root.path().display().to_string(),
        };
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
        adapter
            .init_session(&info, crate::session::persistence::default_model_id())
            .await
            .unwrap();
        let mut inherited = SessionUsageFile::new("parent");
        inherited.apply_turn(
            1,
            "start",
            &UsageSummary {
                input_tokens: 4,
                total_tokens: 4,
                ..Default::default()
            },
            None,
        );
        adapter.write_usage(&info, &inherited).await.unwrap();
        let handle = start_store(info, std::sync::Arc::new(adapter), None);
        let chat = attach_for_test(&handle).await;
        assert_eq!(chat.try_get_prompt_usage().await, Ok(None));
        let snapshot = chat.snapshot().await.unwrap();
        chat.increment_prompt_index();
        chat.record_token_usage(100);
        chat.push_model_output(ConversationItem::assistant("provider counted"));
        assert_eq!(chat.get_estimated_total_tokens().await, 100);
        let missing = ConversationItem::assistant("without provider usage");
        chat.push_unreported_model_output(missing.clone());
        assert_eq!(
            chat.get_estimated_total_tokens().await,
            100 + xai_chat_state::estimate_item_tokens(&missing)
        );
        let call = TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 2,
            total_tokens: 100,
            ..Default::default()
        };
        chat.record_model_call_usage(Some("main".into()), call, Some(12), Some(14));
        let child = vec![(
            "worker".into(),
            UsageTotals {
                input_tokens: 3,
                model_calls: 1,
                ..Default::default()
            },
        )];
        assert!(chat.record_subagent_usage(child.clone(), true, false).await);
        assert!(chat.mark_usage_incomplete(true, false).await);
        let prompt = chat.try_get_prompt_usage().await.unwrap().unwrap();
        assert_eq!(prompt.totals.total_tokens(), 15);
        assert!(prompt.incomplete);
        assert!(!chat.try_get_session_usage().await.unwrap().incomplete);
        chat.increment_prompt_index();
        let mut late = Box::pin(chat.record_subagent_usage(child, false, true));
        assert!(futures::poll!(&mut late).is_pending());
        drop(late);
        assert_eq!(chat.try_get_prompt_usage().await, Ok(None));
        let session = chat.try_get_session_usage().await.unwrap();
        assert_eq!(session.totals.total_tokens(), 18);
        assert_eq!(session.main_loop_model_calls, 1);
        assert!(session.incomplete);
        chat.restore_snapshot(snapshot);
        assert_eq!(chat.try_get_session_usage().await.unwrap(), session);

        let persist = async || {
            let (respond_to, reply) = tokio::sync::oneshot::channel();
            handle
                .tx
                .send(PersistenceMsg::UsageTurn {
                    turn_number: 1,
                    live: UsageSummary::from_ledger(&session),
                    respond_to,
                })
                .unwrap();
            reply.await.unwrap()
        };
        sync(&handle).await.unwrap();
        let parked = root.path().join("parked");
        fs::rename(&dir, &parked).unwrap();
        assert_eq!(persist().await.unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::rename(parked, &dir).unwrap();
        persist().await.unwrap();
        persist().await.unwrap();
        let usage: SessionUsageFile =
            serde_json::from_slice(&fs::read(dir.join("usage.json")).unwrap()).unwrap();
        assert_eq!(usage.session_id, "child");
        assert_eq!(usage.session.total_tokens, 22);
        assert_eq!(usage.turns.len(), 2);
        assert_eq!(usage.turn(1).unwrap().usage.total_tokens, 4);
        assert_eq!(usage.turn(2).unwrap().usage.total_tokens, 18);

        let history = projected(dir.join("chat_history.jsonl")).unwrap();
        handle.tx.send(PersistenceMsg::Retire(Retire(()))).unwrap();
        let mut pruning = Box::pin(chat.apply_turn_request_pruning(vec![user("queued")]));
        let mut switch =
            Box::pin(chat.append_working_directory_switch_and_ack(
                "queued".into(),
                std::num::NonZeroU64::MIN,
            ));
        assert!(futures::poll!(&mut pruning).is_pending());
        assert!(futures::poll!(&mut switch).is_pending());
        assert!(pruning.await.is_empty());
        assert!(matches!(
            switch.await,
            Err(StrictAppendError::Indeterminate(_))
        ));
        assert_eq!(projected(dir.join("chat_history.jsonl")).unwrap(), history);
        assert_eq!(chat.try_get_prompt_usage().await, Err(()));
        assert_eq!(chat.try_get_estimated_total_tokens().await, None);
        assert_eq!(
            chat_bytes(
                &chat
                    .apply_turn_request_pruning(vec![user("rejected")])
                    .await
            ),
            chat_bytes(&[user("rejected")])
        );
    }

    #[tokio::test]
    async fn rewind_and_replay() {
        use crate::extensions::notification::{
            CompactionCheckpointInfo, SessionNotification, SessionUpdate as Extension,
        };
        use crate::session::{
            helpers::replay::replay_to_prompt,
            storage::{SessionUpdate, prepare_replay_lines},
        };
        use agent_client_protocol as acp;
        use serde_json::json;
        use std::fs;
        use xai_grok_workspace::session::file_state::RewindPoint;

        let (_root, handle, chat, dir) = test_store().await;
        let id = SessionTranscriptReader::open(&dir)
            .unwrap()
            .summary()
            .unwrap()
            .info
            .id;
        let push = |msg| handle.tx.send(msg).unwrap();
        let prompt = |text: &str, index: usize, event: &str| {
            let chunk = acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                text.to_string(),
            )))
            .meta(json!({"promptIndex": index}).as_object().cloned());
            let notification = acp::SessionNotification::new(
                id.clone(),
                acp::SessionUpdate::UserMessageChunk(chunk),
            )
            .meta(json!({"eventId": event}).as_object().cloned());
            push(PersistenceMsg::Update(SessionUpdate::Acp(Box::new(
                notification,
            ))));
        };
        let extension = |update| {
            push(PersistenceMsg::Update(SessionUpdate::Xai(Box::new(
                SessionNotification {
                    session_id: id.clone(),
                    update,
                    meta: None,
                },
            ))))
        };
        let points = || {
            projected_text(dir.join("rewind_points.jsonl"))
                .unwrap()
                .lines()
                .map(|line| {
                    serde_json::from_str::<RewindPoint>(line)
                        .unwrap()
                        .prompt_index
                })
                .collect::<Vec<_>>()
        };
        for (index, text) in ["first", "second"].into_iter().enumerate() {
            chat.increment_prompt_index();
            chat.cache_prompt_text(text.into());
            prompt(text, index, &format!("event-{index}"));
            push(PersistenceMsg::RewindPoint(RewindPoint::new(index)));
        }
        let compacted = [ConversationItem::system("base"), user("summary")];
        assert!(
            chat.replace_conversation_guarded_acked(compacted.to_vec())
                .await
        );
        chat.record_compaction_at(2);
        let created_at = "2026-01-01T00:00:00Z";
        extension(Extension::CompactionCheckpoint(Box::new(
            CompactionCheckpointInfo {
                checkpoint_id: "missing".into(),
                prompt_index_at_compaction: 2,
                checkpoint_file: "compaction_checkpoints/missing.json".into(),
                auto_continue: None,
                schema_version: 1,
                created_at: created_at.into(),
            },
        )));
        push(PersistenceMsg::RewindPoint(RewindPoint::new(2)));
        sync(&handle).await.unwrap();
        let updates = dir.join("updates.jsonl");
        assert!(replay_to_prompt(&updates, &dir, 2).is_err());
        let replay = replay_to_prompt(&updates, &dir, 1).unwrap();
        assert_eq!(replay.prompt_index_reached, 1);
        assert_eq!(replay.last_compaction_prompt_index, None);
        assert!(matches!(replay.conversation.as_slice(), [item] if item.text_content() == "first"));
        assert_eq!(points(), [0, 1, 2]);
        push(PersistenceMsg::TruncateRewindPoints { from_index: 2 });
        sync(&handle).await.unwrap();
        assert_eq!(points(), [0, 1]);
        assert_chat_image(&chat, &dir, &compacted).await;

        let before = chat.snapshot().await.unwrap();
        assert_eq!(before.prompt_texts, ["first", "second"]);
        let mut image = vec![ConversationItem::system("base")];
        image.extend(replay.conversation);
        let (respond_to, response) = oneshot::channel();
        push(PersistenceMsg::Rewind {
            expected: xai_chat_state::CompactionSnapshot::of(&[user("external")]),
            items: image.clone(),
            target: 1,
            respond_to,
        });
        assert!(response.await.unwrap().is_err());
        let mut corrected = chat.snapshot().await.unwrap();
        corrected.prompt_index = replay.prompt_index_reached;
        corrected.prompt_texts.truncate(corrected.prompt_index);
        corrected.last_compaction_prompt_index = replay.last_compaction_prompt_index;
        chat.restore_snapshot(corrected);
        let refused = chat.snapshot().await.unwrap();
        assert_eq!(refused.prompt_texts, ["first"]);
        assert_eq!(refused.last_compaction_prompt_index, None);
        assert_eq!(chat_bytes(&refused.conversation), chat_bytes(&compacted));

        assert!(chat.replace_conversation_guarded_acked(image.clone()).await);
        push(PersistenceMsg::MergeRewindPointsFrom { target_index: 1 });
        extension(Extension::RewindMarker {
            target_prompt_index: 1,
            created_at: created_at.into(),
        });
        prompt("replacement", 1, "event-2");
        sync(&handle).await.unwrap();
        assert_chat_image(&chat, &dir, &image).await;
        assert_eq!(points(), [0]);
        let disk = projected_text(&updates).unwrap();
        let reconnect = prepare_replay_lines(&disk, Some("event-0"));
        assert!(!reconnect.mark_replay);
        assert!(matches!(reconnect.lines.as_slice(), [line] if line.contains("replacement")));
        let gap = prepare_replay_lines(&disk, Some("event-1"));
        assert!(gap.mark_replay);
        assert!(
            matches!(gap.lines.as_slice(), [first, second] if first.contains("first") && second.contains("replacement"))
        );

        prompt("tail", 2, "event-3");
        sync(&handle).await.unwrap();
        let extended = projected_text(updates).unwrap();
        let tail = extended.strip_prefix(&disk).unwrap();
        let delta = crate::session::storage::filter_delta_replay_lines(tail);
        assert!(matches!(delta.as_slice(), [line] if line.contains("tail")));
        assert_eq!(
            prepare_replay_lines(&extended, Some("event-2")).lines,
            delta
        );
    }

    #[tokio::test]
    async fn held_delivery_cancel() {
        io_timeout(tokio::task::LocalSet::new().run_until(async {
            let store = IoStore::open("held-delivery", false).await;
            store.accept("owner").await;
            let (reached, release) = store.pause_sync();
            crate::session::acp_session::check_held_delivery_cancel(
                store.chat.clone(),
                store.handle.tx.clone(),
                reached,
                release,
            )
            .await;
            store.sync().await.unwrap();
            assert_chat_image(&store.chat, store.dir.path(), &[user("owner")]).await;
            assert!(!store.dir.path().join("updates.jsonl").exists());
        }))
        .await;
    }

    fn session_info(root: &Path, id: &'static str) -> Info {
        Info {
            id: acp::SessionId::new(id),
            cwd: root.display().to_string(),
        }
    }

    async fn hold_writer(handle: &PersistenceHandle) -> oneshot::Sender<()> {
        let (entered, reached) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        handle
            .tx
            .send(PersistenceMsg::HoldForTest {
                entered,
                release: wait,
            })
            .unwrap();
        reached.await.unwrap();
        release
    }

    async fn retire(handle: &PersistenceHandle) {
        handle.tx.send(PersistenceMsg::Retire(Retire(()))).unwrap();
        handle.tx.closed().await;
    }

    #[tokio::test]
    async fn subagent_receipt_survives_lost_reply_and_writer_retirement() {
        use crate::session::storage::journal_v2::child;

        let home = tempfile::tempdir().unwrap();
        let _home = TestGrokHomeGuard::set(home.path());
        let info = session_info(home.path(), "receipt-owner");
        let dir = session_dir(&info);
        let (handle, _) = new(&info, default_model_id(), deps()).await.unwrap();
        let release = hold_writer(&handle).await;
        let id = "worker/child/attempt/terminal";
        let bytes = br#"{"rank":0}"#.to_vec();
        let lost = enqueue_receipt(&handle.tx, id, bytes.clone()).unwrap();
        drop(lost);
        let mut retry = Box::pin(record_receipt(&handle.tx, id, bytes.clone()));
        assert!(futures::poll!(&mut retry).is_pending());
        assert!(child::receipt(&dir, id).await.unwrap().is_none());
        release.send(()).unwrap();
        retry.await.unwrap();
        let (_, cut) = child::receipt_with_cut(&dir, id).await.unwrap().unwrap();
        assert!(
            record_receipt(&handle.tx, id, b"different".to_vec())
                .await
                .is_err()
        );
        retire(&handle).await;
        assert_eq!(
            record_receipt(&handle.tx, id, bytes.clone())
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(child::record(&dir, id, bytes.clone()).await.unwrap(), cut);
        assert_eq!(
            child::receipts(&dir).await.unwrap(),
            vec![(id.to_owned(), bytes)]
        );
    }

    #[tokio::test]
    async fn cold_resume_and_wake() {
        use std::fs;
        use tokio_util::sync::CancellationToken;
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "cold-resume");
            let dir = session_dir(&info);
            let path = dir.join("chat_history.jsonl");
            let (initial, _) = new(&info, default_model_id(), deps()).await.unwrap();
            let chat = attach_for_test(&initial).await;
            chat.push_user_message(user("before"));
            chat.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
                lookup_call("lost"),
            ]));
            let route = PersistedSearchRoute {
                tool_search_mode: xai_grok_sampling_types::ToolSearchMode::Client,
                responses_dialect: None,
            };
            for msg in [
                PersistenceMsg::PlanState(TodoState::default()),
                PersistenceMsg::SearchRoute(route),
            ] {
                initial.tx.send(msg).unwrap();
            }
            sync(&initial).await.unwrap();
            retire(&initial).await;
            let bytes = projected(&path).unwrap();
            let mut raw = b"  ".to_vec();
            raw.extend(bytes);
            fs::write(&path, &raw).unwrap();
            let (loaded, handle) = load_light(&info, None, false, deps()).await.unwrap();
            assert!(loaded.plan_state.is_some());
            assert_eq!(loaded.summary.search_route, Some(route));

            let chat = attach(&handle, loaded.chat_history).await.unwrap();

            assert_eq!(fs::read(&path).unwrap(), raw);
            chat.repair_history(false, None).await.unwrap().unwrap();
            sync(&handle).await.unwrap();
            let repaired = chat.get_conversation().await;
            assert_eq!(repaired.len(), 3);
            assert!(
                matches!(repaired.last(), Some(ConversationItem::ToolResult(result)) if result.tool_call_id == "lost" && result.is_error)
            );
            assert_chat_image(&chat,&dir,&repaired).await;
            retire(&handle).await;
            let (loaded, handle) = load_light(&info, None, false, deps()).await.unwrap();
            let chat = attach(&handle, loaded.chat_history).await.unwrap();
            chat.repair_history(false, None).await.unwrap().unwrap();
            assert_eq!(
                chat_bytes(&chat.get_conversation().await),
                chat_bytes(&repaired)
            );
            assert_eq!(fs::read(&path).unwrap(), raw);
            let mut restored = chat.snapshot().await.unwrap();
            restored.prompt_texts = vec!["before".into()];
            restored.prompt_index = 1;
            restored.total_tokens = 321;
            restored.last_compaction_prompt_index = Some(1);
            chat.restore_snapshot(restored);
            let view = chat.snapshot().await.unwrap();
            assert_eq!(view.prompt_texts, ["before"]);
            assert_eq!(view.total_tokens, 321);
            assert_eq!(view.last_compaction_prompt_index, Some(1));
            let prior = read_wake_summary_state_from_dir(dir.clone()).await.unwrap();
            let release = hold_writer(&handle).await;
            let abort = CancellationToken::new();
            let (respond_to, mut start) = oneshot::channel();
            handle
                .tx
                .send(PersistenceMsg::WakeStart {
                    start: WakeStart {
                        prior: prior.clone(),
                        attempt_id: "at1.aborted".into(),
                        next_trace_turn: prior.next_trace_turn + 1,
                        model_id: default_model_id(),
                        agent_name: None,
                        reasoning_effort: None,
                    },
                    abort: abort.clone(),
                    respond_to,
                })
                .unwrap();
            abort.cancel();
            let (respond_to, aborted) = oneshot::channel();
            handle
                .tx
                .send(PersistenceMsg::WakeAbort {
                    prior: prior.clone(),
                    respond_to,
                })
                .unwrap();
            assert!(matches!(start.try_recv(), Err(TryRecvError::Empty)));
            release.send(()).unwrap();
            assert_eq!(
                start.await.unwrap().unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            aborted.await.unwrap().unwrap();
            assert_eq!(
                read_wake_summary_state_from_dir(dir.clone()).await.unwrap(),
                prior
            );
            retire(&handle).await;

            let initial = [user("before")];
            JsonlStorageAdapter::with_explicit_session_dir(dir.clone()).replace_chat_history(&info,&initial).await.unwrap();
            let prefix=chat_bytes(&initial);
            let (loaded, handle) = load_light(&info, None, false, deps()).await.unwrap();
            let chat = attach(&handle, loaded.chat_history).await.unwrap();
            let gate = hold_writer(&handle).await;
            let (respond_to, mut started) = oneshot::channel();
            handle
                .tx
                .send(PersistenceMsg::WakeStart {
                    start: WakeStart {
                        next_trace_turn: prior.next_trace_turn + 1,
                        prior,
                        attempt_id: "at1.started".into(),
                        model_id: default_model_id(),
                        agent_name: None,
                        reasoning_effort: None,
                    },
                    abort: CancellationToken::new(),
                    respond_to,
                })
                .unwrap();
            assert!(matches!(started.try_recv(), Err(TryRecvError::Empty)));
            assert_eq!(projected(&path).unwrap(),prefix);
            gate.send(()).unwrap();
            started.await.unwrap().unwrap();
            let installed = vec![user("before"), user("wake")];
            assert!(
                crate::session::acp_session::install_deferred_spawned_conversation(
                    &chat,
                    installed.clone()
                )
                .await
            );
            assert_chat_image(&chat, &dir, &installed).await;
            retire(&handle).await;
        })
        .await;
    }

    async fn worker(handle: &PersistenceHandle) -> tokio::task::AbortHandle {
        let (tx, rx) = oneshot::channel();
        handle.tx.send(PersistenceMsg::WorkerForTest(tx)).unwrap();
        rx.await.unwrap()
    }

    #[tokio::test]
    async fn cancelled_attach_preserves_the_accepted_baseline_for_retry() {
        let home = tempfile::tempdir().unwrap();
        let _home = TestGrokHomeGuard::set(home.path());
        let info = session_info(home.path(), "cancel-attach");
        let (handle, _) = new(&info, default_model_id(), deps()).await.unwrap();
        handle
            .tx
            .send(PersistenceMsg::Chat(user("resident")))
            .unwrap();
        let release = hold_writer(&handle).await;
        let mut attaching = Box::pin(attach(&handle, vec![]));
        assert!(futures::poll!(&mut attaching).is_pending());
        tokio::task::yield_now().await;
        drop(attaching);
        release.send(()).unwrap();
        let chat = attach_for_test(&handle).await;
        assert_eq!(
            chat_bytes(&chat.get_conversation().await),
            chat_bytes(&[user("resident")])
        );
        retire(&handle).await;
    }

    #[tokio::test]
    async fn explicit_wake_replaces_attached_owner_with_lingering_sender() {
        let home = tempfile::tempdir().unwrap();
        let _home = TestGrokHomeGuard::set(home.path());
        let info = session_info(home.path(), "wake-owner");
        let dir = session_dir(&info);
        let (old, _) = new(&info, default_model_id(), deps()).await.unwrap();
        let _chat = attach_for_test(&old).await;
        let lingering = old.tx.clone();
        drop(old);
        let next = new_with_explicit_dir(
            &info,
            dir,
            default_model_id(),
            deps().sampling_client,
            String::new(),
            ExplicitSessionOpen::Wake,
        )
        .await
        .unwrap();
        assert!(lingering.is_closed());
        let _new_chat = attach_for_test(&next).await;
    }

    #[tokio::test]
    async fn post_close_resume_ignores_a_background_sender() {
        let home = tempfile::tempdir().unwrap();
        let _home = TestGrokHomeGuard::set(home.path());
        let info = session_info(home.path(), "closed-owner");
        let (old, _) = new(&info, default_model_id(), deps()).await.unwrap();
        let chat = attach_for_test(&old).await;
        chat.push_user_message(user("kept"));
        sync(&old).await.unwrap();
        drop(chat);
        let lingering = old.tx.clone();
        drop(old);
        let (view, next) = load_for_attach(&info, None, || Ok(None), deps())
            .await
            .unwrap();
        assert!(lingering.is_closed());
        let chat = attach(&next, view.chat_history).await.unwrap();
        assert_eq!(
            chat.get_conversation().await.last().unwrap().text_content(),
            "kept"
        );
    }

    #[tokio::test]
    async fn superseded_cold_attach_cannot_retire_its_successor() {
        let home = tempfile::tempdir().unwrap();
        let _home = TestGrokHomeGuard::set(home.path());
        let info = session_info(home.path(), "race-owner");
        let (old, _) = new(&info, default_model_id(), deps()).await.unwrap();
        let _stale = attach_for_test(&old).await;
        let slot = Opening::reserve(&session_dir(&info)).await.unwrap();
        let mut winner = Box::pin(load_for_attach(&info, None, || Ok(None), deps()));
        assert!(futures::poll!(&mut winner).is_pending());
        let mut stale = Box::pin(load_for_attach(
            &info,
            None,
            || Err(io::Error::other("superseded")),
            deps(),
        ));
        assert!(futures::poll!(&mut stale).is_pending());
        drop(slot);
        let (view, next) = winner.await.unwrap();
        assert!(stale.await.is_err());
        retire_writer(&old.tx);
        let _chat = attach(&next, view.chat_history).await.unwrap();
        let (_, warm) = load_for_attach(&info, None, || Ok(Some(next.tx.clone())), deps())
            .await
            .unwrap();
        assert!(warm.tx.same_channel(&next.tx));
    }

    #[tokio::test]
    async fn retired_writeback_refuses_late_durable_updates() {
        let store = IoStore::open("retired-writeback", true).await;
        retire(&store.handle).await;
        assert!(matches!(
            store.handle.append_update_durably(store.message("too late")).await,
            Err(DurableAppendError::NotCommitted(e)) if e.kind() == io::ErrorKind::BrokenPipe
        ));
    }

    #[tokio::test]
    async fn reconnect_recovers_when_writer_exits_during_resume() {
        let home = tempfile::tempdir().unwrap();
        let _home = TestGrokHomeGuard::set(home.path());
        let info = session_info(home.path(), "resume-race");
        let (old, _) = new(&info, default_model_id(), deps()).await.unwrap();
        let stop = worker(&old).await;
        let gate = hold_writer(&old).await;
        let mut resume = Box::pin(load_for_attach(
            &info,
            None,
            || Ok(Some(old.tx.clone())),
            deps(),
        ));
        assert!(futures::poll!(&mut resume).is_pending());
        tokio::task::yield_now().await;
        stop.abort();
        drop(gate);
        let (view, fresh) = io_timeout(resume).await.unwrap();
        assert!(!fresh.tx.same_channel(&old.tx));
        let _chat = attach(&fresh, view.chat_history).await.unwrap();
    }

    #[tokio::test]
    async fn one_live_owner() {
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "resident");
            let (seed, _) = new(&info, default_model_id(), deps()).await.unwrap();
            seed.tx.send(PersistenceMsg::Chat(user("seed"))).unwrap();
            sync(&seed).await.unwrap();
            retire(&seed).await;
            let (first, second) = tokio::join!(
                load_light(&info, None, false, deps()),
                load_light(&info, None, false, deps())
            );
            let (loaded, owner) = first.unwrap();
            let (_, joiner) = second.unwrap();
            assert!(owner.tx.same_channel(&joiner.tx));
            let (respond_to, written) = oneshot::channel();
            owner
                .tx
                .send(PersistenceMsg::AppendUpdateDurablyAndAck {
                    update: SessionUpdate::Xai(Box::new(XaiSessionNotification {
                        session_id: info.id.clone(),
                        update: XaiSessionUpdate::TurnCompleted {
                            prompt_id: "previous".into(),
                            stop_reason: "cancelled".into(),
                            agent_result: None,
                            error_kind: None,
                            usage: None,
                            elapsed_ms: None,
                        },
                        meta: None,
                    })),
                    respond_to,
                })
                .unwrap();
            written.await.unwrap().unwrap();
            let chat = attach(&owner, loaded.chat_history).await.unwrap();
            assert!(
                matches!(attach(&joiner, vec![]).await, Err(e) if e.kind() == io::ErrorKind::AlreadyExists)
            );
            let release = hold_writer(&owner).await;
            chat.push_user_messages_batch_and_ack(vec![user("a"), user("b")])
                .await
                .unwrap();
            let (capture, view) =
                tokio::join!(chat.capture_turn_history(), chat.get_conversation());
            let expected = chat_bytes(&[user("seed"), user("a"), user("b")]);
            assert_eq!(chat_bytes(&capture.unwrap().1), expected);
            assert_eq!(chat_bytes(&view), expected);
            release.send(()).unwrap();
            let (warm, third) = load_light(&info, None, false, deps()).await.unwrap();
            assert!(third.tx.same_channel(&owner.tx));
            assert_eq!(chat_bytes(&warm.chat_history), expected);
            let child = new_with_explicit_dir(
                &info,
                home.path().join("child"),
                default_model_id(),
                deps().sampling_client,
                String::new(),
                ExplicitSessionOpen::New {
                    identity: None,
                    next_trace_turn: None,
                },
            )
            .await
            .unwrap();
            assert!(!child.tx.same_channel(&owner.tx));
            let child_chat = attach_for_test(&child).await;
            child_chat.push_user_message(user("child"));
            sync(&child).await.unwrap();
            assert_eq!(chat_bytes(&chat.get_conversation().await), expected);
            // A2: Duplicate `new` on an active session directory conflicts without retiring owner.
            let dup = match new(&info, default_model_id(), deps()).await {
                Ok(_) => panic!("duplicate new must conflict"),
                Err(e) => e,
            };
            assert_eq!(dup.kind(), io::ErrorKind::AlreadyExists);
            sync(&owner).await.unwrap();
            // Cold takeover (starts_attempt = true) retires the prior resident cleanly.
            let (_, successor) = load_light(&info, None, true, deps()).await.unwrap();
            owner.tx.closed().await;
            assert!(
                chat.push_user_message_and_ack(user("stale"))
                    .await
                    .is_none()
            );
            assert_eq!(
                projected(session_dir(&info).join("chat_history.jsonl")).unwrap(),
                expected
            );
            let abort = worker(&successor).await;
            let gate = hold_writer(&successor).await;
            let mut bootstrap = Box::pin(attach(&successor, vec![]));
            assert!(futures::poll!(&mut bootstrap).is_pending());
            tokio::task::yield_now().await;
            abort.abort();
            assert!(bootstrap.await.is_err());
            successor.tx.closed().await;
            drop(gate);
            let (recovered, reopened) = load_light(&info, None, false, deps()).await.unwrap();
            assert_eq!(chat_bytes(&recovered.chat_history), expected);
            let chat = attach(&reopened, recovered.chat_history).await.unwrap();
            chat.push_user_message(user("last"));
            sync(&reopened).await.unwrap();
            worker(&reopened).await.abort();
            reopened.tx.closed().await;
            assert!(chat.capture_turn_history().await.is_none());
            let (loaded, reopened) = load_light(&info, None, false, deps()).await.unwrap();
            assert_eq!(loaded.chat_history.last().unwrap().text_content(), "last");
            let weak = reopened.tx.downgrade();
            let actor_worker = worker(&reopened).await;
            drop(reopened);
            while !actor_worker.is_finished() {
                tokio::task::yield_now().await;
            }
            assert!(weak.upgrade().is_none());
            let store = IoStore::open("pending-sync", false).await;
            let abort = worker(&store.handle).await;
            let release = hold_writer(&store.handle).await;
            let ack = store.request_sync();
            store
                .chat
                .push_user_messages_batch_and_ack(Vec::new())
                .await
                .unwrap();
            abort.abort();
            assert!(ack.await.is_err());
            store.handle.tx.closed().await;
            drop(release);
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn external_stall() {
        use crate::remote;
        use crate::remote::pull::tests::{MockBackendServer, MockRoute};
        use std::time::Duration;
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "external-stall");
            let sid = info.id.to_string();
            let mock = MockBackendServer::start().await;
            let _backend = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
            let auth_dir = tempfile::tempdir().unwrap();
            let auth_manager = remote::writeback_test_auth_manager(auth_dir.path());
            let (handle, _) = new(&info, default_model_id(), deps()).await.unwrap();
            let chat = attach_for_test(&handle).await;
            chat.push_user_message(user("before"));
            let note = acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(io_text("before")),
            );
            handle
                .tx
                .send(PersistenceMsg::Update(SessionUpdate::Acp(Box::new(note))))
                .unwrap();
            mock.hold(MockRoute::Save, &sid);
            handle
                .tx
                .send(PersistenceMsg::UpgradeToWriteback { auth_manager })
                .unwrap();
            sync(&handle).await.unwrap();
            assert!(
                mock.wait_until(Duration::from_secs(4), |server| server
                    .hold_arrivals(MockRoute::Save, &sid)
                    == 1)
                    .await
            );
            let (respond_to, shared) = oneshot::channel();
            handle
                .tx
                .send(PersistenceMsg::ShareToBackend {
                    messages: vec![],
                    respond_to,
                })
                .unwrap();
            let mut share = shared.await.unwrap().unwrap();
            let (respond_to, mut stopped) = oneshot::channel();
            handle
                .tx
                .send(PersistenceMsg::CloseMemoryExport {
                    session_id: sid.clone(),
                    respond_to,
                })
                .unwrap();
            chat.push_user_message_and_ack(user("during"))
                .await
                .unwrap();
            sync(&handle).await.unwrap();
            assert_chat_image(
                &chat,
                &session_dir(&info),
                &[user("before"), user("during")],
            )
            .await;
            assert!(matches!(share.try_recv(), Err(TryRecvError::Empty)));
            assert!(matches!(stopped.try_recv(), Err(TryRecvError::Empty)));
            mock.hold(MockRoute::Upsert, &sid);
            mock.release(MockRoute::Save, &sid);
            assert!(
                mock.wait_until(Duration::from_secs(4), |server| server
                    .hold_arrivals(MockRoute::Upsert, &sid)
                    == 1)
                    .await
            );
            chat.push_user_message_and_ack(user("during upsert"))
                .await
                .unwrap();
            sync(&handle).await.unwrap();
            assert_eq!(chat.get_conversation_len().await, 3);
            mock.release(MockRoute::Upsert, &sid);
            share.await.unwrap().unwrap();
            stopped.await.unwrap().unwrap();
            let posts = mock.raw_save_bodies(&sid);
            let messages = posts
                .iter()
                .filter_map(|body| body.get("messages")?.as_array())
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(messages.len(), 1);
            assert!(messages.first().unwrap().to_string().contains("before"));
            assert!(session_dir(&info).join(CLOSED_MEMORY_EXPORT).is_file());
            retire(&handle).await;
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retire_drops_post_retire_acp_updates_without_remote_forwarding() {
        use crate::remote;
        use crate::remote::pull::tests::{MockBackendServer, MockRoute};
        use std::time::Duration;
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "f2-post-retire");
            let sid = info.id.to_string();
            let mock = MockBackendServer::start().await;
            let _backend = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
            let auth_dir = tempfile::tempdir().unwrap();
            let auth_manager = remote::writeback_test_auth_manager(auth_dir.path());

            let (handle, _) = new(&info, default_model_id(), deps()).await.unwrap();
            let before = acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(io_text("before-retire")),
            );
            handle
                .tx
                .send(PersistenceMsg::Update(SessionUpdate::Acp(Box::new(before))))
                .unwrap();
            handle
                .tx
                .send(PersistenceMsg::UpgradeToWriteback { auth_manager })
                .unwrap();
            sync(&handle).await.unwrap();
            assert!(
                mock.wait_until(Duration::from_secs(4), |server| !server
                    .raw_save_bodies(&sid)
                    .is_empty())
                    .await
            );

            // Hold remote saves while we enqueue Retire followed immediately by a post-Retire update.
            mock.hold(MockRoute::Save, &sid);
            retire_writer(&handle.tx);
            let after = acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(io_text("after-retire-must-drop")),
            );
            let _ = handle
                .tx
                .send(PersistenceMsg::Update(SessionUpdate::Acp(Box::new(after))));
            mock.release(MockRoute::Save, &sid);
            handle.tx.closed().await;
            // Give any background remote flush task a brief window to finish.
            tokio::time::sleep(Duration::from_millis(100)).await;

            // F2: Post-Retire ACP update must never be forwarded to remote after WriterLease drops.
            let posts = mock.raw_save_bodies(&sid);
            let all_payloads: String = posts.iter().map(|v| v.to_string()).collect();
            assert!(all_payloads.contains("before-retire"));
            assert!(
                !all_payloads.contains("after-retire-must-drop"),
                "post-Retire unpersisted update leaked to remote: {all_payloads}"
            );
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cold_attach_refuses_child_owned_directory_without_retiring_child() {
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "a1-child-owner");
            let dir = session_dir(&info);
            let child = new_with_explicit_dir(
                &info,
                dir.clone(),
                default_model_id(),
                deps().sampling_client,
                String::new(),
                ExplicitSessionOpen::New {
                    identity: None,
                    next_trace_turn: None,
                },
            )
            .await
            .unwrap();
            let child_chat = attach_for_test(&child).await;
            child_chat.push_user_message(user("child-work"));
            sync(&child).await.unwrap();

            // A1: Cold attach (no matching warm resident) must fail with WouldBlock and NOT retire child.
            let err = match load_for_attach(&info, None, || Ok(None), deps()).await {
                Ok(_) => panic!("cold attach on child-owned dir must fail"),
                Err(e) => e,
            };
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            // Child actor must still be alive and able to sync new writes.
            child_chat.push_user_message(user("still-alive"));
            sync(&child).await.unwrap();
            retire(&child).await;
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn defer_retire_until_blocks_concurrent_retire_until_exit_completes() {
        use std::time::Duration;
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "a3-defer-retire");
            let (owner, _) = new(&info, default_model_id(), deps()).await.unwrap();
            let dir = session_dir(&info);

            let (done_tx, done_rx) = tokio::sync::watch::channel(());
            defer_retire_until(&dir, &owner.tx, done_rx).await;

            // A concurrent Opening::reserve + retire() must wait until done_tx drops.
            let dir_clone = dir.clone();
            let waiter = tokio::spawn(async move {
                let mut opening = Opening::reserve(&dir_clone).await.unwrap();
                opening.retire().await;
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!waiter.is_finished(), "retire must wait for deferred exit");
            assert!(!owner.tx.is_closed(), "owner must stay live while thread drains");

            // Dropping done_tx simulates thread exit; retirement now completes promptly.
            drop(done_tx);
            owner.tx.closed().await;
            waiter.await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn remote_pull_hydrates_under_target_opening_and_joins_warm_owner() {
        use crate::remote;
        use crate::remote::pull::tests::MockBackendServer;
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let mock = MockBackendServer::start().await;
            let _backend = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
            let auth_dir = tempfile::tempdir().unwrap();
            let auth_manager = remote::writeback_test_auth_manager(auth_dir.path());
            let client =
                remote::BackendClient::with_base_url(mock.url()).with_auth_manager(auth_manager);

            let remote_cwd = home.path().join("remote-ws").display().to_string();
            let local_cwd = home.path().join("local-ws").display().to_string();
            let sid = "f5-remote-pull-session";
            mock.seed(
                sid,
                serde_json::json!({ "cwd": remote_cwd, "title": "from-remote" }),
            );

            // Case 1 (F5/F6): Cold miss at local_cwd fetches remote, acquires Opening for remote_cwd,
            // hydrates cleanly, and reports reconnected == false.
            let miss_info = Info {
                id: acp::SessionId::new(sid),
                cwd: local_cwd.clone(),
            };
            let (persisted, owner, reconnected) =
                load_for_attach_detailed(&miss_info, Some(&client), || Ok(None), deps())
                    .await
                    .unwrap();
            assert!(!reconnected);
            assert_eq!(persisted.summary.info.cwd, remote_cwd);
            let owner_tx = owner.tx.clone();

            // Case 2 (F5/F6): Second miss at local_cwd while remote_cwd has a live warm resident
            // fetches remote, switches Opening to remote_cwd, and joins the live warm owner without clobbering.
            let (_, joined, joined_reconnected) = load_for_attach_detailed(
                &miss_info,
                Some(&client),
                move || Ok(Some(owner_tx.clone())),
                deps(),
            )
            .await
            .unwrap();
            assert!(joined_reconnected);
            assert!(joined.tx.same_channel(&owner.tx));

            retire(&owner).await;
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn delete_session_history_retires_live_actor_before_removing_files() {
        io_timeout(async {
            let home = tempfile::tempdir().unwrap();
            let _home = TestGrokHomeGuard::set(home.path());
            let info = session_info(home.path(), "f7-delete-live");
            let (owner, _) = new(&info, default_model_id(), deps()).await.unwrap();
            let dir = session_dir(&info);
            assert!(dir.exists());

            // F7: delete_session_history must hold Opening, retire the live store actor, and delete cleanly.
            let auth_dir = tempfile::tempdir().unwrap();
            let auth_manager = crate::remote::writeback_test_auth_manager(auth_dir.path());
            delete_session_history(&info.id.0, Some(&info.cwd), false, auth_manager, None)
                .await
                .unwrap();
            owner.tx.closed().await;
            assert!(!dir.exists());
        })
        .await;
    }
}
