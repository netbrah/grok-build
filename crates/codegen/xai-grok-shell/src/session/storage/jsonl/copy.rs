//! A fork reads one accepted branch and imports the transformed child in one transaction.
//! Prompt cuts classify bounded lines before rewriting the selected notifications.

use crate::session::SessionTranscriptReader;
use crate::session::helpers::session_summary::TITLE_REFRESH_WATERMARK_FILE;
use crate::session::storage::{
    ANNOUNCEMENT_STATE_FILE, CHAT_HISTORY_FILE, PLAN_FILE, PLAN_MODE_FILE, SIGNALS_FILE,
    SUMMARY_FILE, UPDATES_FILE, USAGE_FILE, journal_v2,
};
use std::collections::BTreeSet;
use std::io::{self, BufRead, BufWriter, Cursor, Read, Write};
use std::ops::ControlFlow;
use std::path::Path;

use agent_client_protocol as acp;

use crate::sampling::{ConversationItem, fork_filter_chat, transform_conversation_cwd};
use crate::session::info::Info;
use crate::session::persistence::{CHAT_FORMAT_VERSION, Summary};
use crate::session::storage::jsonl::{JsonlStorageAdapter, transform_session_id_in_update};
use crate::session::storage::{
    CopySessionOptions, CopySessionResult, RewindStep, SessionUpdate, SessionUpdateEnvelope,
    filter_rewind_by, rewind_step_for_line, truncate_for_prompt_by,
};

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;

fn is_orchestration_projection_update(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::Xai(notification)
            if matches!(
                &notification.update,
                crate::extensions::notification::SessionUpdate::WorkflowUpdated { .. }
                    | crate::extensions::notification::SessionUpdate::GoalUpdated { .. }
            )
    )
}

/// Updates written plus the `compaction_checkpoints/{uuid}.json` files the surviving records reference, collected in the same pass.
#[derive(Default)]
struct CopiedUpdates {
    bytes: Vec<u8>,
    count: usize,
    checkpoint_files: BTreeSet<String>,
}

/// Anything past this cap is corruption (e.g. a tail that lost its newlines) and is discarded without being buffered.
/// Discarded lines consume no index in either pass, unlike torn lines, which classify as [`RewindStep::Other`] and end a user run.
const MAX_UPDATE_LINE_BYTES: usize = 64 * 1024 * 1024;

/// [`for_each_jsonl_line_capped`] with the production cap.
fn for_each_jsonl_line<R: BufRead>(
    reader: R,
    f: impl FnMut(usize, &[u8]) -> io::Result<ControlFlow<()>>,
) -> io::Result<()> {
    for_each_jsonl_line_capped(reader, MAX_UPDATE_LINE_BYTES, f)
}

/// Lines over `cap` content bytes are discarded without being buffered whole and consume no index.
/// `f` gets raw bytes rather than the typed `UpdatesIterator`.
/// Classification must tolerate non-UTF-8 lines, and both copy passes need identical line indexes.
fn for_each_jsonl_line_capped<R: BufRead>(
    mut reader: R,
    cap: usize,
    mut f: impl FnMut(usize, &[u8]) -> io::Result<ControlFlow<()>>,
) -> io::Result<()> {
    let mut buf = Vec::new();
    let mut index = 0;
    let mut discarded = 0usize;
    let result = loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(cap as u64 + 1)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break Ok(());
        }
        if buf.len() > cap && buf.last() != Some(&b'\n') {
            discarded += 1;
            if discarded == 1 {
                tracing::warn!(
                    max_bytes = cap,
                    "discarding over-long updates.jsonl line during fork copy"
                );
            }
            // Drain the remainder of the line without retaining it.
            loop {
                buf.clear();
                let n = reader
                    .by_ref()
                    .take(cap as u64)
                    .read_until(b'\n', &mut buf)?;
                if n == 0 || buf.last() == Some(&b'\n') {
                    break;
                }
            }
            continue;
        }
        let line = buf.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if f(index, line)?.is_break() {
            break Ok(());
        }
        index += 1;
    };
    if discarded > 1 {
        tracing::warn!(
            discarded,
            max_bytes = cap,
            "discarded over-long updates.jsonl lines during fork copy"
        );
    }
    result
}

