//! Deterministic workflow replay journal backed by `WorkflowReplaySink` (`ScriptReplayHost`)
//! and chained BLAKE3 lane keys (`xai-grok-session-kernel`).
//!
//! File-backed `workflows/<id>/journal.jsonl` writes and in-place `file.set_len()` truncation
//! are retired; every workflow host call maps onto immutable Layer 4A `WorkflowHostCall` frames.

use std::sync::{Arc, Mutex};

use xai_grok_session_kernel::frame::{
    Blake3Hash, StepEffect, workflow_lane_key, workflow_root_lane_key,
};

pub const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_JOURNAL_ENTRIES: usize = crate::MAX_HOST_CALLS as usize;

pub const HOST_ERROR_KEY: &str = "__xai_workflow_host_error";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JournalEntry {
    pub seq: u64,
    pub kind: String,
    pub req_hash: String,
    pub result: serde_json::Value,
    pub at_ms: u64,
    #[serde(default)]
    pub lane_key: Blake3Hash,
}

/// Sink implemented by `SessionScriptReplayHost` (or an in-memory test backend) to persist
/// workflow host calls into append-only Layer 4A journal frames.
pub trait WorkflowReplaySink: Send {
    /// Persist a durable `StepEffect::WorkflowHostCall` entry at `entry.seq`.
    fn commit_workflow_call(
        &mut self,
        workflow_run_id: &str,
        entry: &JournalEntry,
        effect: StepEffect,
        is_host_error: bool,
    ) -> Result<(), JournalError>;

    /// Record an audit frame for a trailing host error without advancing `workflow_seq` yet.
    /// If the script catches the error and continues, `commit_workflow_call` will promote it
    /// into the dense `WorkflowHostCall` sequence before `seq + 1`.
    fn record_host_error_attempt(
        &mut self,
        _workflow_run_id: &str,
        _entry: &JournalEntry,
    ) -> Result<(), JournalError> {
        Ok(())
    }

    /// Persist a completed parallel sibling lane whose preceding lane hit a resumable
    /// terminal before the dense sequence prefix could advance (R10).
    fn record_parallel_lane_outcome(
        &mut self,
        _workflow_run_id: &str,
        _seq: u64,
        _req_hash: &str,
        _result: &serde_json::Value,
    ) -> Result<(), JournalError> {
        Ok(())
    }

    /// Look up a previously persisted out-of-order parallel sibling lane outcome so
    /// resume replays it without dispatching a duplicate side effect (R10).
    fn lookup_parallel_lane_outcome(
        &self,
        _workflow_run_id: &str,
        _seq: u64,
        _req_hash: &str,
    ) -> Option<serde_json::Value> {
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("journal io: {0}")]
    Io(#[from] std::io::Error),
    #[error("journal parse at line {line}: {error}")]
    Parse { line: usize, error: String },
    #[error("journal restore rejected (limit {limit}): {reason}")]
    UnsafeRestore { limit: u64, reason: String },
    #[error(
        "journal full: appending seq {seq} would exceed the {limit}-byte cap \
         that restore enforces, which would strand the run unresumable"
    )]
    Full { seq: u64, limit: u64 },
    #[error("journal is not dense at entry {index}: expected sequence {expected}, found {actual}")]
    Sequence {
        index: usize,
        expected: u64,
        actual: u64,
    },
    #[error(
        "replay divergence at seq {seq} ({kind}): the script issued a different call than the \
         recorded run — the workflow script is nondeterministic or was edited mid-run"
    )]
    Divergence { seq: u64, kind: String },
}

struct PendingHostError {
    entry: JournalEntry,
    effect: StepEffect,
    next_lane_key: Blake3Hash,
    encoded_len: u64,
}

pub struct Journal {
    run_id: String,
    root_lane_key: Blake3Hash,
    lane_key: Blake3Hash,
    entries: Vec<JournalEntry>,
    pending_host_error: Option<PendingHostError>,
    sink: Option<Box<dyn WorkflowReplaySink>>,
    bytes: u64,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal")
            .field("run_id", &self.run_id)
            .field("entries", &self.entries.len())
            .field("has_pending_host_error", &self.pending_host_error.is_some())
            .field("has_sink", &self.sink.is_some())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl Default for Journal {
    fn default() -> Self {
        Self::new()
    }
}

impl Journal {
    #[cfg(test)]
    pub(crate) fn fill_to_capacity(&mut self) {
        self.bytes = MAX_JOURNAL_BYTES;
    }

