//! Session transcript replay: line peeks, rewind-aware prepare, and bounded streaming load.
//!
//! Invariants:
//! - InProgress `tool_call_update` peeks are typed serde (unknown fields ignored) so `content` / `rawOutput` are not allocated.
//! - Production child/fork replay streams one typed ACP update at a time ([`stream_replay_updates_at`]).
//!   [`load_updates_for_replay_at`] stays a typed materialize-all reference for tests.

use crate::session::SessionTranscriptReader;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use agent_client_protocol as acp;

use super::relocation::RelocationView;
use super::{
    RawLinePeek, RawParamsPeek, RawUpdatePeek, SessionUpdate, SessionUpdateEnvelope,
    filter_rewind_lines, strip_context_wrappers,
};
use crate::extensions::notification::SessionNotification;
use crate::extensions::notification::SessionUpdate as XaiUpdate;
use crate::session::wire_tags::{
    AVAILABLE_COMMANDS_UPDATE, TOOL_CALL_STATUS_IN_PROGRESS, TOOL_CALL_UPDATE,
};

/// `_meta` key holding the running token count.
/// The serde `rename` below must match it by hand (serde attrs can't reference a const).
const TOTAL_TOKENS_KEY: &str = "totalTokens";
/// `_meta` key holding the per-event id used for cursor-based reconnect.
const EVENT_ID_KEY: &str = "eventId";

impl SessionTranscriptReader {
    /// Use the same definition of a real turn for pagination and rewind.
    /// The reader has already selected one branch before this scan.
    pub(crate) fn lines_with_prompt_starts(&self) -> io::Result<(Vec<&str>, Vec<usize>)> {
        let raw = std::str::from_utf8(self.bytes(super::UPDATES_FILE).unwrap_or_default())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut lines = Vec::new();
        let mut starts = Vec::new();
        let mut tracker = super::UserRunTurnTracker::new();
        for line in raw.lines().filter(|line| !line.trim().is_empty()) {
            match super::rewind_step_for_line(line) {
                super::RewindStep::UserChunk { prompt_index } => {
                    if tracker.on_user_chunk(prompt_index) {
                        starts.push(lines.len());
                    }
                }
                super::RewindStep::Other | super::RewindStep::Checkpoint { .. } => {
                    tracker.on_non_user()
                }
                super::RewindStep::Rewind { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unresolved rewind in transcript",
                    ));
                }
            }
            lines.push(line);
        }
        Ok((lines, starts))
    }
}

/// What to do when cwd hints miss a published transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplayLookupFallback {
    #[default]
    Relocation,
    HintedOnly,
}

/// Optional location hints to avoid a full scan of both session roots.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReplayPathHint<'a> {
    /// Parent session working directory, used to locate the child transcript.
    pub parent_cwd: Option<&'a Path>,
    /// Child working directory when it differs from the parent (worktree / custom cwd).
    /// Tried before [`Self::parent_cwd`].
    pub child_cwd: Option<&'a Path>,
    /// When cwd hints miss: scan via [`RelocationView`], or return None.
    pub fallback: ReplayLookupFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnfinishedSubagent {
    pub(crate) subagent_id: String,
    pub(crate) attempt_id: Option<String>,
    pub(crate) child_session_id: String,
}

#[doc(hidden)]
pub struct PreparedReplay<'a> {
    /// Rewind-filtered replay lines, each borrowed from the input transcript.
    pub lines: Vec<&'a str>,
    pub(crate) mark_replay: bool,
    pub(crate) last_tokens: u64,
    /// Highest `eventId` counter across all live (rewind-filtered) lines.
    /// It re-seeds the process-global event counter on resume so post-load live events keep monotonically increasing ids.
    /// `None` when no line carried a parseable `eventId` (older shell).
    pub(crate) max_event_seq: Option<u64>,
    pub(crate) total_live: usize,
    /// Replayed spawns with no matching finish (a rewind can drop the finish), reconciled on load.
    pub(crate) unfinished_subagents: Vec<UnfinishedSubagent>,
}

/// Gates the caller's post-replay memory purge (`Empty` means nothing was reclaimable).
/// For child hydrate it also gates whether disk proved it can rebuild the transcript.
/// xAI events alone never count as `Emitted`, so an eviction decision can't settle on a file the client cannot rebuild content from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ReplayEmission {
    Emitted,
    Empty,
}

