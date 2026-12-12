//! Orders a fork's backend registration before the child's own metadata writes.
//!
//! The backend replaces session metadata on every PUT /sessions/{id} and POST /sessions/{id}/data, so the last
//! writer wins. `fork_session` registers the child from a spawned task (fork.rs) with the copy-time
//! `nativeFormLatch`; the child's `RemoteSync` posts the live one. If the registration landed last it would
//! replace the live latch. Two steps keep the live session authoritative:
//! 1. The child's sync task waits for a pending registration before its first write (bounded by
//!    [`REGISTRATION_WAIT`], so a slow backend cannot stall the child).
//! 2. If that wait expires, the sync task re-upserts its live metadata once the registration finishes, because
//!    only a write that starts after the registration completed is ordered after it.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// Upper bound on how long a fork child's first sync waits for the fork registration.
pub(crate) const REGISTRATION_WAIT: Duration = Duration::from_secs(5);

static PENDING: LazyLock<Mutex<HashMap<String, watch::Sender<bool>>>> =
    LazyLock::new(Default::default);

/// Held by the fork registration task; dropping it (success, error or panic) marks the registration finished.
pub(crate) struct Registration {
    session_id: String,
    done: watch::Sender<bool>,
}

/// Records a pending registration for `session_id`. Call before spawning the registration task.
pub(crate) fn begin(session_id: &str) -> Registration {
    let (done, _) = watch::channel(false);
    PENDING
        .lock()
        .unwrap()
        .insert(session_id.to_owned(), done.clone());
    Registration {
        session_id: session_id.to_owned(),
        done,
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.done.send(true);
        let mut pending = PENDING.lock().unwrap();
        if pending
            .get(&self.session_id)
            .is_some_and(|current| current.same_channel(&self.done))
        {
            pending.remove(&self.session_id);
        }
    }
}

/// Outcome of waiting for a fork registration.
pub(crate) enum Wait {
    /// No registration pending, or it finished in time.
    Clear,
    /// The wait expired; the receiver fires when the late registration finishes.
    Expired(watch::Receiver<bool>),
}

/// Waits up to `limit` for a pending registration of `session_id`.
pub(crate) async fn wait(session_id: &str, limit: Duration) -> Wait {
    let Some(mut done) = PENDING.lock().unwrap().get(session_id).map(watch::Sender::subscribe)
    else {
        return Wait::Clear;
    };
    let in_time = tokio::time::timeout(limit, finished(&mut done)).await.is_ok();
    if in_time {
        Wait::Clear
    } else {
        Wait::Expired(done)
    }
}

/// Resolves when a late registration finishes (or its sender is gone).
pub(crate) async fn finished(done: &mut watch::Receiver<bool>) {
    let _ = done.wait_for(|finished| *finished).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wait_is_clear_without_registration_and_after_finish() {
        assert!(matches!(
            wait("fork-barrier-none", Duration::from_millis(10)).await,
            Wait::Clear
        ));
        let registration = begin("fork-barrier-finish");
        let waiter = wait("fork-barrier-finish", Duration::from_secs(5));
        let (outcome, ()) = tokio::join!(waiter, async { drop(registration) });
        assert!(matches!(outcome, Wait::Clear));
        assert!(!PENDING.lock().unwrap().contains_key("fork-barrier-finish"));
    }

    #[tokio::test]
    async fn expired_wait_fires_when_late_registration_finishes() {
        let registration = begin("fork-barrier-late");
        let Wait::Expired(mut done) = wait("fork-barrier-late", Duration::from_millis(20)).await
        else {
            panic!("wait must expire while the registration is pending");
        };
        drop(registration);
        tokio::time::timeout(Duration::from_secs(1), finished(&mut done))
            .await
            .expect("late finish is observed");
    }
}
