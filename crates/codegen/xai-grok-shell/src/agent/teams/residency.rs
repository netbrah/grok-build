//! `V2Residency`: bounded LRU residency controller for opt-in Layer 4A agent teams.
//!
//! Enforces `DEFAULT_MAX_RESIDENT_WORKERS = 4` (`HubAndSpokeReachabilityAndResidencyBound`)
//! and guarantees `ZeroTokenIdlePark`: only idle workers (zero active turns, no parked
//! `PendingKind` approval, no running hook) may be evicted to `IdleParked`.

use std::collections::VecDeque;

/// Default maximum resident team workers per root session before LRU disk-park.
pub const DEFAULT_MAX_RESIDENT_WORKERS: usize = 4;

/// Snapshot of runtime guards determining whether a resident worker can be parked to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerEvictionEligibility {
    pub active_turns: u32,
    pub has_pending_approval: bool,
    pub has_running_hook: bool,
}

impl WorkerEvictionEligibility {
    /// A worker is evictable only when completely idle with no active turn,
    /// no parked `PendingKind` dialog, and no running lifecycle hook.
    pub const fn is_evictable(&self) -> bool {
        self.active_turns == 0 && !self.has_pending_approval && !self.has_running_hook
    }
}

/// Errors produced by [`V2Residency`] when admission cannot satisfy the residency bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResidencyError {
    /// All resident slots are occupied by active/non-evictable workers.
    NoEvictableIdleWorker { cap: usize },
}

impl std::fmt::Display for ResidencyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEvictableIdleWorker { cap } => write!(
                f,
                "resident worker cap ({cap}) reached with no idle evictable worker"
            ),
        }
    }
}

impl std::error::Error for ResidencyError {}

/// Ordered LRU set of resident team worker IDs capped at `max_resident` (default `4`).
/// Front of `order` is least-recently-used; back is most-recently-used.
#[derive(Debug, Clone)]
pub struct V2Residency {
    max_resident: usize,
    order: VecDeque<String>,
}

impl Default for V2Residency {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_RESIDENT_WORKERS)
    }
}

impl V2Residency {
    /// Construct a residency tracker with a cap clamped to at least 1.
    pub fn new(max_resident: usize) -> Self {
        Self {
            max_resident: max_resident.max(1),
            order: VecDeque::new(),
        }
    }

    pub const fn max_resident(&self) -> usize {
        self.max_resident
    }

    /// Update the configured residency cap (clamped to at least 1) without dropping
    /// currently tracked resident workers.
    pub fn set_max_resident(&mut self, max_resident: usize) {
        self.max_resident = max_resident.max(1);
    }

    pub fn resident_count(&self) -> usize {
        self.order.len()
    }

    pub fn is_resident(&self, worker_id: &str) -> bool {
        self.order.iter().any(|id| id == worker_id)
    }

    pub fn resident_ids(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(String::as_str)
    }

    /// Move an already-resident worker to most-recently-used position.
    pub fn touch(&mut self, worker_id: &str) -> bool {
        if let Some(pos) = self.order.iter().position(|id| id == worker_id) {
            if let Some(id) = self.order.remove(pos) {
                self.order.push_back(id);
            }
            true
        } else {
            false
        }
    }

    /// Admit `worker_id` into the resident set, evicting the least-recently-used
    /// idle worker when at `max_resident`.
    ///
    /// Returns `Ok(None)` if already resident or admitted without eviction,
    /// `Ok(Some(evicted_id))` if an idle LRU worker was selected for disk-park,
    /// or `Err(ResidencyError::NoEvictableIdleWorker)` if every resident worker
    /// has an active turn, parked approval, or running hook.
    pub fn admit_or_evict<F>(
        &mut self,
        worker_id: impl Into<String>,
        mut eligibility: F,
    ) -> Result<Option<String>, ResidencyError>
    where
        F: FnMut(&str) -> WorkerEvictionEligibility,
    {
        let worker_id = worker_id.into();
        if self.touch(&worker_id) {
            return Ok(None);
        }
        if self.order.len() < self.max_resident {
            self.order.push_back(worker_id);
            return Ok(None);
        }
        if self.order.len() > self.max_resident {
            return Err(ResidencyError::NoEvictableIdleWorker {
                cap: self.max_resident,
            });
        }
        let Some(evict_pos) = self
            .order
            .iter()
            .position(|candidate| eligibility(candidate).is_evictable())
        else {
            return Err(ResidencyError::NoEvictableIdleWorker {
                cap: self.max_resident,
            });
        };
        let evicted = self.order.remove(evict_pos);
        self.order.push_back(worker_id);
        Ok(evicted)
    }

