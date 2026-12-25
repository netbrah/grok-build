//! Compaction cuts count entries from one. Replay cursors are opaque entry IDs.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::affinity::ReplayAffinity;
use crate::frame::CasBlobRef;

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum CompactionError {
    #[error("cut outside the branch")]
    InvalidCut,
    #[error("tool pair outside the branch or out of order")]
    InvalidPair,
    #[error("cut separates a tool call and its result")]
    SplitPair,
    #[error("invalid compaction blob or missing replay metadata")]
    InvalidCheckpoint,
    #[error("replay cursor does not identify a unique branch entry")]
    InvalidCursor,
    #[error("prefix binding watermark exhausted")]
    WatermarkExhausted,
    #[error("compaction was cancelled while the request was in flight")]
    Cancelled,
    #[error("branch or rewrite sequence changed during compaction")]
    StaleSnapshot,
}

/// Advance to the first safe cut at or after `candidate`. Each pair contains
/// the one-based positions of a tool call and its result in the current branch.
pub fn carry_cut(
    branch_len: u64,
    candidate: u64,
    pairs: &[(u64, u64)],
) -> Result<u64, CompactionError> {
    if candidate == 0 || candidate > branch_len {
        return Err(CompactionError::InvalidCut);
    }
    let mut cut = candidate;
    loop {
        let previous = cut;
        for &(call, result) in pairs {
            if call == 0 || call >= result || result > branch_len {
                return Err(CompactionError::InvalidPair);
            }
            if call <= cut && cut < result {
                cut = result;
            }
        }
        // Unsorted overlaps can expose an earlier pair. Every advancing
        // pass consumes at least one previously unreached result position.
        if previous == cut {
            return Ok(cut);
        }
    }
}

