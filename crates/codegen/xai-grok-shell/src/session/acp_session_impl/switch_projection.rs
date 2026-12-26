//! Request-only tool projection and handling of obsolete switch markers.

use std::path::PathBuf;

use crate::session::acp_session::SessionActor;

/// Legacy deferred projection marker. Never create a new one.
pub(crate) const PENDING_SWITCH_PROJECTION_FILE: &str = "pending_switch_projection";

// Tests that do not set this stay memory-only. Writing `session_dir` from a
// test actor would create `test-actor` under the user's grok home, and every
// parallel test shares that session id.
#[cfg(test)]
thread_local! {
    static PENDING_PROJECTION_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_pending_switch_projection_dir_for_test(dir: Option<PathBuf>) {
    PENDING_PROJECTION_DIR.with(|slot| *slot.borrow_mut() = dir);
}

fn pending_marker_path(actor: &SessionActor) -> Option<PathBuf> {
    #[cfg(test)]
    {
        let _ = actor;
        PENDING_PROJECTION_DIR.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|dir| dir.join(PENDING_SWITCH_PROJECTION_FILE))
        })
    }
    #[cfg(not(test))]
    {
        Some(
            crate::session::persistence::session_dir(&actor.session_info)
                .join(PENDING_SWITCH_PROJECTION_FILE),
        )
    }
}

impl SessionActor {
    pub(super) fn consume_legacy_switch_marker(&self) {
        if let Some(path) = pending_marker_path(self)
            && let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "failed to remove legacy switch marker");
        }
    }
}

/// Server-side Messages search replaces these two bridge declarations.
pub(crate) const MESSAGES_BRIDGE_TOOL_NAMES: &[&str] = &["search_tool", "use_tool"];

pub(crate) fn messages_bridge_strip_names(
    backend: &xai_grok_sampling_types::ApiBackend,
    supports_search_tool: bool,
) -> &'static [&'static str] {
    if *backend == xai_grok_sampling_types::ApiBackend::Messages && supports_search_tool {
        MESSAGES_BRIDGE_TOOL_NAMES
    } else {
        &[]
    }
}
