//! Turns a session record plus its extracted text into an index document.

use crate::fts::{SessionDoc, SessionSearchIndex};
use crate::source::IndexableSession;

pub(crate) const MAX_TRANSCRIPT_BYTES: u64 = 30 * 1024 * 1024;

pub(crate) fn should_skip_session(bytes: u64, max_size: u64) -> bool {
    bytes > max_size
}

#[derive(Debug)]
pub(crate) enum UpsertOutcome {
    Indexed {
        bytes_read: u64,
    },
    /// The hash, cwd and recency match the existing index entry.
    Unchanged {
        bytes_read: u64,
    },
    NoContent,
    Stale,
    Oversized,
}

/// Check after obtaining the database write lock. A late bootstrap task cannot
/// replace a newer document or resurrect a deleted session.
pub(crate) fn upsert_snapshot(
    index: &SessionSearchIndex,
    snapshot: &crate::SessionContent,
) -> Result<UpsertOutcome, rusqlite::Error> {
    let bytes_read = snapshot.logical_bytes;
    let oversized = should_skip_session(bytes_read, MAX_TRANSCRIPT_BYTES);
    let doc = build_session_doc(
        &snapshot.session,
        if oversized {
            String::new()
        } else {
            snapshot.text.clone()
        },
    );
    index.write_transaction(|| {
        if !(snapshot.is_current)() {
            return Ok(UpsertOutcome::Stale);
        }
        if index.matches_doc(&doc)? {
            return Ok(UpsertOutcome::Unchanged { bytes_read });
        }
        // A title-only replacement also drops text from a discarded branch.
        index.upsert_doc(&doc)?;
        Ok(if oversized {
            UpsertOutcome::Oversized
        } else {
            UpsertOutcome::Indexed { bytes_read }
        })
    })
}

/// The title is hashed alongside the content so a rename is not deduped away by an unchanged transcript.
pub(crate) fn build_session_doc(session: &IndexableSession, content: String) -> SessionDoc {
    let title = session.title.clone();

    let mut hasher = blake3::Hasher::new();
    hasher.update(title.as_bytes());
    hasher.update(b"\0");
    hasher.update(content.as_bytes());
    let content_hash = hasher.finalize().to_hex().to_string();

    SessionDoc {
        session_id: session.session_id.clone(),
        cwd: session.cwd.clone(),
        updated_at_unix: session.updated_at_unix,
        title,
        content,
        content_hash,
    }
}

#[cfg(test)]
#[path = "doc_tests.rs"]
mod tests;