/// Indexes (in non-empty-line order) of the source lines that survive rewind filtering and the `target_prompt_index` cut.
/// The scan holds one classification per line instead of the lines.
/// As in replay, an unparseable line classifies as [`RewindStep::Other`] (ending a user run) and is skipped later at parse.
fn surviving_line_indexes<R: BufRead>(
    reader: R,
    target_prompt_index: Option<usize>,
) -> io::Result<Vec<usize>> {
    struct LineRecord {
        index: usize,
        step: RewindStep,
    }
    let mut records = Vec::new();
    for_each_jsonl_line(reader, |index, line| {
        let step = std::str::from_utf8(line).map_or(RewindStep::Other, rewind_step_for_line);
        records.push(LineRecord { index, step });
        Ok(ControlFlow::Continue(()))
    })?;
    let mut records = filter_rewind_by(records, |record| record.step);
    if let Some(target) = target_prompt_index {
        let keep = truncate_for_prompt_by(&records, target, |record| record.step);
        records.truncate(keep);
    }
    Ok(records.into_iter().map(|record| record.index).collect())
}

/// Streaming writer for the fork target's `updates.jsonl`.
/// Corruption-tolerant like the load path: a torn or undecodable line is skipped with a warning instead of failing the fork.
struct UpdateLineWriter<'a> {
    writer: BufWriter<Vec<u8>>,
    source: &'a Path,
    target_session_id: &'a acp::SessionId,
    copied: CopiedUpdates,
    skipped_lines: usize,
}

impl<'a> UpdateLineWriter<'a> {
    fn new(source: &'a Path, target_session_id: &'a acp::SessionId) -> Self {
        Self {
            writer: BufWriter::new(Vec::new()),
            source,
            target_session_id,
            copied: CopiedUpdates::default(),
            skipped_lines: 0,
        }
    }

    fn copy_line(&mut self, line: &[u8]) -> io::Result<()> {
        let update = match std::str::from_utf8(line).map(SessionUpdateEnvelope::from_str) {
            Ok(Ok(update)) => update,
            Ok(Err(error)) => {
                self.skip_torn_line(&error);
                return Ok(());
            }
            Err(error) => {
                self.skip_torn_line(&error);
                return Ok(());
            }
        };
        if is_orchestration_projection_update(&update) {
            return Ok(());
        }
        if let SessionUpdate::Xai(notification) = &update
            && let crate::extensions::notification::SessionUpdate::CompactionCheckpoint(info) =
                &notification.update
        {
            self.copied
                .checkpoint_files
                .insert(info.checkpoint_file.clone());
        }
        let update = transform_session_id_in_update(update, self.target_session_id);
        let envelope = SessionUpdateEnvelope::from_update(&update).map_err(invalid_data)?;
        serde_json::to_writer(&mut self.writer, &envelope).map_err(invalid_data)?;
        self.writer.write_all(b"\n")?;
        self.copied.count += 1;
        Ok(())
    }

    fn skip_torn_line(&mut self, error: &dyn std::fmt::Display) {
        self.skipped_lines += 1;
        if self.skipped_lines == 1 {
            tracing::warn!(
                error = %error,
                path = %self.source.display(),
                "skipping unparseable updates.jsonl line during fork copy (torn append?)"
            );
        }
    }

    fn finish(mut self) -> io::Result<CopiedUpdates> {
        // The first skipped line already warned with its parse error.
        if self.skipped_lines > 1 {
            tracing::warn!(
                skipped = self.skipped_lines,
                copied = self.copied.count,
                path = %self.source.display(),
                "skipped unparseable session update lines during fork copy"
            );
        }
        self.copied.bytes = self.writer.into_inner().map_err(|err| err.into_error())?;
        Ok(self.copied)
    }
}

