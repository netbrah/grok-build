//! One monotonic budget per admitted attempt. Queue time and wait timeouts
//! belong to the coordinator and never arm this clock.

use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(super) struct WorkerClock {
    admitted: Instant,
    remaining: Duration,
    last_quarter: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TimeEvent {
    Reminder { deadline: Instant },
    Expired,
}

impl WorkerClock {
    pub(super) fn new(limit_ms: Option<u64>, restored_ms: Option<u64>) -> Option<Self> {
        let limit = limit_ms.filter(|ms| *ms > 0)?;
        Some(Self {
            admitted: Instant::now(),
            remaining: Duration::from_millis(restored_ms.unwrap_or(limit).min(limit)),
            last_quarter: Duration::from_millis(limit) / 4,
        })
    }

    fn remaining(self) -> Duration {
        self.remaining.saturating_sub(self.admitted.elapsed())
    }

    pub(super) fn remaining_ms(self) -> u64 {
        u64::try_from(self.remaining().as_millis()).unwrap_or(u64::MAX)
    }

    /// Recheck the clock after waking. A delayed poll at or beyond expiry
    /// must skip the reminder, even if its timer was armed first.
    pub(super) fn arm(
        self,
        stopped: CancellationToken,
        mut fire: impl FnMut(TimeEvent) + Send + 'static,
    ) {
        if self.remaining().is_zero() {
            if !stopped.is_cancelled() {
                fire(TimeEvent::Expired);
            }
            return;
        }
        tokio::spawn(async move {
            let mut reminded = false;
            loop {
                let remaining = self.remaining();
                if stopped.is_cancelled() {
                    return;
                }
                if remaining.is_zero() {
                    fire(TimeEvent::Expired);
                    return;
                }
                if !reminded && remaining <= self.last_quarter {
                    reminded = true;
                    if let Some(deadline) = self.admitted.checked_add(self.remaining) {
                        fire(TimeEvent::Reminder { deadline });
                    }
                    continue;
                }
                let delay = if reminded {
                    remaining
                } else {
                    remaining - self.last_quarter
                };
                tokio::select! {
                    biased;
                    _ = stopped.cancelled() => return,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    async fn advance(ms: u64) {
        tokio::time::advance(Duration::from_millis(ms)).await;
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reminder_and_expiry_use_the_original_budget_on_revival() {
        assert!(WorkerClock::new(None, Some(999)).is_none());
        assert!(WorkerClock::new(Some(0), None).is_none());
        let clock = WorkerClock::new(Some(1_000), Some(400)).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        clock.arm(CancellationToken::new(), move |event| {
            tx.send(event).unwrap()
        });
        tokio::task::yield_now().await;
        advance(149).await;
        assert_eq!(clock.remaining_ms(), 251);
        assert!(rx.try_recv().is_err());
        advance(1).await;
        assert_eq!(
            rx.try_recv(),
            Ok(TimeEvent::Reminder {
                deadline: Instant::now() + Duration::from_millis(250),
            })
        );
        advance(249).await;
        assert!(rx.try_recv().is_err());
        advance(1).await;
        assert_eq!(rx.try_recv(), Ok(TimeEvent::Expired));
        assert_eq!(clock.remaining_ms(), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_skips_late_reminders_and_stop_fences_old_callbacks() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let stopped = CancellationToken::new();
        WorkerClock::new(Some(100), None)
            .unwrap()
            .arm(stopped.clone(), |_| panic!("stopped"));
        stopped.cancel();
        WorkerClock::new(Some(100), None)
            .unwrap()
            .arm(CancellationToken::new(), move |e| tx.send(e).unwrap());
        advance(100).await;
        assert_eq!(rx.try_recv(), Ok(TimeEvent::Expired));
        assert!(rx.try_recv().is_err());
        let clock = WorkerClock::new(Some(100), Some(0)).unwrap();
        assert_eq!(clock.remaining_ms(), 0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        clock.arm(CancellationToken::new(), move |event| {
            tx.send(event).unwrap()
        });
        assert_eq!(rx.try_recv(), Ok(TimeEvent::Expired));
        assert_eq!(
            WorkerClock::new(Some(100), Some(500))
                .unwrap()
                .remaining_ms(),
            100
        );
    }
}
