//! Dormant-writer metadata with the remote `nativeFormLatch` carried through.
//!
//! Ruling R-8.1a (provisional, harness-lead 2026-12-12; formal pins it in v8):
//! only the live session is authoritative for the latch, so a dormant writer carries the remote latch through
//! verbatim. The gating property is LatchHoldsUntilCut; over-latching only affects the W_NoForcedInactive
//! witness. The cross-machine race (another machine writes between this read and the write) is a known residual:
//! the backend has no partial-update endpoint, so it cannot be closed client-side.
//!
//! The backend replaces metadata on every write, so a dormant writer (rename, unpin, share of a session with no
//! resident actor) that sent its disk copy would replace the live latch with a stale or absent one. It must
//! never send None in place of a latch it could not read: a malformed remote value goes back raw, and a failed
//! read skips the metadata write and surfaces the error.

use crate::remote::BackendClient;
use crate::remote::client::BackendError;
use crate::session::export::ExportedMetadata;

const LATCH_KEY: &str = "nativeFormLatch";
const LATCH_ALIAS: &str = "native_form_latch";

/// Serializes `metadata` with its `nativeFormLatch` replaced by the remote one, verbatim:
/// - remote latch present (well-formed or not): sent back exactly as read;
/// - remote session or latch absent: the field is omitted (nothing to regress, and a dormant writer does not
///   author the latch);
/// - no remote session (404): the local metadata is sent unchanged;
/// - any other read failure: `Err`, and the caller must skip the metadata write.
pub(crate) async fn metadata_with_remote_latch(
    client: &BackendClient,
    session_id: &str,
    metadata: &ExportedMetadata,
) -> Result<serde_json::Value, BackendError> {
    let mut value = serde_json::to_value(metadata)?;
    let remote = match client.load_session_data(session_id).await {
        Ok(data) => data,
        Err(BackendError::SessionNotFound { .. }) => return Ok(value),
        Err(e) => return Err(e),
    };
    let remote_latch = remote
        .session
        .and_then(|s| s.metadata)
        .and_then(|m| m.get(LATCH_KEY).or_else(|| m.get(LATCH_ALIAS)).cloned());
    if let Some(obj) = value.as_object_mut() {
        obj.remove(LATCH_ALIAS);
        match remote_latch {
            Some(latch) => {
                obj.insert(LATCH_KEY.to_owned(), latch);
            }
            None => {
                obj.remove(LATCH_KEY);
            }
        }
    }
    Ok(value)
}
