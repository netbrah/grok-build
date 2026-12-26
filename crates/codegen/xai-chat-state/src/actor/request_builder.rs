//! ConversationRequest assembly — image compaction, pruning, repair, memory injection.

use xai_grok_sampling_types::{ConversationItem, ConversationRequest, ToolSpec, TraceContext};

use super::ChatStateActor;
use crate::events::ChatStateEvent;
use crate::image_budget::{
    ImageBudgetOutcome, apply_image_budget_with_limits, image_budget_limits,
};
use crate::types::PruningConfig;

/// Placeholder inserted when a tool result is hard-cleared.
/// `pub(super)` so `mutations.rs` can use the same string on the retained conversation.
pub(super) const HARD_CLEAR_PLACEHOLDER: &str = "[Tool result omitted — too old]";

/// Separator inserted between head and tail in soft-trimmed results.
const SOFT_TRIM_SEPARATOR: &str = "\n\n[…trimmed…]\n\n";

impl ChatStateActor {
    pub(super) async fn accept_memory_update(
        &mut self,
        expected: crate::TurnHead,
        item: ConversationItem,
    ) -> bool {
        use crate::conversation_util::{appended_memory_context, is_memory_delta, memory_context};
        if self.turn_head() != expected
            || self.has_dangling_tool_calls()
            || self.state.memory_withheld
        {
            return false;
        }
        let initialized = memory_context(&self.state.conversation).is_some();
        if is_memory_delta(&item) {
            if !initialized {
                return false;
            }
        } else if initialized {
            return false;
        } else if let ConversationItem::System(system) = &item {
            let Some(sequence) = self.next_prompt_rewrite() else {
                return false;
            };
            let mut items = self.state.conversation.clone();
            if memory_context(std::slice::from_ref(&item)).is_none()
                || !inject_memory_reminder(&mut items, &system.content)
            {
                return false;
            }
            self.replace_conversation_guarded(items);
            if self.state.pending_rewrite.is_some() && !self.settle_history_rewrite().await {
                return false;
            }
            self.prompt_rewrite = sequence;
            return true;
        } else if appended_memory_context(&item).is_none() {
            return false;
        }
        self.push_user_message(item);
        true
    }

    pub(super) async fn revoke_memory_context(&mut self) {
        let mut items = self.state.conversation.clone();
        if crate::conversation_util::remove_memory_context(&mut items) {
            self.prompt_rewrite = self.next_prompt_rewrite().unwrap_or(u64::MAX);
            self.replace_conversation_guarded(items);
            self.state.memory_withheld =
                self.state.pending_rewrite.is_some() && !self.settle_history_rewrite().await;
        } else {
            self.state.memory_withheld = false;
        }
    }

