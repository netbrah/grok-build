//! Compaction cuts count entries from one. Replay cursors are opaque entry IDs.

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    pub base_seq: u64,
    pub canonical_summary_blob: Option<CasBlobRef>,
    pub native_compaction_blob: Option<CasBlobRef>,
    pub provider_replay_through_entry_id: Option<u64>,
}

impl CompactionCommitted {
    pub fn validate_shape(&self) -> Result<(), CompactionError> {
        let native = self.native_compaction_blob.as_ref();
        let canonical = self.canonical_summary_blob.as_ref();
        if self.base_seq == 0
            || (native.is_none() && canonical.is_none())
            || native.is_some() != self.provider_replay_through_entry_id.is_some()
            || native.is_some_and(|blob| !blob.is_valid())
            || canonical.is_some_and(|blob| !blob.is_valid())
        {
            return Err(CompactionError::InvalidCheckpoint);
        }
        Ok(())
    }

    fn validate_on_branch(
        &self,
        branch: &[u64],
        pairs: &[(u64, u64)],
    ) -> Result<Option<usize>, CompactionError> {
        self.validate_shape()?;
        validate_cut(branch.len() as u64, self.base_seq, pairs)?;
        let Some(through) = self.provider_replay_through_entry_id else {
            return Ok(None);
        };
        let index = branch
            .iter()
            .position(|&id| id == through)
            .ok_or(CompactionError::InvalidCursor)?;
        let end = index + 1;
        if branch[end..].contains(&through) {
            return Err(CompactionError::InvalidCursor);
        }
        validate_cut(branch.len() as u64, end as u64, pairs)?;
        Ok(Some(end))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Codex,
    Claude,
    Gemini,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Projection<'a> {
    pub blob: Option<&'a CasBlobRef>,
    /// Exact entry ID covered by the selected blob, or zero for raw replay.
    pub through: u64,
    pub tail: &'a [u64],
}

/// Select the newest readable checkpoint on this branch. History is in commit
/// order. Only a compatible Codex target can consume opaque native state.
pub fn project<'a>(
    branch: &'a [u64],
    pairs: &[(u64, u64)],
    history: &'a [CompactionCommitted],
    target: Target,
) -> Result<Projection<'a>, CompactionError> {
    for checkpoint in history.iter().rev() {
        if target != Target::Codex && checkpoint.canonical_summary_blob.is_none() {
            continue;
        }
        let native_end = checkpoint.validate_on_branch(branch, pairs)?;
        let (blob, end) = match (target, &checkpoint.native_compaction_blob, native_end) {
            (Target::Codex, Some(native), Some(end)) => (Some(native), end),
            _ => (
                checkpoint.canonical_summary_blob.as_ref(),
                checkpoint.base_seq as usize,
            ),
        };
        return Ok(Projection {
            blob,
            through: branch[end - 1],
            tail: &branch[end..],
        });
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

#[derive(Debug)]
pub enum Response {
    Summary(CompactionCommitted),
    WarmError,
    WarmToolCall,
}

impl Response {
    /// Resolve a warm attempt or final cold merge against the current stop
    /// generation. A warm miss (`None`) goes straight to cold summarization.
    pub fn finish(
        self,
        issued_generation: u64,
        stop_generation: u64,
        branch: &[u64],
        pairs: &[(u64, u64)],
    ) -> Result<Option<CompactionCommitted>, CompactionError> {
        if issued_generation != stop_generation {
            return Err(CompactionError::Cancelled);
        }
        match self {
            Self::Summary(checkpoint) => {
                checkpoint.validate_on_branch(branch, pairs)?;
                Ok(Some(checkpoint))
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

    fn remote() -> CompactionCommitted {
        CompactionCommitted {
            base_seq: 3,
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
    fn switches_choose_the_newest_readable_checkpoint_or_the_entire_branch() {
        let local = CompactionCommitted {
            base_seq: 1,
            canonical_summary_blob: Some(CasBlobRef::new(b"summary")),
            native_compaction_blob: None,
            provider_replay_through_entry_id: None,
        };
        let history = [local, remote()];
        let native = project(BRANCH, PAIRS, &history, Target::Codex).unwrap();
        assert_eq!(native.blob, history[1].native_compaction_blob.as_ref());
        assert_eq!((native.through, native.tail), (40, &BRANCH[4..]));
        for target in [Target::Claude, Target::Gemini] {
            let summary = project(BRANCH, PAIRS, &history, target).unwrap();
            assert_eq!(summary.blob, history[0].canonical_summary_blob.as_ref());
            assert_eq!((summary.through, summary.tail), (10, &BRANCH[1..]));
            let raw = project(BRANCH, PAIRS, &history[1..], target).unwrap();
            assert_eq!((raw.blob, raw.through, raw.tail), (None, 0, BRANCH));
        }
    }

    #[test]
    fn native_and_canonical_cursors_are_independent_on_a_dual_checkpoint() {
        let history = [CompactionCommitted {
            canonical_summary_blob: Some(CasBlobRef::new(b"portable")),
            ..remote()
        }];
        let native = project(BRANCH, PAIRS, &history, Target::Codex).unwrap();
        let local = project(BRANCH, PAIRS, &history, Target::Claude).unwrap();
        assert_eq!(native.blob, history[0].native_compaction_blob.as_ref());
        assert_eq!((native.through, native.tail), (40, &BRANCH[4..]));
        assert_eq!(local.blob, history[0].canonical_summary_blob.as_ref());
        assert_eq!((local.through, local.tail), (30, &BRANCH[3..]));
    }

    #[test]
    fn malformed_or_unsafe_cursors_do_not_drop_or_split_entries() {
        for (id, expected) in [
            (None, CompactionError::InvalidCheckpoint),
            (Some(42), CompactionError::InvalidCursor),
            (Some(70), CompactionError::SplitPair),
        ] {
            let history = [CompactionCommitted {
                provider_replay_through_entry_id: id,
                ..remote()
            }];
            assert_eq!(
                project(BRANCH, PAIRS, &history, Target::Codex),
                Err(expected)
            );
        }
        let history = [CompactionCommitted {
            base_seq: 2,
            ..remote()
        }];
        assert_eq!(
            project(BRANCH, PAIRS, &history, Target::Codex),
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
    fn warm_failures_go_cold_and_stopped_responses_cannot_publish_after_grace() {
        for response in [Response::WarmError, Response::WarmToolCall] {
            assert_eq!(response.finish(2, 2, BRANCH, PAIRS), Ok(None));
        }
        assert_eq!(
            Response::Summary(remote()).finish(2, 2, BRANCH, PAIRS),
            Ok(Some(remote()))
        );
        assert_eq!(
            Response::Summary(remote()).finish(2, 2, BRANCH, &[(3, 5)]),
            Err(CompactionError::SplitPair)
        );
        assert!(can_leave_drain(true, 0));
        assert!(!can_leave_drain(false, 4));
        assert!(can_leave_drain(false, 5));
        assert_eq!(
            Response::Summary(remote()).finish(2, 3, BRANCH, PAIRS),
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
