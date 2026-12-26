//! Compaction configuration and runtime state for the session actor.

use std::cell::Cell;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Auto-compaction is gated whenever `auto_compact_suppressed` is not [`SUPPRESS_NONE`].
pub(crate) const SUPPRESS_NONE: u8 = 0;
/// Resolvable failure (`other`): suppressed for the current turn, then cleared at the next turn start so compaction self-heals once the cause clears.
pub(crate) const SUPPRESS_TURN: u8 = 1;
/// Fatal failure (size/schema) retrying can never fix: survives turn boundaries.
/// Cleared only when the context budget changes: a successful compaction, a rewind (context shrank), or a model switch (a larger window may now fit).
pub(crate) const SUPPRESS_STICKY: u8 = 2;
/// Credit block: suppress until a model `200` (credits aren't client-observable).
/// Survives turns; context changes can't fix it.
/// Token refresh must not clear this.
pub(crate) const SUPPRESS_UNTIL_SUCCESS: u8 = 3;
/// Auth-expired auto-compact: suppress until login/token refresh, not until 200.
/// Waiting for a sample deadlocks when context is already over the window.
pub(crate) const SUPPRESS_AUTH: u8 = 4;

#[derive(Clone, Debug)]
pub(crate) struct PreviousModelInfo {
    pub model_slug: String,
    pub context_window: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StopGeneration(u64);

#[derive(Debug, Default)]
struct StopState {
    generation: StopGeneration,
    token: CancellationToken,
}

/// The store can order admission against Stop without crossing the shell mailbox.
#[derive(Clone, Debug)]
pub(crate) struct StopTicket {
    owner: Arc<parking_lot::Mutex<StopState>>,
    generation: StopGeneration,
    token: CancellationToken,
}

impl StopTicket {
    pub(crate) fn generation(&self) -> u64 {
        self.generation.0
    }

    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub(crate) fn is_current(&self) -> bool {
        self.with_current(|| ()).is_some()
    }

    /// Only synchronous admission belongs here. Await the receipt after releasing the lock.
    pub(crate) fn with_current<T>(&self, admit: impl FnOnce() -> T) -> Option<T> {
        let current = self.owner.lock();
        (self.generation == current.generation && !self.token.is_cancelled()).then(admit)
    }
}

tokio::task_local! {
    static WORKER_STOP: StopTicket;
}

pub(crate) struct StopWorker {
    ticket: StopTicket,
    settled: tokio_util::sync::DropGuard,
}

impl StopWorker {
    pub(crate) async fn scope<F: Future>(self, future: F) -> F::Output {
        let _settled = self.settled;
        WORKER_STOP.scope(self.ticket, future).await
    }
}

#[derive(Default)]
pub(crate) struct CompactCancelGate {
    owner: Arc<parking_lot::Mutex<StopState>>,
    workers: RefCell<Vec<CancellationToken>>,
}

impl CompactCancelGate {
    pub(crate) fn ticket(&self) -> StopTicket {
        // A resumed worker must never acquire the successor's fresh token.
        if let Ok(Some(ticket)) = WORKER_STOP
            .try_with(|worker| Arc::ptr_eq(&self.owner, &worker.owner).then(|| worker.clone()))
        {
            return ticket;
        }
        let current = self.owner.lock();
        StopTicket {
            owner: self.owner.clone(),
            generation: current.generation,
            token: current.token.clone(),
        }
    }

    /// Register before spawning, so abort-before-first-poll also signals settlement.
    pub(crate) fn worker(&self) -> StopWorker {
        let ticket = self.ticket();
        let settled = CancellationToken::new();
        if ticket.is_current() {
            let mut workers = self.workers.borrow_mut();
            workers.retain(|worker| !worker.is_cancelled());
            workers.push(settled.clone());
        }
        StopWorker {
            ticket,
            settled: settled.drop_guard(),
        }
    }

    pub(crate) fn request_cancel(&self) -> StopDrain {
        let mut current = self.owner.lock();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let old_token = if let Some(next) = current.generation.0.checked_add(1) {
            current.generation = StopGeneration(next);
            std::mem::take(&mut current.token)
        } else {
            // Exhaustion permanently closes admission. Never reuse a generation.
            current.token.cancel();
            current.token.clone()
        };
        drop(current);
        let workers = self.workers.take();
        old_token.cancel();
        StopDrain { deadline, workers }
    }
}

#[derive(Default)]
pub(crate) struct StopDrains {
    active: Option<Arc<StopDrain>>,
}

impl StopDrains {
    pub(crate) fn begin(&mut self, mut drain: StopDrain) {
        if !drain.is_waiting() {
            return;
        }
        if let Some(previous) = self.active.take().filter(|previous| previous.is_waiting()) {
            drain.deadline = previous.deadline;
            drain.workers.extend(previous.workers.iter().cloned());
        }
        self.active = Some(Arc::new(drain));
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.active.as_ref().is_some_and(|drain| drain.is_waiting())
    }

