//! Rewind concern for `SessionActor`: rewind points, cross-compaction replay detection, and `handle_rewind`.

use super::*;
use crate::session::helpers::rewind_preview::rewind_prompt_preview;

impl SessionActor {
    pub(super) async fn close_rewind_window(&self) {
        let mut state = self.state.lock().await;
        state.rewindable = false;
    }

    /// Returns the `prompt_index → num_file_snapshots` map from the on-disk snapshot index (independent of the chat-state prompt index).
    /// The bridge joins these onto the server's rewind points.
    pub(super) async fn rewind_file_counts(&self) -> std::collections::HashMap<usize, usize> {
        self.file_state_tracker
            .get_rewind_point_metas()
            .await
            .into_iter()
            .map(|m| (m.prompt_index, m.num_file_snapshots))
            .collect()
    }

    /// Get available rewind points for this session.
    /// Every prompt is a checkpoint: the list always contains `[0, 1, ..., N-1]` where N is the current prompt_index.
    /// File snapshots may or may not exist for each checkpoint (indicated by `has_file_changes`).
    pub(super) async fn get_rewind_points(&self) -> RewindPointsResponse {
        // Metadata only: don't load the (huge) file-content snapshots just to render the picker
        let file_metas = self.file_state_tracker.get_rewind_point_metas().await;

        // Query prompt state from the chat state actor.
        let snapshot = self.chat_state_handle.snapshot().await;
        let (prompts, current_prompt_index) = match snapshot {
            Some(ref s) => (s.prompt_texts.clone(), s.prompt_index),
            None => (vec![], 0),
        };

        // Build a lookup of which prompt indices have file snapshots.
        let file_meta_map: std::collections::HashMap<
            usize,
            &xai_grok_workspace::session::file_state::RewindPointMeta,
        > = file_metas.iter().map(|m| (m.prompt_index, m)).collect();

        // Generate a rewind point for every prompt 0..current_prompt_index.
        let rewind_points = (0..current_prompt_index)
            .map(|idx| {
                let prompt_preview = prompts
                    .get(idx)
                    .map(String::as_str)
                    .and_then(rewind_prompt_preview);

                let file_meta = file_meta_map.get(&idx);
                let num_file_snapshots = file_meta.map_or(0, |m| m.num_file_snapshots);
                let created_at = file_meta
                    .map(|m| m.created_at.to_rfc3339())
                    .unwrap_or_default();

                RewindPointInfo {
                    prompt_index: idx,
                    created_at,
                    num_file_snapshots,
                    has_file_changes: num_file_snapshots > 0,
                    prompt_preview,
                }
            })
            .collect();

        RewindPointsResponse { rewind_points }
    }

    /// Load user prompts from the selected branch in chronological order.
    /// `RewindMarker` entries truncate the list back to the marker's target so only prompts from the current timeline are returned.
    /// Uses [`PromptExtractIterator`] which peeks at the `update.sessionUpdate` discriminant field without fully deserialising every notification.
    pub(super) fn load_user_prompts_from_updates(
        updates_path: &std::path::Path,
    ) -> std::io::Result<Vec<String>> {
        use crate::session::storage::{PromptExtractIterator, collect_prompts_from_events};

        let Some(iter) = PromptExtractIterator::open(updates_path)? else {
            return Ok(vec![]);
        };

        tracing::debug!(
            path = %updates_path.display(),
            "load_user_prompts_from_updates: starting selective scan"
        );

        let prompts = collect_prompts_from_events(iter);

        tracing::debug!(
            prompt_count = prompts.len(),
            "load_user_prompts_from_updates: done"
        );

        Ok(prompts)
    }