/// A committed cut must already be safe. Moving it would discard raw entries
/// the stored summary never covered.
pub fn validate_cut(
    branch_len: u64,
    cut: u64,
    pairs: &[(u64, u64)],
) -> Result<(), CompactionError> {
    if carry_cut(branch_len, cut, pairs)? != cut {
        return Err(CompactionError::SplitPair);
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionCommitted {
    /// Position at publication. Replay resolves IDs on the selected ancestry.
    pub base_seq: u64,
    pub canonical_through_entry_id: u64,
    pub source_binding: ReplayAffinity,
    pub canonical_summary_blob: Option<CasBlobRef>,
    pub native_compaction_blob: Option<CasBlobRef>,
    pub provider_replay_through_entry_id: Option<u64>,
}

impl CompactionCommitted {
    pub fn validate_shape(&self) -> Result<(), CompactionError> {
        let native = self.native_compaction_blob.as_ref();
        let canonical = self.canonical_summary_blob.as_ref();
        if self.base_seq == 0
            || !self.source_binding.is_complete()
            || self.canonical_through_entry_id == 0
            || self.provider_replay_through_entry_id == Some(0)
            || (native.is_none() && canonical.is_none())
            || native.is_some() != self.provider_replay_through_entry_id.is_some()
            || native.is_some_and(|blob| !blob.is_valid())
            || canonical.is_some_and(|blob| !blob.is_valid())
        {
            return Err(CompactionError::InvalidCheckpoint);
        }
        Ok(())
    }
}

fn cursor_end(
    branch: &[u64],
    pairs: &[(u64, u64)],
    through: u64,
) -> Result<usize, CompactionError> {
    let index = branch
        .iter()
        .position(|&id| id == through)
        .ok_or(CompactionError::InvalidCursor)?;
    let end = index + 1;
    if through == 0 || branch[end..].contains(&through) {
        return Err(CompactionError::InvalidCursor);
    }
    validate_cut(branch.len() as u64, end as u64, pairs)?;
    Ok(end)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Projection<'a> {
    pub blob: Option<&'a CasBlobRef>,
    /// Exact entry ID covered by the selected blob, or zero for raw replay.
    pub through: u64,
    pub tail: &'a [u64],
}

/// History is in commit order. The caller supplies blob availability for this read.
pub fn project<'a>(
    branch: &'a [u64],
    pairs: &[(u64, u64)],
    history: &'a [CompactionCommitted],
    target: &ReplayAffinity,
    readable: impl Fn(&CasBlobRef) -> bool,
) -> Result<Projection<'a>, CompactionError> {
    for checkpoint in history.iter().rev() {
        let native = checkpoint
            .native_compaction_blob
            .as_ref()
            .filter(|_| checkpoint.source_binding.opaque_compatible(target))
            .zip(checkpoint.provider_replay_through_entry_id);
        let canonical = checkpoint
            .canonical_summary_blob
            .as_ref()
            .map(|blob| (blob, checkpoint.canonical_through_entry_id));
        for (blob, through) in [native, canonical].into_iter().flatten() {
            let end = match cursor_end(branch, pairs, through) {
                Ok(end) => end,
                Err(CompactionError::InvalidCursor | CompactionError::SplitPair) => continue,
                Err(error) => return Err(error),
            };
            if blob.is_valid() && readable(blob) {
                return Ok(Projection {
                    blob: Some(blob),
                    through,
                    tail: &branch[end..],
                });
            }
        }
    }
    Ok(Projection {
        blob: None,
        through: 0,
        tail: branch,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trigger {
    Manual,
    Auto,
}

impl Trigger {
    pub fn pre_compact(self, hook_blocked: bool) -> bool {
        self == Self::Auto || !hook_blocked
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShakeOverlayCommitted {
    pub entry_id: u64,
    pub prefix_binding: u64,
}

/// Reduce one tool result by reference, preserving the canonical branch.
pub fn shake(
    prefix_binding: u64,
    tool_result_entry_id: u64,
) -> Result<ShakeOverlayCommitted, CompactionError> {
    Ok(ShakeOverlayCommitted {
        entry_id: tool_result_entry_id,
        prefix_binding: prefix_binding
            .checked_add(1)
            .ok_or(CompactionError::WatermarkExhausted)?,
    })
}

#[derive(Clone, Copy, Debug)]
pub struct PrefixCache<'a> {
    pub prefix: &'a [u8],
    pub tools: &'a [u8],
    pub ttl_seconds: u64,
    pub vertex: bool,
}

impl PrefixCache<'_> {
    pub fn reusable(&self, prefix: &[u8], tools: &[u8]) -> bool {
        !self.vertex && self.ttl_seconds > 60 && self.prefix == prefix && self.tools == tools
    }
}

/// A head revision advances even if a rewind returns to the same entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub head: u64,
    pub head_revision: u64,
    pub rewrite_seq: u64,
    pub stop_generation: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Attempt<'a> {
    pub snapshot: Snapshot,
    pub canonical_through_entry_id: u64,
    pub source_binding: &'a ReplayAffinity,
}

#[derive(Debug)]
pub enum Response {
    Summary(Box<CompactionCommitted>),
    WarmError,
    WarmToolCall,
}

impl Response {
    /// A warm miss (`None`) permits a cold pass only on the same snapshot.
    pub fn finish(
        self,
        attempt: Attempt<'_>,
        current: Snapshot,
        branch: &[u64],
        pairs: &[(u64, u64)],
    ) -> Result<Option<CompactionCommitted>, CompactionError> {
        if attempt.snapshot.stop_generation != current.stop_generation {
            return Err(CompactionError::Cancelled);
        }
        if attempt.snapshot != current || branch.last() != Some(&current.head) {
            return Err(CompactionError::StaleSnapshot);
        }
        match self {
            Self::Summary(checkpoint) => {
                checkpoint.validate_shape()?;
                if checkpoint.source_binding != *attempt.source_binding
                    || checkpoint.canonical_through_entry_id != attempt.canonical_through_entry_id
                    || cursor_end(branch, pairs, checkpoint.canonical_through_entry_id)? as u64
                        != checkpoint.base_seq
                {
                    return Err(CompactionError::InvalidCheckpoint);
                }
                if let Some(through) = checkpoint.provider_replay_through_entry_id {
                    cursor_end(branch, pairs, through)?;
                }
                Ok(Some(*checkpoint))
            }
            Self::WarmError | Self::WarmToolCall => Ok(None),
        }
    }
}

/// Expiry permits the next turn but never reopens the old generation.
pub fn can_leave_drain(worker_settled: bool, elapsed_seconds: u64) -> bool {
    worker_settled || elapsed_seconds >= 5
}

/// Carry the recent pass verbatim into the merged cold summary.
pub fn cold_summary(older: &str, recent: &str) -> String {
    format!("{older}\n<recent-state-anchor>\n{recent}\n</recent-state-anchor>")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRANCH: &[u64] = &[10, 70, 30, 40, 20, 60];
    const PAIRS: &[(u64, u64)] = &[(2, 3)];

    const SNAPSHOT: Snapshot = Snapshot {
        head: 60,
        head_revision: 6,
        rewrite_seq: 1,
        stop_generation: 2,
    };

    fn source() -> ReplayAffinity {
        ReplayAffinity {
            provider_id: "provider".into(),
            wire: crate::Wire::Responses,
            endpoint_origin: "direct".into(),
            wire_model_id: "model".into(),
            account_scope: "team".into(),
            enc_affinity_pin: "pin".into(),
            responses_framing: "standard".into(),
            thinking_enabled: true,
            replay_affecting_betas: Default::default(),
        }
    }

    fn remote() -> CompactionCommitted {
        CompactionCommitted {
            base_seq: 3,
            canonical_through_entry_id: 30,
            source_binding: source(),
            canonical_summary_blob: None,
            native_compaction_blob: Some(CasBlobRef::new(b"opaque")),
            provider_replay_through_entry_id: Some(40),
        }
    }

    #[test]
    fn carry_stops_at_first_safe_cut_even_for_unsorted_overlaps() {
        let pairs = [(6, 8), (4, 7), (2, 5), (9, 10)];
        for (candidate, expected) in [(1, 1), (2, 8), (5, 8), (8, 8), (9, 10), (10, 10)] {
            assert_eq!(carry_cut(10, candidate, &pairs), Ok(expected));
            assert_eq!(validate_cut(10, expected, &pairs), Ok(()));
        }
        assert_eq!(validate_cut(6, 2, PAIRS), Err(CompactionError::SplitPair));
    }

    #[test]
    fn invalid_candidates_and_pairs_are_rejected_even_outside_the_cut() {
        for cut in [0, 7, u64::MAX] {
            assert_eq!(carry_cut(6, cut, PAIRS), Err(CompactionError::InvalidCut));
        }
        for pair in [(0, 1), (4, 4), (4, 3), (5, 7)] {
            assert_eq!(carry_cut(6, 1, &[pair]), Err(CompactionError::InvalidPair));
        }
    }

    #[test]
    fn mismatch_or_missing_bytes_fall_back_to_older_then_raw() {
        let local = CompactionCommitted {
            base_seq: 1,
            canonical_through_entry_id: 10,
            source_binding: source(),
            canonical_summary_blob: Some(CasBlobRef::new(b"summary")),
            native_compaction_blob: None,
            provider_replay_through_entry_id: None,
        };
        let history = [local, remote()];
        let native = project(BRANCH, PAIRS, &history, &source(), |_| true).unwrap();
        assert_eq!(native.blob, history[1].native_compaction_blob.as_ref());
        assert_eq!((native.through, native.tail), (40, &BRANCH[4..]));
        for target in [
            ReplayAffinity {
                account_scope: "other".into(),
                ..source()
            },
            ReplayAffinity {
                endpoint_origin: "other".into(),
                ..source()
            },
            ReplayAffinity {
                enc_affinity_pin: "other".into(),
                ..source()
            },
            ReplayAffinity {
                thinking_enabled: false,
                ..source()
            },
        ] {
            let summary = project(BRANCH, PAIRS, &history, &target, |_| true).unwrap();
            assert_eq!(summary.blob, history[0].canonical_summary_blob.as_ref());
            assert_eq!((summary.through, summary.tail), (10, &BRANCH[1..]));
            let raw = project(BRANCH, PAIRS, &history[1..], &target, |_| true).unwrap();
            assert_eq!((raw.blob, raw.through, raw.tail), (None, 0, BRANCH));
        }
        let raw = project(BRANCH, PAIRS, &history, &source(), |_| false).unwrap();
        assert_eq!((raw.blob, raw.through, raw.tail), (None, 0, BRANCH));
    }

    #[test]
    fn native_and_canonical_cursors_are_independent_on_a_dual_checkpoint() {
        let dual = CompactionCommitted {
            canonical_summary_blob: Some(CasBlobRef::new(b"portable")),
            ..remote()
        };
        for unavailable in [70, 42, 0] {
            let history = [CompactionCommitted {
                provider_replay_through_entry_id: Some(unavailable),
                ..dual.clone()
            }];
            let local = project(BRANCH, PAIRS, &history, &source(), |_| true).unwrap();
            assert_eq!(local.blob, dual.canonical_summary_blob.as_ref());
            assert_eq!((local.through, local.tail), (30, &BRANCH[3..]));

            let history = [CompactionCommitted {
                canonical_through_entry_id: unavailable,
                ..dual.clone()
            }];
            let native = project(BRANCH, PAIRS, &history, &source(), |_| true).unwrap();
            assert_eq!(native.blob, dual.native_compaction_blob.as_ref());
            assert_eq!((native.through, native.tail), (40, &BRANCH[4..]));
        }
        let history = [dual];
        let local = project(BRANCH, PAIRS, &history, &source(), |blob| {
            Some(blob) == history[0].canonical_summary_blob.as_ref()
        })
        .unwrap();
        assert_eq!(local.through, 30);
        for branch in [&[10, 70, 30, 41][..], &[10, 70, 30, 40, 40]] {
            let local = project(branch, PAIRS, &history, &source(), |_| true).unwrap();
            assert_eq!((local.through, local.tail), (30, &branch[3..]));
        }
        let branch = [10, 80, 90, 41];
        let raw = project(&branch, &[], &history, &source(), |_| true).unwrap();
        assert_eq!((raw.through, raw.tail), (0, &branch[..]));
    }

    #[test]
    fn publication_checks_both_cuts_and_the_issued_provenance() {
        let binding = source();
        let issued = Attempt {
            snapshot: SNAPSHOT,
            canonical_through_entry_id: 30,
            source_binding: &binding,
        };
        let publish = |checkpoint| {
            Response::Summary(Box::new(checkpoint)).finish(issued, SNAPSHOT, BRANCH, PAIRS)
        };
        assert_eq!(publish(remote()), Ok(Some(remote())));
        for (id, expected) in [
            (None, CompactionError::InvalidCheckpoint),
            (Some(42), CompactionError::InvalidCursor),
            (Some(70), CompactionError::SplitPair),
        ] {
            let invalid = CompactionCommitted {
                provider_replay_through_entry_id: id,
                ..remote()
            };
            assert_eq!(publish(invalid), Err(expected));
        }
        for invalid in [
            CompactionCommitted {
                base_seq: 1,
                ..remote()
            },
            CompactionCommitted {
                base_seq: 1,
                canonical_through_entry_id: 10,
                ..remote()
            },
            CompactionCommitted {
                source_binding: ReplayAffinity {
                    account_scope: "other".into(),
                    ..source()
                },
                ..remote()
            },
        ] {
            assert_eq!(publish(invalid), Err(CompactionError::InvalidCheckpoint));
        }
        assert_eq!(
            Response::Summary(Box::new(remote())).finish(issued, SNAPSHOT, BRANCH, &[(3, 5)]),
            Err(CompactionError::SplitPair)
        );
    }

    #[test]
    fn manual_hook_block_and_shake_watermark() {
        assert!(!Trigger::Manual.pre_compact(true));
        assert!(Trigger::Auto.pre_compact(true));
        assert!(Trigger::Manual.pre_compact(false));
        let overlay = shake(1, 30).unwrap();
        assert_eq!((overlay.entry_id, overlay.prefix_binding), (30, 2));
        assert_eq!(
            shake(u64::MAX, 30),
            Err(CompactionError::WatermarkExhausted)
        );
    }

    #[test]
    fn only_current_attempts_may_publish_or_fall_back_to_cold() {
        let binding = source();
        let issued = Attempt {
            snapshot: SNAPSHOT,
            canonical_through_entry_id: 30,
            source_binding: &binding,
        };
        for response in [Response::WarmError, Response::WarmToolCall] {
            assert_eq!(response.finish(issued, SNAPSHOT, BRANCH, PAIRS), Ok(None));
        }
        for current in [
            Snapshot {
                head_revision: 8,
                ..SNAPSHOT
            },
            Snapshot {
                head: 20,
                ..SNAPSHOT
            },
            Snapshot {
                rewrite_seq: 2,
                ..SNAPSHOT
            },
        ] {
            assert_eq!(
                Response::Summary(Box::new(remote())).finish(issued, current, BRANCH, PAIRS),
                Err(CompactionError::StaleSnapshot)
            );
        }
        assert!(can_leave_drain(true, 0));
        assert!(!can_leave_drain(false, 4));
        assert!(can_leave_drain(false, 5));
        let stopped = Snapshot {
            stop_generation: 3,
            ..SNAPSHOT
        };
        assert_eq!(
            Response::Summary(Box::new(remote())).finish(issued, stopped, BRANCH, PAIRS),
            Err(CompactionError::Cancelled)
        );
    }

    #[test]
    fn warm_reuse_requires_a_fresh_exact_hit_and_cold_merge_keeps_recent_state() {
        let cache = PrefixCache {
            prefix: b"p",
            tools: b"t",
            ttl_seconds: 61,
            vertex: false,
        };
        assert!(cache.reusable(b"p", b"t"));
        assert!(!cache.reusable(b"P", b"t"));
        assert!(!cache.reusable(b"p", b"t2"));
        assert!(
            !PrefixCache {
                ttl_seconds: 60,
                ..cache
            }
            .reusable(b"p", b"t")
        );
        assert!(
            !PrefixCache {
                vertex: true,
                ..cache
            }
            .reusable(b"p", b"t")
        );
        assert_eq!(
            cold_summary("older", "state\nnext"),
            "older\n<recent-state-anchor>\nstate\nnext\n</recent-state-anchor>"
        );
    }
}