/// Transform the accepted update stream. A requested prompt cut is inclusive.
fn copy_updates_streaming(
    source: &Path,
    updates: &[u8],
    target_session_id: &acp::SessionId,
    target_prompt_index: Option<usize>,
) -> io::Result<CopiedUpdates> {
    let mut writer = UpdateLineWriter::new(source, target_session_id);
    let survivors = surviving_line_indexes(Cursor::new(updates), target_prompt_index)?;
    let mut survivors = survivors.into_iter().peekable();
    for_each_jsonl_line(Cursor::new(updates), |index, line| {
        if survivors.next_if_eq(&index).is_some() {
            writer.copy_line(line)?;
        }
        Ok(if survivors.peek().is_none() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    writer.finish()
}

impl JsonlStorageAdapter {
    /// Fully synchronous implementation of `copy_session_data`, for use on a blocking thread; every caller reaches it through `spawn_blocking`.
    pub(crate) fn copy_session_data_sync(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: CopySessionOptions,
    ) -> io::Result<CopySessionResult> {
        journal_v2::validate_lookup_id(source_info.id.0.as_ref())?;
        journal_v2::validate_id(target_info.id.0.as_ref())?;
        let view = SessionTranscriptReader::open(&self.session_dir(source_info))?;
        self.copy_session_snapshot(source_info, target_info, options, view)
    }

    pub(crate) fn copy_session_snapshot(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: CopySessionOptions,
        view: SessionTranscriptReader,
    ) -> io::Result<CopySessionResult> {
        let source_dir = self.session_dir(source_info);
        let source_summary = view.summary()?;
        if source_summary.info.id != source_info.id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fork source identity mismatch",
            ));
        }
        let mut chat_to_copy = view.chat_history()?;

        if let Some(target_idx) = options.target_prompt_index {
            // +1: the cut keeps the target prompt inclusive.
            crate::sampling::conversation::truncate_conversation_for_prompt(
                &mut chat_to_copy,
                target_idx.saturating_add(1),
            );
        }

        if options.fork_filter {
            fork_filter_chat(&mut chat_to_copy);
        }

        // The child inherits everything below this boundary; compaction preserves it
        let inherited_prefix_len = if options.fork_filter {
            Some(chat_to_copy.len())
        } else {
            options.inherited_prefix_len
        };

        // Worktree forks skip the cwd rewrite: their display_cwd already shows the model the original project path
        // Rewritten conversation paths would contradict it
        if !options.skip_cwd_transform && source_info.cwd != target_info.cwd {
            transform_conversation_cwd(&mut chat_to_copy, &source_info.cwd, &target_info.cwd);
        }

        if options.strip_reasoning {
            chat_to_copy = xai_chat_state::compaction_utils::strip_reasoning_blocks(chat_to_copy);
        }

        let num_chat_messages = chat_to_copy.len();
        let cwd_switch_bookkeeping_generation = chat_to_copy
            .iter()
            .filter_map(ConversationItem::working_directory_switch_generation)
            .max()
            .unwrap_or(0);

        let chat = crate::session::storage::to_jsonl_bytes(&chat_to_copy)?;
        drop(chat_to_copy);

        // Filtered subagent forks begin with no replay notifications.
        let copied_updates = if options.fork_filter {
            CopiedUpdates::default()
        } else {
            copy_updates_streaming(
                &source_dir,
                view.bytes(UPDATES_FILE).unwrap_or_default(),
                &target_info.id,
                options.target_prompt_index,
            )?
        };
        let checkpoint_files = copied_updates.checkpoint_files;
        let num_messages = copied_updates.count;

        let target_summary = fork_summary(
            source_summary,
            target_info,
            &options,
            ForkCounters {
                num_messages,
                num_chat_messages,
                cwd_switch_bookkeeping_generation,
                inherited_prefix_len,
            },
        );
        let minted_agent_id = target_summary.agent_id.clone();
        let summary_bytes = serde_json::to_vec_pretty(&target_summary).map_err(invalid_data)?;
        let mut files = vec![
            (SUMMARY_FILE.to_owned(), summary_bytes),
            (CHAT_HISTORY_FILE.to_owned(), chat),
            (UPDATES_FILE.to_owned(), copied_updates.bytes),
        ];
        let mut inherit = |name: &str, enabled: bool| {
            if enabled && let Some(bytes) = view.bytes(name) {
                files.push((name.to_owned(), bytes.to_owned()));
                true
            } else {
                false
            }
        };
        let plan_copied = inherit(PLAN_FILE, options.copy_plan_state);
        let plan_mode_state_copied = inherit(PLAN_MODE_FILE, options.copy_plan_mode_state);
        let tool_state_copied = inherit("tool_state.json", options.copy_tool_state);
        let max_turn = options
            .target_prompt_index
            .map(|index| u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX));
        let usage = view.bytes(USAGE_FILE).filter(|_| options.copy_usage);
        let signals = view.bytes(SIGNALS_FILE).filter(|_| options.copy_signals);
        let signals_copied = signals.is_some();
        if let Some(raw) = signals {
            let mut data = raw.to_vec();
            if usage.is_some()
                && let Some(limit) = max_turn
            {
                clip_copied_signals_turns(&mut data, limit)?;
            }
            files.push((SIGNALS_FILE.to_owned(), data));
        }
        if let Some(raw) = usage {
            let mut data = raw.to_vec();
            restamp_copied_usage(&mut data, &target_info.id, max_turn)?;
            if !signals_copied && let Some(seed) = seed_signals_turn_from_usage(&data)? {
                files.push((SIGNALS_FILE.to_owned(), seed));
            }
            files.push((USAGE_FILE.to_owned(), data));
        }
        let announcement = view
            .bytes(ANNOUNCEMENT_STATE_FILE)
            .filter(|_| options.copy_announcement_state);
        let announcement_state_copied = announcement.is_some();
        if let Some(raw) = announcement {
            let mut data = raw.to_vec();
            if options.target_prompt_index.is_some() || options.fork_filter {
                clear_announced_failure_episodes(&mut data)?;
            }
            files.push((ANNOUNCEMENT_STATE_FILE.to_owned(), data));
        }
        // Managed titles stay frozen for a full fork. Truncation reopens refresh.
        if let Some(parent) = view.bytes(TITLE_REFRESH_WATERMARK_FILE) {
            let watermark = if options.target_prompt_index.is_some() {
                b"0".to_vec()
            } else {
                parent.to_vec()
            };
            files.push((TITLE_REFRESH_WATERMARK_FILE.to_owned(), watermark));
        }
        let mut compaction_segments_copied = 0;
        if options.copy_compaction_segments {
            for (name, bytes) in view.files() {
                if Path::new(name).parent()
                    == Some(Path::new(xai_compaction_transcript::COMPACTION_DIR))
                {
                    files.push((name.to_owned(), bytes.to_owned()));
                    compaction_segments_copied += 1;
                }
            }
        }
        // A reconstructed record can reference a missing or invalid checkpoint.
        // Look up only canonical checkpoint keys already present in the snapshot.
        let mut compaction_checkpoints_copied = 0;
        for key in checkpoint_files {
            if let Some(id) = key
                .strip_prefix("compaction_checkpoints/")
                .and_then(|rest| rest.strip_suffix(".json"))
                && uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
                && let Some(bytes) = view.bytes(&key)
            {
                files.push((key, bytes.to_vec()));
                compaction_checkpoints_copied += 1;
            }
        }
        let target_dir = self.create_session_dir_owner_only(target_info)?;
        journal_v2::import(&target_dir, files)?;
        self.persist_fork_status(source_info, target_info, &target_dir, &options);

        Ok(CopySessionResult {
            chat_messages_copied: num_chat_messages,
            agent_id: minted_agent_id,
            updates_copied: num_messages,
            plan_state_copied: plan_copied,
            plan_mode_state_copied,
            signals_copied,
            tool_state_copied,
            announcement_state_copied,
            compaction_segments_copied,
            compaction_checkpoints_copied,
        })
    }

    fn persist_fork_status(
        &self,
        source_info: &Info,
        target_info: &Info,
        target_dir: &std::path::Path,
        options: &CopySessionOptions,
    ) {
        let kind = options.session_kind.as_deref().unwrap_or("fork");
        if !crate::session::fork_status::should_persist(
            kind,
            options.fork_context_source.as_deref(),
        ) {
            return;
        }
        let status = crate::session::fork_status::capture(
            kind,
            &source_info.cwd,
            &target_info.cwd,
            options.source_workspace_dir.as_deref(),
            options.prompt_display_cwd.as_deref(),
            options.target_prompt_index.is_some(),
        );
        crate::session::fork_status::persist(target_dir, &status);
    }
}