    pub fn new() -> Self {
        Self::for_run("in-memory", None)
    }

    pub fn for_run(
        run_id: impl Into<String>,
        sink: Option<Box<dyn WorkflowReplaySink>>,
    ) -> Self {
        let run_id = run_id.into();
        let root_lane_key = workflow_root_lane_key(&run_id);
        Self {
            run_id,
            root_lane_key,
            lane_key: root_lane_key,
            entries: Vec::new(),
            pending_host_error: None,
            sink,
            bytes: 0,
        }
    }

    /// Reconstruct a replay journal from hydrated Layer 4A `WorkflowHostCall` entries,
    /// verifying dense sequences (`0..N`) and chained BLAKE3 `lane_key`s.
    pub fn from_entries(
        run_id: impl Into<String>,
        entries: Vec<JournalEntry>,
        sink: Option<Box<dyn WorkflowReplaySink>>,
    ) -> Result<Self, JournalError> {
        if entries.len() > MAX_JOURNAL_ENTRIES {
            return Err(JournalError::UnsafeRestore {
                limit: MAX_JOURNAL_ENTRIES as u64,
                reason: "too many journal entries".into(),
            });
        }
        let run_id = run_id.into();
        let root_lane_key = workflow_root_lane_key(&run_id);
        let mut lane_key = root_lane_key;
        let mut bytes = 0u64;
        let mut verified = Vec::with_capacity(entries.len());
        for (index, mut entry) in entries.into_iter().enumerate() {
            let expected_seq = index as u64;
            if entry.seq != expected_seq {
                return Err(JournalError::Sequence {
                    index,
                    expected: expected_seq,
                    actual: entry.seq,
                });
            }
            let req_hash_bytes = decode_or_hash_req(&entry.req_hash);
            let expected_lane = workflow_lane_key(lane_key, entry.seq, &entry.kind, req_hash_bytes);
            if entry.lane_key == [0u8; 32] {
                entry.lane_key = expected_lane;
            } else if entry.lane_key != expected_lane {
                return Err(JournalError::Divergence {
                    seq: entry.seq,
                    kind: entry.kind,
                });
            }
            lane_key = expected_lane;
            let encoded = serde_json::to_vec(&entry)
                .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
            bytes = bytes.saturating_add(encoded.len() as u64 + 1);
            if bytes > MAX_JOURNAL_BYTES {
                return Err(JournalError::UnsafeRestore {
                    limit: MAX_JOURNAL_BYTES,
                    reason: format!("journal exceeds {MAX_JOURNAL_BYTES} bytes"),
                });
            }
            verified.push(entry);
        }
        Ok(Self {
            run_id,
            root_lane_key,
            lane_key,
            entries: verified,
            pending_host_error: None,
            sink,
            bytes,
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn root_lane_key(&self) -> Blake3Hash {
        self.root_lane_key
    }

    pub fn lane_key(&self) -> Blake3Hash {
        self.lane_key
    }

    /// Returns the chained BLAKE3 lane key immediately preceding `seq`, which is invariant
    /// across partial `parallel()` dense-prefix resumes.
    pub fn lane_key_before(&self, seq: u64) -> Blake3Hash {
        let Some(prev) = seq.checked_sub(1) else {
            return self.root_lane_key;
        };
        if let Some(pending) = &self.pending_host_error
            && pending.entry.seq == prev
        {
            return pending.next_lane_key;
        }
        usize::try_from(prev)
            .ok()
            .and_then(|idx| self.entries.get(idx))
            .map_or(self.root_lane_key, |prev| prev.lane_key)
    }

    pub fn lookup_parallel_lane_outcome(&self, seq: u64, req_hash: &str) -> Option<serde_json::Value> {
        self.sink
            .as_ref()
            .and_then(|sink| sink.lookup_parallel_lane_outcome(&self.run_id, seq, req_hash))
    }

    pub fn record_parallel_lane_outcome(
        &mut self,
        seq: u64,
        req_hash: &str,
        result: &serde_json::Value,
    ) -> Result<(), JournalError> {
        if let Some(sink) = self.sink.as_mut() {
            sink.record_parallel_lane_outcome(&self.run_id, seq, req_hash, result)?;
        }
        Ok(())
    }

    pub fn entries(&self) -> &[JournalEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len() + usize::from(self.pending_host_error.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pending_host_error.is_none()
    }

    pub fn agent_reservation_count(&self) -> u64 {
        u64::try_from(
            self.entries
                .iter()
                .filter(|entry| entry.kind == "spawn_agent")
                .count(),
        )
        .unwrap_or(u64::MAX)
    }

    pub fn covers(&self, seq: u64) -> bool {
        usize::try_from(seq).is_ok_and(|s| s < self.entries.len())
            || self
                .pending_host_error
                .as_ref()
                .is_some_and(|pending| pending.entry.seq == seq)
    }

    pub fn replay(
        &self,
        seq: u64,
        kind: &str,
        req_hash: &str,
    ) -> Result<Option<serde_json::Value>, JournalError> {
        let entry = usize::try_from(seq)
            .ok()
            .and_then(|s| self.entries.get(s))
            .or_else(|| {
                self.pending_host_error
                    .as_ref()
                    .filter(|pending| pending.entry.seq == seq)
                    .map(|pending| &pending.entry)
            });
        let Some(entry) = entry else {
            return Ok(None);
        };
        if entry.seq != seq || entry.kind != kind || entry.req_hash != req_hash {
            return Err(JournalError::Divergence {
                seq,
                kind: kind.to_string(),
            });
        }
        let prev_lane = seq
            .checked_sub(1)
            .and_then(|prev| usize::try_from(prev).ok())
            .and_then(|idx| self.entries.get(idx))
            .map_or(self.root_lane_key, |prev| prev.lane_key);
        let expected_lane =
            workflow_lane_key(prev_lane, seq, kind, decode_or_hash_req(req_hash));
        if entry.lane_key != expected_lane {
            return Err(JournalError::Divergence {
                seq,
                kind: kind.to_string(),
            });
        }
        Ok(Some(entry.result.clone()))
    }

    /// Returns true if a buffered trailing host error matches `failure_detail`, indicating an
    /// uncaught error that should NOT advance `workflow_seq` so resume can retry it live.
    pub fn trailing_host_error_matches(&self, failure_detail: &str) -> bool {
        let Some(pending) = &self.pending_host_error else {
            return false;
        };
        let Some(message) = pending
            .entry
            .result
            .get(HOST_ERROR_KEY)
            .and_then(|v| v.as_str())
        else {
            return false;
        };
        !message.is_empty() && failure_detail.contains(message)
    }

    /// Promote a buffered caught host error into the durable dense `WorkflowHostCall` log.
    pub fn flush_pending_host_error(&mut self) -> Result<(), JournalError> {
        let Some(pending) = self.pending_host_error.take() else {
            return Ok(());
        };
        if let Some(sink) = self.sink.as_mut()
            && let Err(error) =
                sink.commit_workflow_call(&self.run_id, &pending.entry, pending.effect.clone(), true)
        {
            self.pending_host_error = Some(pending);
            return Err(error);
        }
        self.lane_key = pending.next_lane_key;
        self.bytes = self.bytes.saturating_add(pending.encoded_len);
        self.entries.push(pending.entry);
        Ok(())
    }

    pub fn record(
        &mut self,
        seq: u64,
        kind: &str,
        req_hash: String,
        result: serde_json::Value,
    ) -> Result<(), JournalError> {
        // Any subsequent call proves a prior host error was caught by the script; commit it
        // durably at its dense sequence number before recording `seq`.
        self.flush_pending_host_error()?;

        let expected = self.entries.len() as u64;
        if seq != expected {
            return Err(JournalError::Sequence {
                index: self.entries.len(),
                expected,
                actual: seq,
            });
        }
        if self.entries.len() >= MAX_JOURNAL_ENTRIES {
            return Err(JournalError::UnsafeRestore {
                limit: MAX_JOURNAL_ENTRIES as u64,
                reason: "too many journal entries".into(),
            });
        }

        let req_hash_bytes = decode_or_hash_req(&req_hash);
        let effect = StepEffect::workflow_host_call(
            self.run_id.clone(),
            self.lane_key,
            seq,
            kind.to_string(),
            req_hash_bytes,
        );
        let next_lane_key = match &effect {
            StepEffect::WorkflowHostCall { lane_key, .. } => *lane_key,
            _ => unreachable!("workflow_host_call always returns WorkflowHostCall"),
        };

        let entry = JournalEntry {
            seq,
            kind: kind.to_string(),
            req_hash,
            result,
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            lane_key: next_lane_key,
        };
        let encoded_len = serde_json::to_vec(&entry)
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?
            .len() as u64
            + 1;
        if self.bytes.saturating_add(encoded_len) > MAX_JOURNAL_BYTES {
            return Err(JournalError::Full {
                seq,
                limit: MAX_JOURNAL_BYTES,
            });
        }

        let is_host_error = entry.result.get(HOST_ERROR_KEY).is_some();
        if is_host_error {
            if let Some(sink) = self.sink.as_mut() {
                sink.record_host_error_attempt(&self.run_id, &entry)?;
            }
            self.pending_host_error = Some(PendingHostError {
                entry,
                effect,
                next_lane_key,
                encoded_len,
            });
            return Ok(());
        }

        if let Some(sink) = self.sink.as_mut() {
            sink.commit_workflow_call(&self.run_id, &entry, effect, false)?;
        }
        self.lane_key = next_lane_key;
        self.bytes = self.bytes.saturating_add(encoded_len);
        self.entries.push(entry);
        Ok(())
    }
}

/// Derive a deterministic per-lane BLAKE3 key for `parallel()` branches.
pub fn parallel_lane_key(parent_lane_key: Blake3Hash, lane_index: usize) -> Blake3Hash {
    let mut hasher = blake3::Hasher::new_derive_key("session-v2 parallel-lane");
    hasher.update(&parent_lane_key);
    hasher.update(&(lane_index as u64).to_le_bytes());
    *hasher.finalize().as_bytes()
}

pub fn decode_or_hash_req(req_hash: &str) -> Blake3Hash {
    if let Ok(parsed) = blake3::Hash::from_hex(req_hash) {
        return *parsed.as_bytes();
    }
    *blake3::hash(req_hash.as_bytes()).as_bytes()
}

fn canonical_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            let mut sorted = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                sorted.insert(k.clone(), canonical_json(v));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonical_json).collect())
        }
        other => other.clone(),
    }
}