    /// Build a `ConversationRequest` from current actor state (image eviction, prune, memory reminder).
    /// The command handler already ran integrity repair on the actor conversation before this clone.
    /// Do not re-run dangling/dedup repair on the clone — those would be O(n) no-ops.
    pub(super) async fn build_conversation_request(
        &mut self,
        config: &xai_grok_sampling_types::SamplingConfig,
        pinned_prompt: Option<&str>,
        tool_definitions: Vec<ToolSpec>,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> Option<ConversationRequest> {
        let needs_prune = should_prune(self.state.total_tokens, config.context_window);
        let mut inserted_untagged = None;
        let mut memory_reminder = memory_reminder.filter(|_| !self.state.memory_withheld);
        if persist_memory_reminder
            && let Some(reminder) = memory_reminder.take()
            && let Some(sequence) = self.next_prompt_rewrite()
        {
            let mut updated = self.state.conversation.clone();
            if inject_memory_reminder(&mut updated, &reminder) {
                if self.persistence.acked_history_rewrites() {
                    self.stage_rewrite(updated, false, false);
                    if !self.settle_history_rewrite().await {
                        return None;
                    }
                } else {
                    self.snapshot_turn_slice();
                    self.persistence.replace_history(&updated);
                    self.state.conversation = updated;
                    self.note_history_change();
                    self.rebase_turn_capture_offset();
                }
                if crate::conversation_util::split_memory_context(&reminder)
                    .1
                    .is_none()
                {
                    inserted_untagged = Some(reminder);
                }
                self.prompt_rewrite = sequence;
            } else {
                memory_reminder = Some(reminder);
            }
        }
        let (trigger_bytes, reclaim_target_bytes) = image_budget_limits(config.max_request_bytes);
        let budgeted = apply_image_budget_with_limits(
            self.state.conversation.clone(),
            trigger_bytes,
            reclaim_target_bytes,
        );
        let ImageBudgetOutcome {
            body_bytes,
            body_bytes_after,
            inline_images,
            needs_image_compaction,
            evicted,
        } = budgeted.outcome;
        let mut items = budgeted.items;
        if self.state.memory_withheld {
            crate::conversation_util::remove_memory_context(&mut items);
        }
        if inline_images > 0 {
            self.send_event(ChatStateEvent::ImageBudget {
                body_bytes,
                trigger_bytes,
                reclaim_target_bytes,
                inline_images,
                needs_image_compaction,
                evicted,
                body_bytes_after,
            });
        }
        if let Some(prompt) = pinned_prompt
            && !matches!(items.first(), Some(ConversationItem::System(_)))
        {
            let instructions = crate::conversation_util::split_memory_context(prompt).0;
            items.insert(0, ConversationItem::system(instructions));
        }
        if let Some(prompt) = pinned_prompt
            && let Some(ConversationItem::System(system)) = items.first_mut()
        {
            // A first-turn memory reminder may have landed after opening capture.
            if system.content.as_ref() != prompt {
                system.content =
                    crate::conversation_util::with_current_memory(prompt, &system.content);

                if let Some(reminder) = inserted_untagged {
                    inject_memory_reminder(&mut items, &reminder);
                }
            }
        }
        if self.prompt_rewrite != 0 {
            self.mark_prompt_rewrite(&mut items);
        }
        if needs_prune {
            prune_conversation(&mut items, &self.pruning_config);
        }
        if let Some(reminder) = memory_reminder {
            inject_memory_reminder(&mut items, &reminder);
        }
        items = crate::compaction_utils::ModelRequestHistory::from_raw(items).into_items();

        let request = xai_grok_sampling_types::HistoryProjector::compile_prefix(
            config,
            ConversationRequest {
                items,
                tools: tool_definitions,
                user_id: msgw_user_id_hash(),
                x_grok_conv_id: Some(conv_id),
                x_grok_req_id: Some(req_id),
                trace,
                ..Default::default()
            },
            xai_grok_sampling_types::PrefixPurpose::Main,
        );
        Some(request)
    }

    pub(super) fn prune_items_for_turn_request(
        &self,
        mut items: Vec<ConversationItem>,
        window: std::num::NonZeroU64,
    ) -> Vec<ConversationItem> {
        if should_prune(self.state.total_tokens, window) {
            prune_conversation(&mut items, &self.pruning_config);
        }
        items
    }
}

// ============================================================================
// Pruning (standalone functions, no actor state needed)
// ============================================================================

/// Deterministic opaque hash of the OS user identity for wire
/// `metadata.user_id` (MGW F2, apex-ayl.113; apex-ayl.109 as amended by
/// FIX-PASS 4: OS-user hash, always-emit on the main-turn actor path).
///
/// Identity: unix — `getpwuid_r(geteuid())` → `pw_name` (fallback env `USER`,
/// then `LOGNAME`); windows — env `USERNAME`, prefixed `USERDOMAIN + "\"`
/// when `USERDOMAIN` is set (the Windows identity is domain-scoped).
///
/// Hash (binding input spec, versioned): SHA-256 over
/// `grok-responses:metadata-user-id:v1:<identity>` → 64-char lowercase hex.
/// Deterministic across sessions AND machines for the same OS identity.
/// Unresolvable identity ⇒ `None` ⇒ `metadata` omitted (pre-cut body parity).
/// Process-memoized.
fn msgw_user_id_hash() -> Option<String> {
    static MEMO: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    MEMO
        .get_or_init(|| {
            fn identity() -> Option<String> {
                #[cfg(unix)]
                {
                    let mut buf = vec![0u8; 1024];
                    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
                    let mut result: *mut libc::passwd = std::ptr::null_mut();
                    let rc = unsafe {
                        libc::getpwuid_r(
                            libc::geteuid(),
                            &mut pwd,
                            buf.as_mut_ptr() as *mut libc::c_char,
                            buf.len(),
                            &mut result,
                        )
                    };
                    if rc == 0 && !pwd.pw_name.is_null() {
                        if let Ok(name) =
                            unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_str()
                        {
                            return Some(name.to_owned());
                        }
                    }
                    std::env::var("USER").ok().or_else(|| std::env::var("LOGNAME").ok())
                }
                #[cfg(not(unix))]
                {
                    let name = std::env::var("USERNAME").ok()?;
                    Some(match std::env::var("USERDOMAIN") {
                        Ok(domain) => format!("{domain}\\{name}"),
                        Err(_) => name,
                    })
                }
            }
            identity().map(|identity| {
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(format!("grok-responses:metadata-user-id:v1:{identity}"));
                format!("{:x}", hasher.finalize())
            })
        })
        .clone()
}

/// Check whether pruning should run based on context utilization.
///
/// Returns `true` when `total_tokens` exceeds 50% of `context_window`.
pub(crate) fn should_prune(total_tokens: u64, context_window: std::num::NonZeroU64) -> bool {
    total_tokens > context_window.get() / 2
}

/// Prune old, large tool results from the conversation in place.
/// Turn age is estimated by walking backward and counting `User` items.
pub(crate) fn prune_conversation(conversation: &mut [ConversationItem], config: &PruningConfig) {
    if !config.enabled {
        return;
    }

    let mut turn_from_end: usize = 0;
    let mut seen_first_user = false;

    for item in conversation.iter_mut().rev() {
        if matches!(item, ConversationItem::User(_)) {
            if seen_first_user {
                turn_from_end += 1;
            }
            seen_first_user = true;
            continue;
        }

        let ConversationItem::ToolResult(tool_result) = item else {
            continue;
        };

        // Never prune recent turns.
        if turn_from_end < config.keep_last_n_turns {
            continue;
        }

        // Hard clear: very old tool results → replace entirely.
        if turn_from_end >= config.hard_clear_age_turns {
            if tool_result.content.as_ref() != HARD_CLEAR_PLACEHOLDER {
                tool_result.content = std::sync::Arc::<str>::from(HARD_CLEAR_PLACEHOLDER);
            }
            continue;
        }

        // Soft trim: large tool results → keep head + tail.
        let content_len = tool_result.content.chars().count();
        if content_len > config.soft_trim_threshold {
            let head = safe_char_slice(&tool_result.content, 0, config.soft_trim_head);
            let tail = safe_char_slice_tail(&tool_result.content, config.soft_trim_tail);
            tool_result.content =
                std::sync::Arc::<str>::from(format!("{head}{SOFT_TRIM_SEPARATOR}{tail}"));
        }
    }
}

// ============================================================================
// Memory reminder injection
// ============================================================================

/// Install a reminder once. A retry may present a newly rendered candidate
/// after another build has already accepted a different manifest.
pub(super) fn inject_memory_reminder(items: &mut Vec<ConversationItem>, reminder: &str) -> bool {
    let reminder = reminder.trim();
    if reminder.is_empty() || crate::conversation_util::memory_context(items).is_some() {
        return false;
    }
    if let Some(ConversationItem::System(sys)) = items.first_mut() {
        if sys.content.trim_end() == reminder {
            return false;
        }
        sys.content = if sys.content.is_empty() {
            reminder.into()
        } else {
            format!("{}\n\n{reminder}", sys.content.trim_end_matches('\n')).into()
        };
    } else {
        items.insert(0, ConversationItem::system(reminder));
    }
    true
}

// ============================================================================
// String helpers
// ============================================================================

fn safe_char_slice(s: &str, start: usize, count: usize) -> String {
    s.chars().skip(start).take(count).collect()
}

fn safe_char_slice_tail(s: &str, count: usize) -> String {
    let total = s.chars().count();
    if count >= total {
        return s.to_string();
    }
    s.chars().skip(total - count).collect()
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn should_prune_gating() {
        use std::num::NonZeroU64;
        let cw = NonZeroU64::new(10000).unwrap();
        assert!(!should_prune(1000, cw)); // 10%
        assert!(should_prune(6000, cw)); // 60%
        assert!(!should_prune(5000, cw)); // 50% exact (> not >=)
    }

    #[test]
    fn prune_disabled_is_noop() {
        let mut conv = vec![ConversationItem::tool_result("c1", "x".repeat(10_000))];
        let config = PruningConfig {
            enabled: false,
            ..Default::default()
        };
        prune_conversation(&mut conv, &config);
        let [ConversationItem::ToolResult(tr)] = conv.as_slice() else {
            panic!("expected one tool result: {conv:?}")
        };
        assert_eq!(tr.content.len(), 10_000);
    }

    #[test]
    fn inject_memory_into_existing_system() {
        let mut items = vec![
            ConversationItem::system("You are helpful."),
            ConversationItem::user("hi"),
        ];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        if let Some(ConversationItem::System(sys)) = items.first() {
            assert!(sys.content.contains("Remember: user likes rust"));
            assert!(sys.content.starts_with("You are helpful."));
        }
        assert_eq!(items.len(), 2); // no new item added
    }

    #[test]
    fn inject_memory_prepends_when_no_system() {
        let mut items = vec![ConversationItem::user("hi")];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        assert_eq!(items.len(), 2);
        assert!(matches!(items.first(), Some(ConversationItem::System(_))));
    }

    // MGW F2 (apex-ayl.113, FIX-PASS 4): the expected `metadata.user_id`
    // value, re-derived in-test from the versioned spec input (hermetic:
    // no hard-coded username). Shared with the actor test rig (tests.rs).
    #[cfg(test)]
    pub(crate) fn mgw_f2_expected_user_id_hash() -> Option<String> {
        fn identity() -> Option<String> {
            #[cfg(unix)]
            {
                let mut buf = vec![0u8; 1024];
                let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
                let mut result: *mut libc::passwd = std::ptr::null_mut();
                let rc = unsafe {
                    libc::getpwuid_r(
                        libc::geteuid(),
                        &mut pwd,
                        buf.as_mut_ptr() as *mut libc::c_char,
                        buf.len(),
                        &mut result,
                    )
                };
                if rc == 0 && !pwd.pw_name.is_null() {
                    if let Ok(name) = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_str()
                    {
                        return Some(name.to_owned());
                    }
                }
                std::env::var("USER").ok().or_else(|| std::env::var("LOGNAME").ok())
            }
            #[cfg(not(unix))]
            {
                let name = std::env::var("USERNAME").ok()?;
                Some(match std::env::var("USERDOMAIN") {
                    Ok(domain) => format!("{domain}\\{name}"),
                    Err(_) => name,
                })
            }
        }
        identity().map(|identity| {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(format!("grok-responses:metadata-user-id:v1:{identity}"));
            format!("{:x}", hasher.finalize())
        })
    }

    #[test]
    fn mgw_f2_user_id_hash_is_deterministic_spec_input_sha256() {
        // U-RED-3b: process-memoized, 64 lowercase hex, and equal to the
        // SHA-256 of the §3.5 spec input for THIS process's OS identity.
        let first = msgw_user_id_hash();
        let second = msgw_user_id_hash();
        assert_eq!(first, second, "process-memoized: stable across calls");
        let hash = first
            .as_deref()
            .expect("identity resolves on any CI box (passwd/env fallback)");
        assert_eq!(hash.len(), 64, "SHA-256 hex is 64 chars: {hash:?}");
        assert!(
            hash.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "lowercase hex only: {hash:?}"
        );
        let expected = mgw_f2_expected_user_id_hash();
        assert_eq!(
            first, expected,
            "must equal SHA-256 of the versioned spec input for the \
             test process's own uid"
        );
    }
}