/// Counters produced by this copy that feed the fork target's summary, named so the same-typed counts cannot transpose.
struct ForkCounters {
    num_messages: usize,
    num_chat_messages: usize,
    cwd_switch_bookkeeping_generation: u64,
    inherited_prefix_len: Option<usize>,
}

/// Build the fork target's summary: counters from this copy, fork identity from `options`.
/// Every other field is either inherited from the source or reset as for a fresh session.
fn fork_summary(
    source: Summary,
    target_info: &Info,
    options: &CopySessionOptions,
    counters: ForkCounters,
) -> Summary {
    let target_worktree_identity =
        crate::session::worktree::worktree_identity_for_cwd(&target_info.cwd);
    let identity = options.mint_session_identity.then(|| {
        crate::session::persistence::mint_next_session_identity(source.agent_id.as_deref(), true)
    });
    let mut summary = Summary {
        info: target_info.clone(),
        agent_id: identity.as_ref().map(|identity| identity.agent_id.clone()),
        attempt_id: identity.map(|identity| identity.attempt_id),
        cwd_generation: source.cwd_generation,
        previous_cwd: source.previous_cwd,
        pending_cwd_switch_reminder: None,
        cwd_switch_bookkeeping_generation: counters.cwd_switch_bookkeeping_generation,
        session_summary: source.session_summary,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        num_messages: counters.num_messages,
        num_chat_messages: counters.num_chat_messages,
        current_model_id: options
            .new_model_id
            .clone()
            .map(acp::ModelId::new)
            .unwrap_or(source.current_model_id),
        parent_session_id: options.parent_session_id.clone(),
        forked_at: Some(chrono::Utc::now()),
        collection_id: None,
        next_trace_turn: 0,
        chat_format_version: CHAT_FORMAT_VERSION,
        prompt_display_cwd: options.prompt_display_cwd.clone(),
        session_kind: Some(
            options
                .session_kind
                .clone()
                .unwrap_or_else(|| "fork".to_string()),
        ),
        fork_context_source: options.fork_context_source.clone(),
        fork_parent_prompt_id: options.fork_parent_prompt_id.clone(),
        inherited_prefix_len: counters.inherited_prefix_len,
        hidden: None,
        source_workspace_dir: options.source_workspace_dir.clone(),
        git_root_dir: None,
        git_remotes: Vec::new(),
        head_commit: source.head_commit,
        head_branch: source.head_branch,
        request_id: None,
        // Fresh local grok_home, not inherited from source: the fork lives on this machine.
        grok_home: crate::session::persistence::grok_home_string(),
        last_active_at: source.last_active_at,
        generated_title: source.generated_title,
        // A fork keeps the parent's title, so whether that title was set manually carries over too
        title_is_manual: source.title_is_manual,
        // Re-derived from the target path, never inherited: the source's label describes the parent's worktree, not this one
        worktree_label: target_worktree_identity
            .as_ref()
            .map(|identity| identity.label.clone()),
        agent: source.agent.clone(),
        search_route: source.search_route,
        sandbox_profile: source.sandbox_profile,
        reasoning_effort: source.reasoning_effort,
        context_window: source.context_window,
        last_turn_summary: inherit_for_full_fork(options, source.last_turn_summary),
        last_turn_summary_prompt_id: inherit_for_full_fork(
            options,
            source.last_turn_summary_prompt_id,
        ),
        last_recap: inherit_for_full_fork(options, source.last_recap),
    };
    if options.session_kind.is_none()
        && let Some(identity) = &target_worktree_identity
    {
        summary.stamp_worktree_identity(identity);
        // An explicitly provided source still wins over the derived one.
        if let Some(source_workspace_dir) = &options.source_workspace_dir {
            summary.source_workspace_dir = Some(source_workspace_dir.clone());
        }
    }
    summary
}

