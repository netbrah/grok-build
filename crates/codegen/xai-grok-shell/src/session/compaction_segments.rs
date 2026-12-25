//! Shell-side dispatch on [`CompactionMode`].
//! Split into two methods so the write isn't hidden behind a text-producing name.
//!
//! Layering (do NOT collapse): the mode decision and hint text sit in [`CompactionMode`].
//! The markdown render sits in `xai-compaction-transcript`, disk I/O in `StorageAdapter`.
use super::SessionActor;
use crate::extensions::notification::CompactionSegmentFile;
use crate::session::persistence::PersistenceMsg;
use xai_chat_state::CompactionMode;
use xai_chat_state::compaction_utils::format_compact_summary;
use xai_compaction_transcript::COMPACTION_DIR;
use xai_grok_sampling_types::ConversationItem;
impl SessionActor {
    /// Persist the per-segment store (`Segments` only; no-op for `Summary` and `Transcript`).
    /// Queues a write on the persistence channel; storage assigns the index and renders the markdown.
    /// Returns `true` iff a `CompactionSegmentFile` was queued.
    pub(crate) fn persist_compaction_segment(
        &self,
        simplified_messages: &[ConversationItem],
        summary: &str,
    ) -> bool {
        let Some(detail) = self.compaction.compaction_mode.segment_detail() else {
            return false;
        };
        let cleaned_summary = format_compact_summary(summary);
        let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        self.notifications
            .persistence_tx
            .send(PersistenceMsg::CompactionSegment(CompactionSegmentFile {
                items: simplified_messages.to_vec(),
                summary: cleaned_summary,
                detail,
                timestamp,
            }))
            .is_ok()
    }
    /// A rotating segment may contain only a suffix or a discarded branch. Full history is available via the accepted updates RPC.
    /// No writes; pair with [`SessionActor::persist_compaction_segment`].
    pub(crate) async fn transcript_hint(&self) -> Option<String> {
        let mode = self.compaction.compaction_mode;
        let location = match mode {
            CompactionMode::Summary => None,
            CompactionMode::Transcript => {
                let dir = crate::session::persistence::session_dir(&self.session_info);
                tokio::task::spawn_blocking(move || {
                    let view = crate::session::SessionTranscriptReader::open(&dir).ok()?;
                    view.bytes(crate::session::storage::UPDATES_FILE)
                        .filter(|bytes| !bytes.is_empty())
                        .map(|_| ())
                })
                .await
                .ok()??;
                let request = serde_json::json!({
                    "sessionId": self.session_info.id,
                    "cwd": self.session_info.cwd,
                });
                Some(format!("x.ai/session/updates {request}"))
            }
            CompactionMode::Segments(_) => Some(
                crate::session::persistence::session_dir(&self.session_info)
                    .join(COMPACTION_DIR)
                    .to_string_lossy()
                    .into_owned(),
            ),
        };
        mode.transcript_hint(location.as_deref())
    }
}
