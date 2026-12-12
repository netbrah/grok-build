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
//! 3. If the sync task's FIFO closes first, it waits for the late registration at most [`EXIT_WAIT`] and then exits
//!    with a warning (residual `LRS_res_forkRegTimeout`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// Upper bound on how long a fork child's first sync waits for the fork registration.
pub(crate) const REGISTRATION_WAIT: Duration = Duration::from_secs(5);

/// Slack on top of the derived request bound in [`EXIT_WAIT`] (scheduling, TLS, DNS).
const EXIT_WAIT_SLACK: Duration = Duration::from_secs(10);

/// Upper bound on how long a closing sync task waits for a late fork registration before it gives up and exits.
///
/// The registration is one `PUT /sessions/{id}` through the backend client, so it ends within the longest the client
/// can take: each attempt is capped by `DEFAULT_TIMEOUT` (client.rs, per request in `send_with_auth`), the auth retry
/// middleware attempts the request `1 + AUTH_RETRY_MAX_RETRIES` times (xai-grok-http `with_auth_retry`), and the
/// connect timeout is `CONNECT_TIMEOUT` (client.rs). Auth resolution (`auth_header_map().await` at the top of
/// `send_with_auth`, client.rs) runs before that per-request timeout is attached and has no timeout of its own, so it is
/// not part of the derivation. The same holds for `refresh_after_unauthorized().await` after a 401
/// (`xai-grok-auth` retry middleware, retry_middleware.rs). This is a wall-clock bound on the whole registration
/// future, so if a hung token refresh stalls it at either point, the wait expires and the task exits with a warning
/// (the documented `LRS_res_forkRegTimeout` residual). 2 x 30s + 10s + 10s slack = 80s.
pub(crate) const EXIT_WAIT: Duration = Duration::from_secs(
    (1 + xai_grok_http::AUTH_RETRY_MAX_RETRIES as u64)
        * crate::remote::client::DEFAULT_TIMEOUT.as_secs()
        + crate::remote::client::CONNECT_TIMEOUT.as_secs()
        + EXIT_WAIT_SLACK.as_secs(),
);

/// R5-N2: an entry stays here until its registration task ends (the `Registration` guard is dropped). A registration
/// that hangs therefore leaves its entry behind, and a later child sync for the same id in this process would wait the
/// full [`REGISTRATION_WAIT`]. Fork ids are fresh per fork, so this is a low-risk residual; there is no expiry here.
static PENDING: LazyLock<Mutex<HashMap<String, watch::Sender<bool>>>> =
    LazyLock::new(Default::default);

/// Locks the map, ignoring poison: the map stays consistent (every critical section is a single insert, get or remove),
/// and a panic here would abort the process when it happens inside `Registration::drop` during unwinding.
fn pending() -> std::sync::MutexGuard<'static, HashMap<String, watch::Sender<bool>>> {
    PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Held by the fork registration task; dropping it (success, error or panic) marks the registration finished.
pub(crate) struct Registration {
    session_id: String,
    done: watch::Sender<bool>,
}

/// Records a pending registration for `session_id`. Call before spawning the registration task.
pub(crate) fn begin(session_id: &str) -> Registration {
    let (done, _) = watch::channel(false);
    pending()
        .insert(session_id.to_owned(), done.clone());
    Registration {
        session_id: session_id.to_owned(),
        done,
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.done.send(true);
        let mut pending = pending();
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
    let Some(mut done) = pending().get(session_id).map(watch::Sender::subscribe)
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
        assert!(!pending().contains_key("fork-barrier-finish"));
    }

    /// N1: a panic while the map lock is held must not make `begin`, `wait` or `Registration::drop` panic
    /// (a panic inside `drop` while unwinding aborts the process).
    #[tokio::test]
    async fn poisoned_map_lock_does_not_break_begin_wait_or_drop() {
        let poisoner = std::thread::spawn(|| {
            let _guard = PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            panic!("poison the fork barrier map");
        });
        assert!(poisoner.join().is_err());
        assert!(PENDING.is_poisoned(), "the test must actually poison the lock");
        let registration = begin("fork-barrier-poisoned");
        let waiter = wait("fork-barrier-poisoned", Duration::from_secs(5));
        let (outcome, ()) = tokio::join!(waiter, async { drop(registration) });
        assert!(matches!(outcome, Wait::Clear));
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
