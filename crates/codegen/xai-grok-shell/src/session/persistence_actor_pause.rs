//! Test-only pause point in the persistence actor loop.
//! A test parks one session's actor right before it applies a chosen message, so another writer can be raced
//! against that message deterministically. Keyed by session id so parallel tests do not see each other's arms.

use super::PersistenceMsg;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use tokio::sync::oneshot;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PauseBefore {
    NativeFormLatch,
    ManualTitleRenamed,
    ResetTitleToAuto,
    Flush,
}

impl PauseBefore {
    fn matches(self, msg: &PersistenceMsg) -> bool {
        matches!(
            (self, msg),
            (Self::NativeFormLatch, PersistenceMsg::NativeFormLatch(_))
                | (Self::ManualTitleRenamed, PersistenceMsg::ManualTitleRenamed(_))
                | (Self::ResetTitleToAuto, PersistenceMsg::ResetTitleToAuto)
                | (Self::Flush, PersistenceMsg::Flush)
        )
    }
}

struct Armed {
    point: PauseBefore,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

static ARMED: LazyLock<Mutex<HashMap<String, Armed>>> = LazyLock::new(Default::default);

/// `reached` fires once the actor is parked; dropping or sending on `release` lets it continue.
pub(crate) struct PauseHandle {
    pub(crate) reached: oneshot::Receiver<()>,
    pub(crate) release: oneshot::Sender<()>,
}

/// Arms a one-shot pause for the next matching message of `session_id`.
pub(crate) fn arm(session_id: &str, point: PauseBefore) -> PauseHandle {
    let (reached_tx, reached_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    ARMED.lock().unwrap().insert(
        session_id.to_owned(),
        Armed {
            point,
            reached: reached_tx,
            release: release_rx,
        },
    );
    PauseHandle {
        reached: reached_rx,
        release: release_tx,
    }
}

pub(super) async fn maybe_pause(session_id: &str, msg: &PersistenceMsg) {
    let armed = {
        let mut map = ARMED.lock().unwrap();
        match map.get(session_id) {
            Some(armed) if armed.point.matches(msg) => map.remove(session_id),
            _ => None,
        }
    };
    if let Some(armed) = armed {
        let _ = armed.reached.send(());
        let _ = armed.release.await;
    }
}