    pub(crate) fn pending(&self) -> Option<Arc<StopDrain>> {
        self.active.clone()
    }

    pub(crate) fn finish(&mut self, settled: &Arc<StopDrain>) {
        self.active.take_if(|current| Arc::ptr_eq(current, settled));
    }
}

pub(crate) struct StopDrain {
    deadline: Instant,
    workers: Vec<CancellationToken>,
}

impl StopDrain {
    fn is_waiting(&self) -> bool {
        Instant::now() < self.deadline && self.workers.iter().any(|w| !w.is_cancelled())
    }

    pub(crate) async fn wait(&self) {
        let _ = tokio::time::timeout_at(self.deadline, async {
            for worker in &self.workers {
                worker.cancelled().await;
            }
        })
        .await;
    }
}

type PrefireResult = Result<(), agent_client_protocol::Error>;
type PrefireHandle = tokio_util::task::AbortOnDropHandle<PrefireResult>;

/// A completed task owns its slot until the receipt has been observed.
#[derive(Default)]
pub(crate) struct PrefireState {
    handle: RefCell<Option<PrefireHandle>>,
    last_automatic: Cell<Option<(xai_chat_state::TurnHead, u64)>>,
}

impl PrefireState {
    /// Multiple overflow checks on the same revision share one automatic attempt.
    pub(crate) fn claim(&self, head: xai_chat_state::TurnHead, generation: u64) -> bool {
        let next = Some((head, generation));
        self.last_automatic.replace(next) != next
    }

    pub(crate) fn has_handle(&self) -> bool {
        self.handle.borrow().is_some()
    }

    pub(crate) fn set_handle(&self, handle: tokio::task::JoinHandle<PrefireResult>) {
        self.handle
            .borrow_mut()
            .get_or_insert(PrefireHandle::new(handle));
    }

    pub(crate) fn take_handle(&self) -> Option<PrefireHandle> {
        self.handle.take()
    }

    /// The prefire can rewrite the head. Join before building the primary request,
    /// including below the auto threshold where the budget gate did not join it.
    pub(crate) async fn finish_before_sample(&self, stop: StopTicket) -> PrefireResult {
        let Some(handle) = self.take_handle() else {
            return Ok(());
        };
        let cancelled = stop.token();
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(crate::session::helpers::session_compact::CompactFailure::cancelled_error()),
            outcome = handle => match outcome {
                Ok(Err(error)) if crate::sampling::error::error_code_from_data(&error) == Some("compact_refused") => Err(error),
                // A speculative failure below the threshold may still allow
                // a normal request, including the parked credential flow.
                _ => Ok(()),
            }
        }
    }
}

pub(crate) struct CompactionConfig {
    /// Context window usage percentage (0-100) at which auto-compact triggers.
    /// `Cell` so the value can be re-resolved at model-switch time without holding `&mut self` on the actor.
    pub threshold_percent: Cell<u8>,
    /// Debug: when set, next auto-compact check triggers unconditionally.
    pub force_compact: Arc<AtomicBool>,
    /// Auto-compaction suppression state (`SUPPRESS_*`) after a deterministic failure; the gates early-return unless `SUPPRESS_NONE`.
    /// Manual `/compact` ignores it.
    pub auto_compact_suppressed: AtomicU8,
    /// Locks the context window when `GROK_DEBUG_CONTEXT_WINDOW` is set.
    pub context_window_override: Option<std::num::NonZeroU64>,
    /// Shared with `SessionHandle::context_window_selection`.
    pub context_window_selection: Arc<AtomicU64>,
    pub count: AtomicU64,
    /// Set at turn end; consumed at next turn start for model-switch compaction.
    /// `Cell` because `SessionActor` is `!Send`.
    pub previous_model: Cell<Option<PreviousModelInfo>>,
    /// The resolved mode; `Segments` carries its detail level inline.
    pub compaction_mode: xai_chat_state::CompactionMode,
    /// When `true`, feed the summarizer the verbatim conversation instead of the lossy rewrite (the retry loop may still fall back).
    pub verbatim_input: bool,
    pub tool_choice: crate::util::config::CompactionToolChoice,
    pub prefire: PrefireState,
    /// Sticky once a forked session releases its inherited prefix under compaction pressure (see `run_compact_inner`), so it stops re-pinning it.
    pub prefix_released: AtomicBool,
    /// User/stop cancel for the current compact generation.
    pub cancel: CompactCancelGate,
}