/// One update forwarded by the streaming child replay.
/// The stream carries ACP transcript updates plus persisted xAI child events (compaction, retry, memory lifecycle) in file order.
/// The file order lets a rebuilt view keep its non-ACP markers.
#[derive(Debug)]
pub enum ReplayedUpdate {
    /// The second field is the persisted line's `_meta` (original `agentTimestampMs`/`turnStartMs`).
    /// That is how rebuilt entries keep their run-time timestamps.
    /// For a collapsed ToolCall it is the completing line's meta; `None` for start-only tools flushed at EOF.
    Acp(acp::SessionUpdate, Option<acp::Meta>),
    Xai(XaiUpdate),
}

/// Collapses a ToolCall and its ToolCallUpdates into one ToolCall during replay.
/// Parent forward never flushes leftovers (cursor/`_meta.eventId` contract).
/// Child stream EOF calls [`Self::take_pending`] so start-only tools still hydrate.
pub(crate) struct ReplayToolCollapser {
    pending: HashMap<acp::ToolCallId, acp::ToolCall>,
}

impl ReplayToolCollapser {
    pub(crate) fn new() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }

    /// Ingest one ACP update. `None` means hold or drop (do not forward yet).
    pub(crate) fn push(&mut self, update: acp::SessionUpdate) -> Option<acp::SessionUpdate> {
        match update {
            acp::SessionUpdate::AvailableCommandsUpdate(_) => None,
            acp::SessionUpdate::ToolCall(tc) => {
                if matches!(
                    tc.status,
                    acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed
                ) {
                    return Some(acp::SessionUpdate::ToolCall(tc));
                }
                self.pending.insert(tc.tool_call_id.clone(), tc);
                None
            }
            acp::SessionUpdate::ToolCallUpdate(mut u) => match u.fields.status {
                Some(acp::ToolCallStatus::Completed) | Some(acp::ToolCallStatus::Failed) => {
                    if let Some(mut base) = self.pending.remove(&u.tool_call_id) {
                        base.update(std::mem::take(&mut u.fields));
                        return Some(acp::SessionUpdate::ToolCall(base));
                    }
                    Some(acp::SessionUpdate::ToolCallUpdate(u))
                }
                None => {
                    if let Some(base) = self.pending.get_mut(&u.tool_call_id) {
                        base.update(std::mem::take(&mut u.fields));
                    }
                    None
                }
                Some(_) => None,
            },
            other => Some(other),
        }
    }

    /// Child-stream EOF: emit ToolCalls that never saw Completed/Failed.
    pub(crate) fn take_pending(&mut self) -> impl Iterator<Item = acp::SessionUpdate> {
        std::mem::take(&mut self.pending)
            .into_values()
            .map(acp::SessionUpdate::ToolCall)
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Load replay-ready typed ACP updates for a session, or `None` when the session or its `updates.jsonl` is missing.
pub fn load_updates_for_replay(
    session_id: &str,
) -> std::io::Result<Option<Vec<acp::SessionUpdate>>> {
    let Some(session_dir) =
        crate::session::persistence::find_persisted_session_dir_by_id_result(session_id)?
    else {
        return Ok(None);
    };
    open_for_replay(session_dir)?
        .map(|(_, reader)| collect_replay_updates(&reader))
        .transpose()
}

#[cfg(any(test, feature = "test-support"))]
pub fn load_updates_for_replay_at(
    session_id: &str,
    grok_home: &Path,
) -> io::Result<Option<Vec<acp::SessionUpdate>>> {
    resolve_replay(session_id, grok_home, ReplayPathHint::default())?
        .map(|(_, reader)| collect_replay_updates(&reader))
        .transpose()
}

fn collect_replay_updates(reader: &SessionTranscriptReader) -> io::Result<Vec<acp::SessionUpdate>> {
    let mut acp_updates = Vec::new();
    for_each_replay_update(updates_text(reader)?, |u| acp_updates.push(u));
    Ok(acp_updates)
}

fn updates_text(reader: &SessionTranscriptReader) -> io::Result<&str> {
    std::str::from_utf8(reader.bytes(super::UPDATES_FILE).unwrap_or_default())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Probe and read the same immutable view. Errors on a published session
/// propagate to the caller so it can retain its in-memory replay copy.
fn open_for_replay(dir: PathBuf) -> io::Result<Option<(PathBuf, SessionTranscriptReader)>> {
    match SessionTranscriptReader::open(&dir) {
        Ok(reader) if reader.bytes(super::UPDATES_FILE).is_some() => Ok(Some((dir, reader))),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn resolve_replay(
    session_id: &str,
    grok_home: &Path,
    hint: ReplayPathHint<'_>,
) -> io::Result<Option<(PathBuf, SessionTranscriptReader)>> {
    super::journal_v2::validate_lookup_id(session_id)?;
    let root = grok_home.join("sessions-v2");
    for cwd in [hint.child_cwd, hint.parent_cwd].into_iter().flatten() {
        let encoded = xai_grok_config::encode_cwd_dirname(&cwd.to_string_lossy());
        if let Some(view) = open_for_replay(root.join(encoded).join(session_id))? {
            return Ok(Some(view));
        }
    }
    if hint.fallback == ReplayLookupFallback::HintedOnly {
        return Ok(None);
    }
    let view = RelocationView::load_for_sessions_root(&root).map_err(io::Error::other)?;
    let Some(dir) = view
        .find_persisted_session_dir(session_id)
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    open_for_replay(dir)
}

#[cfg(test)]
pub(crate) fn resolve_replay_updates_path(
    session_id: &str,
    grok_home: &Path,
    hint: ReplayPathHint<'_>,
) -> io::Result<Option<PathBuf>> {
    Ok(
        resolve_replay(session_id, grok_home, hint)?.map(|(dir, reader)| {
            if let Some(segment) = reader.active_segment() {
                return segment.to_owned();
            }
            let cwd = dir.parent().and_then(Path::file_name).unwrap();
            grok_home
                .join("sessions")
                .join(cwd)
                .join(session_id)
                .join(super::UPDATES_FILE)
        }),
    )
}

/// Invoke `f` once per client-replay ACP update for a session under `grok_home`, never building the full typed `Vec`.
/// Skips ACU / InProgress lines before full notification serde and collapses a ToolCall with its updates.
/// The typed [`load_updates_for_replay_at`] reference does not skip those.
pub fn stream_replay_updates_at<F: FnMut(acp::SessionUpdate)>(
    session_id: &str,
    grok_home: &std::path::Path,
    mut f: F,
) -> std::io::Result<ReplayEmission> {
    stream_replay_updates_at_hinted(session_id, grok_home, ReplayPathHint::default(), |update| {
        if let ReplayedUpdate::Acp(update, _) = update {
            f(update);
        }
    })
}

/// Whether replaying `session_id`'s persisted transcript would emit at least one ACP update ([`ReplayEmission::Emitted`]), without applying anything.
/// xAI-only, torn, or catalog-only content replays `Empty`.
/// `false` and `Err` both mean "keep the in-memory copy".
pub fn replay_would_emit(
    session_id: &str,
    grok_home: &std::path::Path,
    hint: ReplayPathHint<'_>,
) -> std::io::Result<bool> {
    Ok(
        stream_replay_updates_at_hinted(session_id, grok_home, hint, |_| {})?
            == ReplayEmission::Emitted,
    )
}

/// [`stream_replay_updates_at`] with parent/child cwd hints so child hydrate can skip a full sessions-root scan on the common encoded-cwd path.
/// Persisted xAI child events are forwarded in file order (see [`ReplayedUpdate`]).
pub fn stream_replay_updates_at_hinted<F: FnMut(ReplayedUpdate)>(
    session_id: &str,
    grok_home: &std::path::Path,
    hint: ReplayPathHint<'_>,
    mut f: F,
) -> std::io::Result<ReplayEmission> {
    let Some((_, reader)) = resolve_replay(session_id, grok_home, hint)? else {
        return Ok(ReplayEmission::Empty);
    };
    let live = rewind_filtered_live(updates_text(&reader)?);
    let mut collapser = ReplayToolCollapser::new();
    let mut forwarded = false;
    for line in live {
        if line_is_dropped_on_replay(line) {
            continue;
        }
        match SessionUpdateEnvelope::from_str(line) {
            Ok(SessionUpdate::Acp(notif)) => {
                let notif = *notif;
                let update = strip_context_wrappers(notif.update);
                if let Some(update) = collapser.push(update) {
                    forwarded = true;
                    f(ReplayedUpdate::Acp(update, notif.meta));
                }
            }
            Ok(SessionUpdate::Xai(notif)) => f(ReplayedUpdate::Xai(notif.update)),
            Err(e) => tracing::debug!(error = %e, "skipping unparseable replay line"),
        }
    }
    for update in collapser.take_pending() {
        forwarded = true;
        f(ReplayedUpdate::Acp(update, None));
    }
    Ok(if forwarded {
        ReplayEmission::Emitted
    } else {
        ReplayEmission::Empty
    })
}

#[cfg(test)]
pub(crate) fn for_each_replay_update_in_file<F: FnMut(acp::SessionUpdate)>(
    updates_path: &Path,
    f: F,
) -> io::Result<bool> {
    let snapshot = SessionTranscriptReader::open(updates_path.parent().unwrap())?;
    Ok(for_each_replay_update(updates_text(&snapshot)?, f))
}

fn for_each_replay_update<F: FnMut(acp::SessionUpdate)>(raw: &str, mut f: F) -> bool {
    let live = rewind_filtered_live(raw);
    let mut forwarded = false;
    for line in live {
        match SessionUpdateEnvelope::from_str(line) {
            Ok(SessionUpdate::Acp(notif)) => {
                forwarded = true;
                f(strip_context_wrappers(notif.update));
            }
            Ok(SessionUpdate::Xai(_)) => {}
            Err(e) => tracing::debug!(error = %e, "skipping unparseable replay line"),
        }
    }
    forwarded
}

fn rewind_filtered_live(raw: &str) -> Vec<&str> {
    filter_rewind_lines(raw.lines().filter(|l| !l.trim().is_empty()).collect())
}

/// Unpaired spawns across the rewind-filtered timeline.
/// The substring pre-filter keeps non-subagent lines off the JSON path.
pub(crate) fn collect_unfinished_subagents(filtered: &[&str]) -> Vec<UnfinishedSubagent> {
    let mut pending: std::collections::BTreeMap<String, UnfinishedSubagent> =
        std::collections::BTreeMap::new();
    for line in filtered {
        if !line.contains("subagent_spawned") && !line.contains("subagent_finished") {
            continue;
        }
        let raw = serde_json::from_str::<RawLinePeek<'_>>(line)
            .ok()
            .and_then(|e| e.params.map(|p| p.get()))
            .unwrap_or(line);
        let Ok(notification) = serde_json::from_str::<SessionNotification>(raw) else {
            continue;
        };
        match notification.update {
            XaiUpdate::SubagentSpawned {
                subagent_id,
                attempt_id,
                child_session_id,
                ..
            } => {
                pending.insert(
                    subagent_id.clone(),
                    UnfinishedSubagent {
                        subagent_id,
                        attempt_id,
                        child_session_id,
                    },
                );
            }
            XaiUpdate::SubagentFinished { subagent_id, .. } => {
                pending.remove(&subagent_id);
            }
            _ => {}
        }
    }
    pending.into_values().collect()
}

/// The raw `_meta` object of a persisted line, if any, without allocating a `serde_json::Value`.
/// Handles both the enveloped (`{method,params}`) and legacy (params-at-top-level) on-disk formats.
fn line_meta(line: &str) -> Option<&serde_json::value::RawValue> {
    let env = serde_json::from_str::<RawLinePeek<'_>>(line).ok()?;
    let raw = env.params.map(|p| p.get()).unwrap_or(line);
    serde_json::from_str::<RawParamsPeek<'_>>(raw).ok()?.meta
}

/// Catalog lines stay on disk but are re-advertised after every `session/load`, so replay skips them.
/// The typed peek ignores the huge `availableCommands` array.
pub(crate) fn line_is_available_commands_update(line: &str) -> bool {
    line.contains(&*AVAILABLE_COMMANDS_UPDATE)
        && peek_line_update(line).is_some_and(|u| u.session_update == *AVAILABLE_COMMANDS_UPDATE)
}

/// Fat 100ms bash `tool_call_update`s: typed peek of `sessionUpdate` and `status` only (unknown fields ignored).
/// Completed/Failed and `status: None` stay.
pub(crate) fn line_is_in_progress_tool_call_update(line: &str) -> bool {
    if !line.contains(&*TOOL_CALL_UPDATE) || !line.contains(&*TOOL_CALL_STATUS_IN_PROGRESS) {
        return false;
    }
    peek_line_update(line).is_some_and(|u| {
        u.session_update == *TOOL_CALL_UPDATE
            && u.status == Some(TOOL_CALL_STATUS_IN_PROGRESS.as_str())
    })
}

fn peek_line_update(line: &str) -> Option<RawUpdatePeek<'_>> {
    let env = serde_json::from_str::<RawLinePeek<'_>>(line).ok()?;
    let raw = env.params.map(|p| p.get()).unwrap_or(line);
    serde_json::from_str::<RawParamsPeek<'_>>(raw).ok()?.update
}

pub(crate) fn line_is_dropped_on_replay(line: &str) -> bool {
    line_is_available_commands_update(line) || line_is_in_progress_tool_call_update(line)
}

/// Extract `_meta.totalTokens` from a persisted update line without allocating a `serde_json::Value`.
fn line_total_tokens(line: &str) -> Option<u64> {
    if !line.contains(TOTAL_TOKENS_KEY) {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct TokensPeek {
        #[serde(rename = "totalTokens")]
        total_tokens: Option<u64>,
    }
    serde_json::from_str::<TokensPeek>(line_meta(line)?.get())
        .ok()
        .and_then(|t| t.total_tokens)
}

/// This line's `_meta.eventId`, if any. Cheap peek (no `Value`).
fn line_event_id(line: &str) -> Option<std::borrow::Cow<'_, str>> {
    if !line.contains(EVENT_ID_KEY) {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct EventIdPeek<'a> {
        #[serde(rename = "eventId", borrow)]
        event_id: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_str::<EventIdPeek<'_>>(line_meta(line)?.get())
        .ok()
        .and_then(|e| e.event_id)
}

fn line_has_event_id(line: &str, cursor_id: &str) -> bool {
    line_event_id(line).as_deref() == Some(cursor_id)
}

/// Rewind-filter, resolve the reconnect cursor, drop redundant command catalogs and InProgress tool_call_updates, and scan `totalTokens`.
/// The cursor is resolved before dropping ACUs / InProgress lines: an idle client often reconnects with one of those `eventId`s as its cursor.
/// Resolving against the inclusive set keeps reconnect incremental instead of a full replay.
#[doc(hidden)]
pub fn prepare_replay_lines<'a>(contents: &'a str, cursor: Option<&str>) -> PreparedReplay<'a> {
    let filtered = filter_rewind_lines(contents.lines().filter(|l| !l.trim().is_empty()).collect());

    let mut max_event_seq: Option<u64> = None;
    for line in &filtered {
        if line.contains("eventId")
            && let Ok(env) = serde_json::from_str::<RawLinePeek<'_>>(line)
            && let Some(raw) = env.params.map(|p| p.get())
            && let Ok(pp) = serde_json::from_str::<RawParamsPeek<'_>>(raw)
            && let Some(meta_raw) = pp.meta
            && let Ok(meta) = serde_json::from_str::<serde_json::Value>(meta_raw.get())
            && let Some(seq) = meta
                .get("eventId")
                .and_then(|v| v.as_str())
                .and_then(|s| s.rsplit('-').next())
                .and_then(|c| c.parse::<u64>().ok())
        {
            max_event_seq = Some(max_event_seq.map_or(seq, |m| m.max(seq)));
        }
    }

    let last_tokens = filtered
        .iter()
        .rev()
        .find_map(|l| line_total_tokens(l))
        .unwrap_or(0);

    let cursor_pos = cursor
        .and_then(|id| filtered.iter().rposition(|l| line_has_event_id(l, id)))
        .filter(|&pos| {
            let bounded = filtered
                .get(pos + 1..)
                .unwrap_or(&[])
                .iter()
                .all(|l| line_is_dropped_on_replay(l) || line_event_id(l).is_some());
            if !bounded {
                tracing::warn!(
                    "replay: post-cursor tail contains eventId-less lines; full replay instead"
                );
            }
            bounded
        });
    let mark_replay = cursor_pos.is_none();
    let start = cursor_pos.map_or(0, |pos| pos + 1);

    let mut lines: Vec<&str> = Vec::with_capacity(filtered.len().saturating_sub(start));
    let mut total_live = 0usize;
    for (i, &line) in filtered.iter().enumerate() {
        if line_is_dropped_on_replay(line) {
            continue;
        }
        total_live += 1;
        if i >= start {
            lines.push(line);
        }
    }

    PreparedReplay {
        lines,
        mark_replay,
        last_tokens,
        max_event_seq,
        total_live,
        unfinished_subagents: collect_unfinished_subagents(&filtered),
    }
}

/// Blank-strip, drop redundant command catalogs and InProgress tool updates, and rewind-filter a raw `updates.jsonl` segment.
/// Shared by the delta-replay path (which has no reconnect cursor).
/// The initial replay path is [`prepare_replay_lines`].
pub(crate) fn filter_delta_replay_lines(contents: &str) -> Vec<&str> {
    let live: Vec<&str> = contents
        .lines()
        .filter(|l| !l.trim().is_empty() && !line_is_dropped_on_replay(l))
        .collect();
    filter_rewind_lines(live)
}