/// Deterministic BLAKE3 digest of `(kind, canonical_json(payload))`.
pub fn request_hash_bytes(kind: &str, payload: &serde_json::Value) -> Blake3Hash {
    let canonical = canonical_json(payload);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let mut hasher = blake3::Hasher::new();
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(&bytes);
    *hasher.finalize().as_bytes()
}

pub fn request_hash(kind: &str, payload: &serde_json::Value) -> String {
    blake3::Hash::from_bytes(request_hash_bytes(kind, payload))
        .to_hex()
        .to_string()
}

/// Deterministic BLAKE3 digest bound to a derived `parallel()` lane key.
pub fn request_hash_with_lane(
    kind: &str,
    payload: &serde_json::Value,
    lane_key: Blake3Hash,
) -> String {
    let canonical = canonical_json(payload);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let mut hasher = blake3::Hasher::new_derive_key("session-v2 parallel-request");
    hasher.update(&lane_key);
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(&bytes);
    hasher.finalize().to_hex().to_string()
}

/// In-memory append-only replay log used by offline tests and kernel conformance checks.
#[derive(Clone, Default)]
pub struct SharedReplayLog {
    entries: Arc<Mutex<Vec<(JournalEntry, StepEffect, bool)>>>,
    error_attempts: Arc<Mutex<Vec<JournalEntry>>>,
}