/// Full forks keep the parent's turn-derived fields (last turn summary, its prompt id, the recap).
/// Partial forks (`target_prompt_index`) may drop the work they describe, so clear them rather than showing work not in the child conversation.
fn inherit_for_full_fork(options: &CopySessionOptions, value: Option<String>) -> Option<String> {
    if options.target_prompt_index.is_some() {
        None
    } else {
        value
    }
}

/// Remove `announced_failed_servers` from a copied `announcement_state.json`, preserving every other field (including ones this build doesn't know).
/// A file that doesn't parse is left as copied: the next persist rewrites it.
fn clear_announced_failure_episodes(bytes: &mut Vec<u8>) -> io::Result<()> {
    let Ok(mut state) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Ok(());
    };
    let Some(fields) = state.as_object_mut() else {
        return Ok(());
    };
    if fields.remove("announced_failed_servers").is_none() {
        return Ok(());
    }
    *bytes = serde_json::to_vec(&state).map_err(invalid_data)?;
    Ok(())
}

fn clip_copied_signals_turns(data: &mut Vec<u8>, max_turn: u32) -> io::Result<()> {
    let Ok(mut signals) = serde_json::from_slice::<crate::session::signals::SessionSignals>(data)
    else {
        return Ok(());
    };
    if signals.turn_count > max_turn {
        signals.turn_count = max_turn;
    }
    if signals.user_message_count > max_turn {
        signals.user_message_count = max_turn;
    }
    if signals.assistant_message_count > max_turn {
        signals.assistant_message_count = max_turn;
    }
    *data = serde_json::to_vec(&signals).map_err(invalid_data)?;
    Ok(())
}