    /// Evict least-recently-used idle workers until `self.order.len() <= target_len`.
    /// Atomically leaves `self.order` unchanged if fewer idle workers than needed are evictable.
    pub fn evict_to_cap<F>(
        &mut self,
        target_len: usize,
        mut eligibility: F,
    ) -> Result<Vec<String>, ResidencyError>
    where
        F: FnMut(&str) -> WorkerEvictionEligibility,
    {
        if self.order.len() <= target_len {
            return Ok(Vec::new());
        }
        let needed = self.order.len() - target_len;
        let mut evict_indices = Vec::with_capacity(needed);
        for (idx, candidate) in self.order.iter().enumerate() {
            if eligibility(candidate).is_evictable() {
                evict_indices.push(idx);
                if evict_indices.len() == needed {
                    break;
                }
            }
        }
        if evict_indices.len() < needed {
            return Err(ResidencyError::NoEvictableIdleWorker {
                cap: self.max_resident,
            });
        }
        let mut evicted = Vec::with_capacity(needed);
        for idx in evict_indices.into_iter().rev() {
            if let Some(id) = self.order.remove(idx) {
                evicted.push(id);
            }
        }
        evicted.reverse();
        Ok(evicted)
    }

    /// Remove a worker on explicit park or teardown.
    pub fn remove(&mut self, worker_id: &str) -> bool {
        if let Some(pos) = self.order.iter().position(|id| id == worker_id) {
            self.order.remove(pos);
            true
        } else {
            false
        }
    }

    /// Clear all resident slots during team teardown.
    pub fn clear(&mut self) {
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> WorkerEvictionEligibility {
        WorkerEvictionEligibility {
            active_turns: 0,
            has_pending_approval: false,
            has_running_hook: false,
        }
    }

    #[test]
    fn residency_default_cap_is_four_and_evicts_lru_idle_worker() {
        let mut residency = V2Residency::default();
        assert_eq!(residency.max_resident(), DEFAULT_MAX_RESIDENT_WORKERS);
        for id in ["w1", "w2", "w3", "w4"] {
            assert_eq!(residency.admit_or_evict(id, |_| idle()), Ok(None));
        }
        assert_eq!(residency.resident_count(), 4);

        // Touch w1 so w2 becomes least-recently-used.
        assert!(residency.touch("w1"));
        let evicted = residency
            .admit_or_evict("w5", |_| idle())
            .expect("w2 should be evicted");
        assert_eq!(evicted.as_deref(), Some("w2"));
        assert_eq!(residency.resident_count(), 4);
        assert!(!residency.is_resident("w2"));
        assert!(residency.is_resident("w5"));
    }

    #[test]
    fn residency_never_evicts_active_pending_approval_or_hook_workers() {
        let mut residency = V2Residency::default();
        for id in ["w1", "w2", "w3", "w4"] {
            residency.admit_or_evict(id, |_| idle()).unwrap();
        }
        let elig = |id: &str| match id {
            "w1" => WorkerEvictionEligibility {
                active_turns: 1,
                ..idle()
            },
            "w2" => WorkerEvictionEligibility {
                has_pending_approval: true,
                ..idle()
            },
            "w3" => WorkerEvictionEligibility {
                has_running_hook: true,
                ..idle()
            },
            _ => idle(),
        };

        // Only w4 is evictable even though w1..w3 are older in LRU order.
        let evicted = residency.admit_or_evict("w5", elig).unwrap();
        assert_eq!(evicted.as_deref(), Some("w4"));
        assert_eq!(residency.resident_count(), 4);

        // If w5 is also busy, admitting w6 must fail closed rather than violating cap 4.
        let all_busy = |_id: &str| WorkerEvictionEligibility {
            active_turns: 1,
            ..idle()
        };
        assert_eq!(
            residency.admit_or_evict("w6", all_busy),
            Err(ResidencyError::NoEvictableIdleWorker { cap: 4 })
        );
        assert_eq!(residency.resident_count(), 4);
    }

    #[test]
    fn residency_cap_shrink_enforces_bound_via_evict_to_cap_and_rejects_over_cap_admit() {
        let mut residency = V2Residency::new(4);
        for id in ["w1", "w2", "w3", "w4"] {
            residency.admit_or_evict(id, |_| idle()).unwrap();
        }
        residency.set_max_resident(2);

        // Direct admit_or_evict without draining excess must not admit while resident_count > cap.
        assert_eq!(
            residency.admit_or_evict("w5", |_| idle()),
            Err(ResidencyError::NoEvictableIdleWorker { cap: 2 })
        );
        assert_eq!(residency.resident_count(), 4);

        // Atomic rollback when too few idle workers exist to satisfy target_len.
        let busy_three = |id: &str| {
            if matches!(id, "w2" | "w3" | "w4") {
                WorkerEvictionEligibility {
                    active_turns: 1,
                    ..idle()
                }
            } else {
                idle()
            }
        };
        assert_eq!(
            residency.evict_to_cap(2, busy_three),
            Err(ResidencyError::NoEvictableIdleWorker { cap: 2 })
        );
        assert_eq!(
            residency.resident_ids().collect::<Vec<_>>(),
            vec!["w1", "w2", "w3", "w4"]
        );

        // When enough idle workers exist, evict_to_cap drains LRU excess and admit stays <= 2.
        let excess = residency.evict_to_cap(2, |_| idle()).unwrap();
        assert_eq!(excess, vec!["w1", "w2"]);
        let evicted = residency.admit_or_evict("w5", |_| idle()).unwrap();
        assert_eq!(evicted.as_deref(), Some("w3"));
        assert_eq!(residency.resident_count(), 2);
        assert_eq!(
            residency.resident_ids().collect::<Vec<_>>(),
            vec!["w4", "w5"]
        );
    }
}