impl CompactionConfig {
    /// Whether AUTO compaction is suppressed. The single gate shared by every
    /// automatic trigger so a doomed compact request can't re-fire on a
    /// sibling path; manual `/compact` stays exempt.
    pub(crate) fn is_suppressed(&self) -> bool {
        self.auto_compact_suppressed.load(Ordering::Relaxed) != SUPPRESS_NONE
    }
}

#[cfg(test)]
mod stop_generation_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn shared_deadline_releases_queue_but_never_revives_stale_work() {
        let gate = CompactCancelGate::default();
        let first = gate.worker();
        let second = gate.worker();
        let before = gate.ticket();
        assert_eq!(before.with_current(|| 42), Some(42));
        let drain = gate.request_cancel();
        assert!(before.token().is_cancelled());
        let after = gate.ticket();
        assert!(after.is_current());
        assert_eq!(after.generation(), before.generation() + 1);

        tokio::time::advance(Duration::from_millis(4999)).await;
        drop(first);
        assert!(drain.is_waiting());
        assert!(before.with_current(|| panic!("stale admission")).is_none());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!drain.is_waiting());
        drain.wait().await;

        second
            .scope(async {
                let stale = gate.ticket();
                assert!(!stale.is_current());
                assert!(stale.with_current(|| panic!("late install")).is_none());
                assert!(CompactCancelGate::default().ticket().is_current());
            })
            .await;
        assert_eq!(after.with_current(|| 43), Some(43));
    }

    #[tokio::test(start_paused = true)]
    async fn settlement_on_completion_abort_and_panic_wakes_without_grace() {
        let gate = CompactCancelGate::default();
        let done = gate.worker();
        let panic = gate.worker();
        let aborted = tokio::spawn(gate.worker().scope(std::future::pending::<()>()));
        let never_polled = gate.worker().scope(std::future::pending::<()>());
        let start = Instant::now();
        let drain = gate.request_cancel();
        aborted.abort();
        assert!(aborted.await.unwrap_err().is_cancelled());
        drop(never_polled);
        done.scope(async {}).await;
        assert!(drain.is_waiting());
        assert!(
            tokio::spawn(panic.scope(async { panic!("worker") }))
                .await
                .unwrap_err()
                .is_panic()
        );
        drain.wait().await;
        assert_eq!(Instant::now(), start);
        assert!(!drain.is_waiting());
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_stop_does_not_extend_draining() {
        let gate = CompactCancelGate::default();
        let mut drains = StopDrains::default();
        let _a = gate.worker();
        drains.begin(gate.request_cancel());
        tokio::time::advance(Duration::from_secs(4)).await;
        let _b = gate.worker();
        drains.begin(gate.request_cancel());
        assert!(drains.is_waiting());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!drains.is_waiting());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_aborts_a_prefire_already_taken_by_the_primary() {
        let gate = CompactCancelGate::default();
        let prefire = PrefireState::default();
        let worker = gate.worker();
        prefire.set_handle(tokio::spawn(worker.scope(std::future::pending())));
        let wait = prefire.finish_before_sample(gate.ticket());
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("pending prefire completed before Stop"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(!prefire.has_handle());
        let start = Instant::now();
        let drain = gate.request_cancel();
        assert!(wait.await.is_err());
        drain.wait().await;
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test]
    async fn a_finished_prefire_retains_its_refusal_until_the_primary_checks_it() {
        let gate = CompactCancelGate::default();
        let prefire = PrefireState::default();
        let refused = tokio::spawn(async {
            Err(crate::session::helpers::session_compact::CompactFailure::refusal_error())
        });
        let receipt = refused.abort_handle();
        prefire.set_handle(refused);
        while !receipt.is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(prefire.has_handle());
        prefire.set_handle(tokio::spawn(async { Ok(()) }));
        let error = prefire
            .finish_before_sample(gate.ticket())
            .await
            .unwrap_err();
        assert_eq!(
            crate::sampling::error::error_code_from_data(&error),
            Some("compact_refused")
        );
        assert!(!prefire.has_handle());
    }

    #[test]
    fn generation_exhaustion_permanently_closes_admission() {
        let gate = CompactCancelGate::default();
        gate.owner.lock().generation = StopGeneration(u64::MAX);
        let ticket = gate.ticket();
        gate.request_cancel();
        assert!(!ticket.is_current());
        assert!(!gate.ticket().is_current());
        assert_eq!(gate.ticket().generation(), u64::MAX);
    }
}