pub(in crate::session::storage) fn seed_signals_turn_from_usage(
    data: &[u8],
) -> io::Result<Option<Vec<u8>>> {
    let Ok(file) = serde_json::from_slice::<crate::session::usage_file::SessionUsageFile>(data)
    else {
        return Ok(None);
    };
    let Some(max_turn) = file.turns.iter().map(|turn| turn.turn_number).max() else {
        return Ok(None);
    };
    let signals = crate::session::signals::SessionSignals {
        turn_count: max_turn,
        user_message_count: max_turn,
        ..Default::default()
    };
    Ok(Some(serde_json::to_vec(&signals).map_err(invalid_data)?))
}

pub(in crate::session::storage) fn restamp_copied_usage(
    data: &mut Vec<u8>,
    session_id: &acp::SessionId,
    max_turn: Option<u32>,
) -> io::Result<()> {
    let Ok(mut file) = serde_json::from_slice::<crate::session::usage_file::SessionUsageFile>(data)
    else {
        return Ok(());
    };
    file.session_id = session_id.to_string();
    if let Some(max_turn) = max_turn {
        file.retain_turns_through(max_turn);
    }
    *data = serde_json::to_vec_pretty(&file).map_err(invalid_data)?;
    Ok(())
}

fn invalid_data(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}
