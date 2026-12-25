//! Permanent per-session-id deletion tombstones (Ruling R-pr80-fence).
//!
//! The sessions backend recreates a deleted session on any later write that carries metadata
//! (harness-lab swarm/pr80-tombstone/HANDOFF-el-deleted-write-probe.md), so a delete must stop
//! every later write from this machine. The fence is one marker file per id under
//! "<grok home>/deleted-sessions/", written before the remote delete. Every writer checks it at
//! send time; the in-process cache only remembers ids already seen as deleted and is never the
//! authority, so a second process that only sees the marker is fenced too. Tombstones never expire.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use agent_client_protocol as acp;

const TOMBSTONE_DIR: &str = "deleted-sessions";

/// Marker paths already seen on disk (positive cache only: a tombstone is permanent).
static SEEN: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_MARK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes the next [`mark_deleted`] on this thread fail, as a full or read-only disk would.
#[cfg(test)]
pub(crate) fn fail_next_mark() {
    FAIL_NEXT_MARK.with(|f| f.set(true));
}

fn home() -> PathBuf {
    #[cfg(test)]
    {
        crate::session::persistence::effective_grok_home()
    }
    #[cfg(not(test))]
    {
        crate::util::grok_home::grok_home()
    }
}

/// File name for an id: the id itself when it is a plain token, else a hex encoding, so no id can escape the dir.
fn file_name(session_id: &str) -> String {
    let plain = !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        session_id.to_owned()
    } else {
        let hex: String = session_id.bytes().map(|b| format!("{b:02x}")).collect();
        format!("x-{hex}")
    }
}

/// The marker path for `session_id` under `home`.
pub fn marker_path_in(home: &Path, session_id: &str) -> PathBuf {
    home.join(TOMBSTONE_DIR).join(file_name(session_id))
}

/// Records `session_id` as deleted, durably, before any remote delete runs. An error means no tombstone exists,
/// and the caller must not delete remotely (fail closed).
pub fn mark_deleted(session_id: &str) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_NEXT_MARK.with(|f| f.replace(false)) {
        return Err(io::Error::other("injected tombstone write failure"));
    }
    let path = marker_path_in(&home(), session_id);
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("tombstone path has no parent"))?;
    xai_grok_config::session_io::ensure_dir(dir)?;
    xai_grok_config::session_io::publish(&path, b"", true)?;
    SEEN.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path);
    Ok(())
}

/// True when `session_id` has a tombstone. Read from disk at every call (unless already seen), so writers must call
/// it right before a send, never when queueing. An unreadable marker dir counts as deleted (fail closed).
pub fn is_deleted(session_id: &str) -> bool {
    is_deleted_in(&home(), session_id)
}

/// Check the deletion marker in the same home as the selected transcript.
pub fn is_deleted_in(home: &Path, session_id: &str) -> bool {
    let path = marker_path_in(home, session_id);
    if SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&path)
    {
        return true;
    }
    match xai_grok_config::session_io::open(&path) {
        Ok(_) => {
            SEEN.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path);
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            tracing::warn!(error = %e, session_id, "session tombstone unreadable; treating the session as deleted");
            true
        }
    }
}

static WARNED_DROPPED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// True the first time a dropped write is reported for session_id in this process, so the drop is logged once per id, not silently and not on every write.
pub(crate) fn first_dropped_write(session_id: &str) -> bool {
    WARNED_DROPPED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_id.to_owned())
}

/// Entry-point refusal: a deleted id can never be created, imported or forked into again.
pub(crate) fn refuse_reuse(session_id: &str) -> Result<(), acp::Error> {
    if is_deleted(session_id) {
        return Err(acp::Error::invalid_params().data(format!(
            "session id {session_id} was deleted and cannot be reused"
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tombstone_tests.rs"]
mod tests;
