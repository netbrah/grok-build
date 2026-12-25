//! The interface between the index and whatever owns the sessions on disk.
//!
//! The index reads four fields per session and an opaque session directory, and it reads that transcript through a caller-supplied extractor.
//! That keeps the `updates.jsonl` wire format owned by the session store instead of duplicated here.

use std::io;
use std::path::{Path, PathBuf};

/// The fields of a stored session that the index actually indexes.
#[derive(Debug, Clone)]
pub struct IndexableSession {
    pub session_id: String,
    pub cwd: String,
    /// Last-modified stamp, unix seconds; the recency sort key.
    pub updated_at_unix: i64,
    /// Display title, already resolved by the store (generated title first, falling back to the session summary).
    pub title: String,
    /// Directory identifying a session for the store's extractor. The index must never open its contents directly.
    pub session_dir: Option<PathBuf>,
}

/// Read-only enumeration of the local session store.
#[async_trait::async_trait]
pub trait SessionSource: Send + Sync {
    /// Every session under this store, in no particular order.
    async fn list_sessions(&self) -> io::Result<Vec<IndexableSession>>;

    /// One session by identity.
    /// `Ok(None)` means the session is gone and its index row should be dropped; an `Err` is a transient read failure and leaves the row alone.
    async fn load_session(
        &self,
        session_id: &str,
        cwd: &str,
    ) -> io::Result<Option<IndexableSession>>;
}

/// Opens the session store rooted at one grok home.
pub type SessionSourceFactory = fn(PathBuf) -> Box<dyn SessionSource>;

/// Text and metadata from the same immutable read, including its expanded size.
/// The store revalidates the cut inside the SQLite write transaction.
pub struct SessionContent {
    pub session: IndexableSession,
    pub text: String,
    pub logical_bytes: u64,
    pub is_current: Box<dyn Fn() -> bool + Send>,
}

/// Runs on a blocking thread. The second argument bounds expanded transcript bytes.
/// Return title-only metadata for an oversized transcript.
pub type ContentExtractor = fn(&Path, u64) -> io::Result<SessionContent>;