impl SharedReplayLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn journal(&self, run_id: impl Into<String>) -> Result<Journal, JournalError> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(entry, _, _)| entry.clone())
            .collect();
        Journal::from_entries(run_id, entries, Some(Box::new(self.clone())))
    }

    pub fn committed_len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn error_attempts(&self) -> Vec<JournalEntry> {
        self.error_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl WorkflowReplaySink for SharedReplayLog {
    fn commit_workflow_call(
        &mut self,
        _workflow_run_id: &str,
        entry: &JournalEntry,
        effect: StepEffect,
        is_host_error: bool,
    ) -> Result<(), JournalError> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((entry.clone(), effect, is_host_error));
        Ok(())
    }

    fn record_host_error_attempt(
        &mut self,
        _workflow_run_id: &str,
        entry: &JournalEntry,
    ) -> Result<(), JournalError> {
        self.error_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingSink;
    impl WorkflowReplaySink for FailingSink {
        fn commit_workflow_call(
            &mut self,
            _workflow_run_id: &str,
            _entry: &JournalEntry,
            _effect: StepEffect,
            _is_host_error: bool,
        ) -> Result<(), JournalError> {
            Err(JournalError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "sink refused write",
            )))
        }
    }

    #[test]
    fn record_and_replay_roundtrip_with_chained_blake3_lane_keys() {
        let log = SharedReplayLog::new();
        let mut journal = log.journal("run-1").unwrap();
        let hash = request_hash("spawn_agent", &serde_json::json!({"prompt": "hi"}));
        let expected_lane = workflow_lane_key(
            workflow_root_lane_key("run-1"),
            0,
            "spawn_agent",
            decode_or_hash_req(&hash),
        );
        journal
            .record(
                0,
                "spawn_agent",
                hash.clone(),
                serde_json::json!({"output": "ok"}),
            )
            .unwrap();
        assert_eq!(journal.lane_key(), expected_lane);

        let loaded = log.journal("run-1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.lane_key(), expected_lane);
        assert_eq!(
            loaded.replay(0, "spawn_agent", &hash).unwrap(),
            Some(serde_json::json!({"output": "ok"}))
        );
        assert_eq!(loaded.replay(1, "spawn_agent", &hash).unwrap(), None);
    }

    #[test]
    fn divergence_on_hash_or_lane_key_mismatch() {
        let mut journal = Journal::for_run("run-div", None);
        let h0 = request_hash("spawn_agent", &serde_json::json!({"p": 1}));
        journal
            .record(0, "spawn_agent", h0.clone(), serde_json::json!(1))
            .unwrap();
        assert!(matches!(
            journal.replay(0, "spawn_agent", "bbbb"),
            Err(JournalError::Divergence { seq: 0, .. })
        ));
        assert!(matches!(
            journal.replay(0, "budget", &h0),
            Err(JournalError::Divergence { seq: 0, .. })
        ));
        let mut tampered = journal.entries().to_vec();
        tampered[0].lane_key = [7u8; 32];
        assert!(matches!(
            Journal::from_entries("run-div", tampered, None),
            Err(JournalError::Divergence { seq: 0, .. })
        ));
    }

    #[test]
    fn record_refuses_to_grow_past_the_restore_cap() {
        let mut journal = Journal::new();
        journal.fill_to_capacity();
        let hash = request_hash("spawn_agent", &serde_json::json!({}));
        assert!(matches!(
            journal.record(0, "spawn_agent", hash, serde_json::json!("x")),
            Err(JournalError::Full {
                seq: 0,
                limit: MAX_JOURNAL_BYTES
            })
        ));
        assert!(journal.is_empty());
    }

    #[test]
    fn load_and_record_require_dense_sequences() {
        let mut journal = Journal::new();
        assert!(matches!(
            journal.record(1, "log", "x".into(), serde_json::Value::Null),
            Err(JournalError::Sequence {
                index: 0,
                expected: 0,
                actual: 1
            })
        ));
        let non_dense = vec![JournalEntry {
            seq: 2,
            kind: "log".into(),
            req_hash: "x".into(),
            result: serde_json::Value::Null,
            at_ms: 0,
            lane_key: [0u8; 32],
        }];
        assert!(matches!(
            Journal::from_entries("run-seq", non_dense, None),
            Err(JournalError::Sequence {
                index: 0,
                expected: 0,
                actual: 2
            })
        ));
    }

    #[test]
    fn persistence_error_does_not_advance_memory() {
        let mut journal = Journal::for_run("run-fail", Some(Box::new(FailingSink)));
        assert!(matches!(
            journal.record(0, "log", "x".into(), serde_json::Value::Null),
            Err(JournalError::Io(_))
        ));
        assert!(journal.is_empty());
    }

    #[test]
    fn uncaught_host_error_does_not_advance_committed_seq_while_caught_error_commits() {
        let log = SharedReplayLog::new();
        let mut journal = log.journal("run-err").unwrap();
        let h0 = request_hash("read_scratch_file", &serde_json::json!({"name": "a"}));
        journal
            .record(
                0,
                "read_scratch_file",
                h0.clone(),
                serde_json::json!({ HOST_ERROR_KEY: "scratch missing" }),
            )
            .unwrap();
        assert_eq!(log.committed_len(), 0);
        assert_eq!(log.error_attempts().len(), 1);
        assert!(journal.trailing_host_error_matches("Runtime error: scratch missing"));

        // Reopening after uncaught failure leaves seq 0 available for live retry without truncation!
        let mut resumed = log.journal("run-err").unwrap();
        assert_eq!(resumed.len(), 0);
        resumed
            .record(
                0,
                "read_scratch_file",
                h0.clone(),
                serde_json::json!("content"),
            )
            .unwrap();
        assert_eq!(log.committed_len(), 1);

        // If a host error IS caught and followed by seq 1, seq 0 promotes cleanly.
        let log2 = SharedReplayLog::new();
        let mut j2 = log2.journal("run-caught").unwrap();
        j2.record(
            0,
            "read_scratch_file",
            h0,
            serde_json::json!({ HOST_ERROR_KEY: "missing" }),
        )
        .unwrap();
        let h1 = request_hash("budget", &serde_json::json!({}));
        j2.record(1, "budget", h1, serde_json::json!({"spent": 0}))
            .unwrap();
        assert_eq!(log2.committed_len(), 2);
        let reloaded = log2.journal("run-caught").unwrap();
        assert_eq!(reloaded.len(), 2);
    }

    #[test]
    fn request_hash_and_parallel_lane_keys_are_stable() {
        let a = request_hash("k", &serde_json::json!({"b": 2, "a": 1}));
        let b = request_hash("k", &serde_json::json!({"a": 1, "b": 2}));
        assert_eq!(a, b);
        let root = workflow_root_lane_key("wf-1");
        assert_ne!(parallel_lane_key(root, 0), parallel_lane_key(root, 1));
        assert_eq!(parallel_lane_key(root, 0), parallel_lane_key(root, 0));
    }

    #[test]
    fn lane_key_before_includes_pending_host_error_for_parallel_resume() {
        // F-08 / R17: Caught host error at seq 0 must feed seq 1's lane_key_before
        // identically before and after flushing into entries[0].
        let log = SharedReplayLog::new();
        let mut journal = log.journal("run-caught-parallel").unwrap();
        let h0 = request_hash("git_diff_since", &serde_json::json!({"base": "bad"}));
        journal
            .record(
                0,
                "git_diff_since",
                h0,
                serde_json::json!({ HOST_ERROR_KEY: "bad rev" }),
            )
            .unwrap();
        let lane_while_pending = journal.lane_key_before(1);
        let root = workflow_root_lane_key("run-caught-parallel");
        assert_ne!(
            lane_while_pending, root,
            "lane_key_before(1) must use pending host error's lane key, not root"
        );
        let h1 = request_hash_with_lane(
            "spawn_agent",
            &serde_json::json!({"prompt": "a"}),
            parallel_lane_key(lane_while_pending, 0),
        );
        journal
            .record(1, "spawn_agent", h1, serde_json::json!({"ok": true}))
            .unwrap();
        let lane_after_flush = journal.lane_key_before(1);
        assert_eq!(
            lane_while_pending, lane_after_flush,
            "lane_key_before(1) must be identical before and after flushing pending_host_error"
        );
    }
}