    /// "Rewind to N" restores the state from before prompt N ran; prompts 0..N-1 are kept.
    /// `All`: roll back both conversation and files.
    /// `ConversationOnly`: roll back conversation, leave files untouched.
    pub(super) async fn handle_rewind(
        &self,
        request: RewindRequest,
    ) -> anyhow::Result<RewindResponse> {
        let target_index = request.target_prompt_index;
        let mode = request.mode;
        let wants_file_revert = matches!(mode, RewindMode::All | RewindMode::FilesOnly);
        let wants_conversation_rewind =
            matches!(mode, RewindMode::All | RewindMode::ConversationOnly);
        let _strip_guard = if request.force && wants_conversation_rewind {
            Some(self.prepare_image_strips_for_rewind().await)
        } else {
            None
        };

        // Validate: target must be less than current prompt_index
        // FilesOnly reverts the on-disk snapshot index (bounded by `get_rewind_points`, not the conversation), so it is exempt
        // In bridge mode the conversation lives server-side and the chat-state prompt index is empty
        // Keep the original image through the slow file checks and replay. The
        // owner compares that exact conversation before accepting the branch.
        let source = if wants_conversation_rewind {
            Some(
                self.chat_state_handle
                    .snapshot()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("rewind source unavailable"))?,
            )
        } else {
            None
        };
        let current_prompt_index = source.as_ref().map_or(0, |s| s.prompt_index);
        if mode != RewindMode::FilesOnly && target_index >= current_prompt_index {
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files: vec![],
                clean_files: vec![],
                conflicts: vec![],
                prompt_text: None,
                error: Some(format!(
                    "Cannot rewind to prompt #{} — current prompt index is {}. \
                     Valid targets: 0..{}",
                    target_index,
                    current_prompt_index,
                    current_prompt_index.saturating_sub(1)
                )),
            });
        }

        // ── Build file revert preview (for All and FilesOnly modes) ─────
        let mut clean_files = Vec::new();
        let mut conflicts = Vec::new();

        // Collect files that would be reverted and detect conflicts; this is read-only
        let mut files_to_revert: std::collections::HashMap<
            xai_grok_workspace::session::file_state::FlexiblePath,
            Option<String>,
        > = std::collections::HashMap::new();

        if wants_file_revert {
            let all_points = self.file_state_tracker.get_rewind_points().await;

            for point in all_points.iter().filter(|p| p.prompt_index >= target_index) {
                for (path, before_snapshot) in &point.file_snapshots {
                    // Only keep the earliest snapshot for each file
                    files_to_revert
                        .entry(path.clone())
                        .or_insert_with(|| before_snapshot.content.clone());
                }
            }

            // Build conflict/clean lists for the preview
            for path in files_to_revert.keys() {
                let current_content = self
                    .tool_context
                    .fs
                    .try_read_to_string(path)
                    .await
                    .unwrap_or(None);

                // Find the latest after_snapshot for this file (what the agent most recently left it as) for conflict detection
                let after_content = all_points
                    .iter()
                    .rev()
                    .find_map(|p| p.after_snapshots.get(path))
                    .and_then(|s| s.content.clone());

                let is_clean = current_content == after_content;

                if is_clean {
                    clean_files.push(path.to_string());
                } else {
                    let conflict_type = if current_content.is_none() && after_content.is_some() {
                        "deleted_externally"
                    } else if current_content.is_some() && after_content.is_none() {
                        "created_externally"
                    } else {
                        "modified_externally"
                    };
                    conflicts.push(RewindConflictInfo {
                        path: path.to_string(),
                        conflict_type: conflict_type.to_string(),
                    });
                }
            }
        }

        // Validate the checkpoint before any file or conversation change.
        // The owner orders the pin after buffered updates in its local FIFO.
        // Compaction breaks the correspondence between prompt indices and
        // User items. Even targets after the compaction need update replay.
        let replay = if source
            .as_ref()
            .is_some_and(|s| s.last_compaction_prompt_index.is_some())
        {
            let (respond_to, rx) = tokio::sync::oneshot::channel();
            self.notifications
                .persistence_tx
                .send(PersistenceMsg::SyncAndPin { respond_to })
                .map_err(|_| anyhow::anyhow!("rewind snapshot unavailable"))?;
            let snapshot = rx.await??;
            let result = tokio::task::spawn_blocking(move || {
                crate::session::helpers::replay::replay_snapshot(&snapshot, target_index)
            })
            .await?;
            match result {
                Ok(result) if result.prompt_index_reached == target_index => Some(result),
                result => {
                    let message = result.err().map(|e| e.to_string()).unwrap_or_else(|| {
                        "the selected branch no longer contains the requested prompt".to_owned()
                    });
                    return Ok(RewindResponse {
                        success: false,
                        target_prompt_index: target_index,
                        mode,
                        reverted_files: vec![],
                        clean_files,
                        conflicts,
                        prompt_text: None,
                        error: Some(format!(
                            "Cannot rewind to prompt #{target_index}: {message}"
                        )),
                    });
                }
            }
        } else {
            None
        };

        // ── Preview mode (force=false): pure dry run, no mutations ────
        // Return what WOULD happen so the TUI can show a confirmation modal
        if !request.force {
            let error = if !conflicts.is_empty() {
                Some("External modifications detected. Confirm to revert anyway.".to_string())
            } else {
                None
            };
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files: vec![],
                clean_files,
                conflicts,
                prompt_text: None,
                error,
            });
        }

        // ── Commit mode (force=true): execute the rewind ─────────────

        // Execute conversation rewind
        let mut prompt_text: Option<String> = None;
        if let Some(mut snap) = source {
            prompt_text = snap.prompt_texts.get(target_index).cloned();
            let mut conversation = std::mem::take(&mut snap.conversation);
            let expected = xai_chat_state::CompactionSnapshot::of(&conversation);
            if let Some(replay_result) = replay {
                tracing::info!(
                    target_index,
                    prompt_index_reached = replay_result.prompt_index_reached,
                    conversation_len = replay_result.conversation.len(),
                    "Cross-compaction rewind: conversation reconstructed via replay"
                );
                // The rebuilt conversation drops the summary unless a checkpoint survived
                // Carry the recomputed marker to the snapshot restore so the stale value isn't reused
                snap.last_compaction_prompt_index = replay_result.last_compaction_prompt_index;
                // The replay result may or may not include the session preamble (System and User(user_info)).
                // Before compaction, replay only accumulates the original user and agent turns.
                // Prepend System and the original User(user_info) so the model sees the same preamble it originally saw.
                if matches!(
                    replay_result.conversation.first(),
                    Some(ConversationItem::System(_))
                ) {
                    conversation = replay_result.conversation;
                } else {
                    // Keep System (index 0)
                    // Replace User(user_info) at index 1 with the original from the checkpoint if available, otherwise keep the current one
                    //
                    // These are the only raw-index conversation cuts in the shell, and
                    // `sampling::conversation::tests` pins that count: they keep the
                    // session PREAMBLE (`System` at 0, `User(user_info)` at 1), so index 1
                    // cannot be a discovery half, and everything from the cut onward is
                    // replaced wholesale by the replayed conversation — which the replay
                    // path itself cut pair-atomically. A pair therefore cannot straddle
                    // either trim (apex-waj.21 review F-4).
                    if let Some(ui0) = replay_result.original_user_info {
                        conversation.truncate(1); // keep System only
                        conversation.push(ConversationItem::user(ui0));
                    } else {
                        conversation.truncate(2); // keep System + current user_info
                    }
                    conversation.extend(replay_result.conversation);
                }
            } else {
                // Standard rewind: truncate the in-memory conversation
                // "Rewind to N" means restoring the state from before prompt N ran, keeping prompts 0..N-1; target 0 keeps only the session preamble
                crate::sampling::conversation::truncate_conversation_for_prompt(
                    &mut conversation,
                    target_index,
                );
            }

            self.cancel_active_sampling_requests();
            self.cancel_pending_image_strips_for_rewind();
            self.cancel_pending_model_bound_strips_for_rewind();
            let (respond_to, rx) = tokio::sync::oneshot::channel();
            self.notifications
                .persistence_tx
                .send(PersistenceMsg::Rewind {
                    expected,
                    items: conversation.clone(),
                    target: target_index,
                    respond_to,
                })
                .map_err(|_| anyhow::anyhow!("rewind owner unavailable"))?;
            rx.await??;

            // The checked commit moved the branch and published the selected
            // updates. Install conversation, counters and marker as one image.
            snap.conversation = conversation;
            snap.prompt_index = target_index;
            snap.prompt_texts.truncate(target_index);
            snap.estimate_at_last_response = 0;
            self.chat_state_handle.restore_rewound_history(snap);
            if let Ok(mut pending) = self.rewind_pending_prompt.lock() {
                *pending = prompt_text.clone();
            }

            // The conversation shrank: clear budget-based (size/schema) and stale per-turn suppression so compaction can run on the smaller context
            // Account-state suppression (credit/auth sets SUPPRESS_UNTIL_SUCCESS) isn't budget-related, so it persists until a successful model call
            if self
                .compaction
                .auto_compact_suppressed
                .load(std::sync::atomic::Ordering::Relaxed)
                != crate::session::compaction_config::SUPPRESS_UNTIL_SUCCESS
            {
                self.compaction.auto_compact_suppressed.store(
                    crate::session::compaction_config::SUPPRESS_NONE,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }

            // The rewind may have dropped failed-server reminders with the truncated turns, so still-down servers must re-announce
            // See rearm_failed_server_announcements for why connected fingerprints stay latched
            self.rearm_failed_server_announcements().await;

            // The turn summary and recap describe turns the rewind just removed
            // Abort in-flight side-calls and clear the persisted copies so session lists don't show stale work
            // Bumping the recap epoch stops an in-flight recap from committing (and re-persisting `last_recap`) after the clear below
            self.recap_epoch.set(self.recap_epoch.get().wrapping_add(1));
            self.abort_turn_summary();
            self.abort_title_refresh();
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::LastTurnSummary(None));
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::LastRecap(None));

            // Re-derive the AUTO title-refresh checkpoint from the shortened conversation.
            // A rewind below a checkpoint re-opens refreshing, while one still past the window stays frozen.
            // Persist it so the reopened state survives resume (unlike compaction, a rewind genuinely removes the turns those checkpoints described).
            let session_dir = crate::session::persistence::session_dir(&self.session_info);
            if !crate::session::persistence::title_is_manual_in_dir(&session_dir) {
                let post_rewind_turns = crate::session::helpers::session_recap::main_turn_count(
                    &self.chat_state_handle.get_conversation().await,
                );
                let idx = crate::session::helpers::session_summary::checkpoints_reached(
                    post_rewind_turns,
                );
                self.next_title_refresh_idx.set(idx);
                crate::session::helpers::session_summary::save_title_refresh_watermark(
                    &session_dir,
                    idx,
                );
            }
        }

        self.signals_handle().mark_reverted();
        // Execute file revert
        let mut reverted_files = Vec::new();
        if wants_file_revert {
            for (rel_path, content) in files_to_revert {
                match &content {
                    Some(data) => {
                        if let Err(e) = self
                            .tool_context
                            .fs
                            .write_file(&rel_path, data.as_bytes())
                            .await
                        {
                            tracing::warn!(?e, "Failed to restore file during rewind");
                            continue;
                        }
                    }
                    None => {
                        if self
                            .tool_context
                            .fs
                            .exists(&rel_path)
                            .await
                            .unwrap_or(false)
                            && let Err(e) = self.tool_context.fs.delete_file(&rel_path).await
                        {
                            tracing::warn!(?e, "Failed to delete file during rewind");
                            continue;
                        }
                    }
                }
                reverted_files.push(rel_path.to_string());
            }
        }

        // Update the file state tracker to reflect the rewind.
        if wants_file_revert {
            // All/FilesOnly: files were reverted and the snapshots are now stale, so truncate them
            self.file_state_tracker.truncate_from(target_index).await;
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::TruncateRewindPoints {
                    from_index: target_index,
                });
        } else if wants_conversation_rewind {
            // ConversationOnly: files are untouched but the conversation is rewound.
            self.merge_rewind_tracker_from(target_index).await;
        }

        Ok(RewindResponse {
            success: true,
            target_prompt_index: target_index,
            mode,
            reverted_files,
            clean_files: vec![],
            conflicts,
            prompt_text,
            error: None,
        })
    }

    /// `ConversationOnly` rewind-tracker bookkeeping: merge the discarded prompts' file effects (`>= target_index`) into the previous rewind point.
    /// The merge means a lazily-unloaded or partial tracker can't truncate history off disk.
    /// No normalize_to_relative needed: per-turn persistence already normalized the on-disk points (turn.rs, before PersistenceMsg::RewindPoint).
    pub(super) async fn merge_rewind_tracker_from(&self, target_index: usize) {
        self.file_state_tracker
            .merge_and_remove_from(target_index)
            .await;
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::MergeRewindPointsFrom { target_index });
    }

    /// Out-of-band history repair (`x.ai/session/repair`) for a resident session.
    /// Runs `xai_chat_state::compaction_utils::repair_history` inside the chat-state actor, then flushes persistence.
    /// The flush must finish before the caller sees success.
    pub(super) async fn handle_repair_history(
        &self,
        dry_run: bool,
    ) -> anyhow::Result<xai_chat_state::compaction_utils::HistoryRepairReport> {
        // Per-session flag, NOT `tool_context.is_turn_active`, which is the agent-wide coordinator flag shared by all sessions
        // Using it refuses repair of an idle session while any other session runs a turn, and another session's turn end could clear it mid-turn
        let turn_flag = self.session_turn_active.clone();
        if turn_flag.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!(xai_chat_state::commands::RepairHistoryBlocked);
        }

        let report = self
            .chat_state_handle
            .repair_history(dry_run, Some(turn_flag))
            .await
            .ok_or_else(|| anyhow::anyhow!("chat-state actor unavailable"))?
            .map_err(anyhow::Error::new)?;

        if report.changed() && !dry_run {
            // Flush barrier: success must mean the rewrite is on disk.
            let (flush_tx, flush_rx) = tokio::sync::oneshot::channel();
            if self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::FlushAndAck {
                    respond_to: flush_tx,
                })
                .is_err()
                || !matches!(flush_rx.await, Ok(Ok(())))
            {
                anyhow::bail!("history repaired in memory but the persistence flush failed");
            }
            tracing::warn!(
                session_id = %self.session_info.id.0,
                duplicates_removed = report.duplicates_removed,
                stripped_tool_result_ids = ?report.stripped_tool_result_ids,
                synthetic_results_inserted = report.synthetic_results_inserted,
                "session history repaired"
            );
        }

        Ok(report)
    }
}
