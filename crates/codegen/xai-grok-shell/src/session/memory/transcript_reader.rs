//! Read one accepted human turn off the actor thread. The caller owns the
//! persistence barrier, cancellation and provider-specific sanitizing/budgeting.

use crate::session::SessionTranscriptReader as PinnedSession;
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;
use xai_grok_sampling_types::ConversationItem;

pub(crate) struct TranscriptRead {
    pub session_id: String,
    pub session_dir: PathBuf,
    pub head: xai_chat_state::TurnHead,
    pub source_prompt_index: u32,
    pub max_bytes: usize,
    pub max_items: usize,
    pub cancel: CancellationToken,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TranscriptReadError {
    #[error("durable transcript read failed: {0}")]
    Storage(#[from] std::io::Error),
    #[error("durable transcript does not contain source prompt {0}")]
    MissingSource(u32),
    #[error("capture worker cancelled")]
    Cancelled,
}

pub(crate) trait SessionTranscriptReader: Send + Sync {
    fn read_pinned(
        &self,
        read: &TranscriptRead,
        snapshot: &PinnedSession,
    ) -> Result<Vec<ConversationItem>, TranscriptReadError>;

    #[cfg(test)]
    fn read_turn(
        &self,
        read: &TranscriptRead,
    ) -> Result<Vec<ConversationItem>, TranscriptReadError> {
        if read.cancel.is_cancelled() {
            return Err(TranscriptReadError::Cancelled);
        }
        self.read_pinned(read, &PinnedSession::open(&read.session_dir)?)
    }
}

pub(crate) struct JsonlTranscriptReader;

impl PinnedSession {
    pub(crate) fn bounded_chat_history(
        &self,
        max_bytes: usize,
        max_items: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<ConversationItem>, TranscriptReadError> {
        // Count the expanded logical history, including spilled content, before
        // allocating typed items or slicing down to the requested prompt.
        let bytes = self
            .bytes(crate::session::storage::CHAT_HISTORY_FILE)
            .unwrap_or_default();
        if bytes.len() > max_bytes {
            return Err(std::io::Error::other("capture transcript byte limit exceeded").into());
        }
        let mut count = 0usize;
        for line in bytes.split(|b| *b == b'\n') {
            if cancel.is_cancelled() {
                return Err(TranscriptReadError::Cancelled);
            }
            if !line.iter().all(u8::is_ascii_whitespace) {
                count += 1;
                if count > max_items {
                    return Err(
                        std::io::Error::other("capture transcript item limit exceeded").into(),
                    );
                }
            }
        }
        let items = self.chat_history()?;
        if cancel.is_cancelled() {
            return Err(TranscriptReadError::Cancelled);
        }
        if items.len() > max_items {
            return Err(std::io::Error::other("capture transcript item limit exceeded").into());
        }
        Ok(items)
    }
}

impl SessionTranscriptReader for JsonlTranscriptReader {
    fn read_pinned(
        &self,
        read: &TranscriptRead,
        snapshot: &PinnedSession,
    ) -> Result<Vec<ConversationItem>, TranscriptReadError> {
        if read.cancel.is_cancelled() {
            return Err(TranscriptReadError::Cancelled);
        }
        if read.session_id.is_empty() {
            return Err(TranscriptReadError::MissingSource(read.source_prompt_index));
        }
        if read.session_dir.as_os_str().is_empty() {
            return Err(std::io::Error::other("missing capture source directory").into());
        }
        if snapshot.active_segment().is_some()
            && snapshot.summary()?.info.id.to_string() != read.session_id
        {
            return Err(
                std::io::Error::other("capture snapshot belongs to another session").into(),
            );
        }
        let mut items =
            snapshot.bounded_chat_history(read.max_bytes, read.max_items, &read.cancel)?;
        items.truncate(read.head.item_count);
        select_completed_turn_items(items, read.source_prompt_index)
    }
}

pub(crate) fn select_completed_turn_items(
    items: Vec<ConversationItem>,
    source_prompt_index: u32,
) -> Result<Vec<ConversationItem>, TranscriptReadError> {
    let mut selected = Vec::new();
    for item in items {
        if let ConversationItem::User(user) = &item {
            if !selected.is_empty() && user.synthetic_reason.starts_prompt_turn() {
                break;
            }
            if user.synthetic_reason.is_human()
                && user.prompt_index == Some(source_prompt_index as usize)
            {
                selected.push(item);
                continue;
            }
        }
        if !selected.is_empty() {
            selected.push(item);
        }
    }
    if selected.is_empty() {
        return Err(TranscriptReadError::MissingSource(source_prompt_index));
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_reader_honors_session_head_prompt_bounds_and_cancellation() {
        let mut question = ConversationItem::user("accepted question");
        question.set_prompt_index(9);
        let mut next = ConversationItem::user("later question");
        next.set_prompt_index(10);
        let temp = tempfile::tempdir().unwrap();
        let mut read = TranscriptRead {
            session_id: "root".into(),
            session_dir: temp.path().join("root"),
            head: xai_chat_state::TurnHead {
                branch: 1,
                history_revision: 2,
                item_count: 2,
                install_generation: 1,
                switch_gen: 0,
            },
            source_prompt_index: 9,
            max_bytes: 4096,
            max_items: 10,
            cancel: CancellationToken::new(),
        };
        for (branch, name) in [(1, "root"), (2, "fork")] {
            read.head.branch = branch;
            read.session_id = name.into();
            read.session_dir = temp.path().join(name);
            std::fs::create_dir(&read.session_dir).unwrap();
            crate::session::storage::search_content::write_test_summary(
                &read.session_dir,
                name,
                "/tmp",
            );
            let items = [
                question.clone(),
                ConversationItem::assistant(format!("answer on {name}")),
                ConversationItem::assistant("appended after the accepted head"),
                next.clone(),
            ];
            let content = items
                .iter()
                .map(|item| serde_json::to_string(item).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(
                read.session_dir
                    .join(crate::session::storage::CHAT_HISTORY_FILE),
                format!("{content}\n"),
            )
            .unwrap();
            let pin = PinnedSession::open(&read.session_dir).unwrap();
            let chat = read
                .session_dir
                .join(crate::session::storage::CHAT_HISTORY_FILE);
            std::fs::write(&chat, b"").unwrap();
            let turn = JsonlTranscriptReader.read_pinned(&read, &pin).unwrap();
            std::fs::write(&chat, format!("{content}\n")).unwrap();
            assert_eq!(
                serde_json::to_string(&turn).unwrap(),
                serde_json::to_string(&items[..2]).unwrap()
            );
        }

        read.source_prompt_index = 10;
        assert!(matches!(
            JsonlTranscriptReader.read_turn(&read),
            Err(TranscriptReadError::MissingSource(10))
        ));
        read.max_bytes = 2;
        assert!(matches!(
            JsonlTranscriptReader.read_turn(&read),
            Err(TranscriptReadError::Storage(_))
        ));
        read.max_bytes = 4096;
        read.max_items = 1;
        assert!(matches!(
            JsonlTranscriptReader.read_turn(&read),
            Err(TranscriptReadError::Storage(_))
        ));
        read.cancel.cancel();
        assert!(matches!(
            JsonlTranscriptReader.read_turn(&read),
            Err(TranscriptReadError::Cancelled)
        ));
    }
}
