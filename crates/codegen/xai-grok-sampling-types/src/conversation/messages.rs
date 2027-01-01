//! Wire builder for the Anthropic `/v1/messages` request.
//!
//! The builder pipeline (binding order) repairs the translated history
//! before it is serialized:
//!
//! 1. **item-level orphan cleanup** ([`clean_orphaned_items`], MW-1 D5
//!    stage 1) — tool calls with no result and results with no call are
//!    removed pre-translation;
//! 2. **translate** (MW-1 D5 stage 2) — items become `Message`s (this
//!    file's mapping loop). Two MW-2 rules run inside the translation:
//!    **R1 same-role merge** — consecutive user-role content (user text
//!    blocks AND tool_result blocks) accumulates into ONE user message
//!    (xli `append_to_role`, wire.rs:1071; Vertex/proxy-class shape
//!    determinism), and **R8 model-identity suppression** — a Reasoning
//!    item's Thinking block is suppressed when its owner (the shared
//!    forward skip-None rule, `projection::forward_owner_models`) is
//!    `Some(m)` with `m` not the request slug and not both Claude, or when
//!    no owner exists and the block is signed (t4″). A row's own same-slug
//!    thinking is never suppressed; Claude-owned blocks on a Claude row are
//!    forwarded, including from a different Claude model. A None/empty
//!    request model makes the rule a no-op;
//! 3. **message-level adjacency cleanup** (MW-1 D5 stage 3,
//!    [`clean_orphaned_blocks_by_adjacency`]) — a `tool_use` survives only
//!    if the immediately following user message carries its `tool_result`,
//!    and vice versa; emptied messages are removed (user and assistant);
//! 4. **leading-assistant repair** (MW-2 D2) — a message list beginning on
//!    an assistant message gets a synthetic leading user turn
//!    `[Continue]` (unconditional — a head has no result awaiting). Runs
//!    after the adjacency cleanup (so a stripped leading assistant cannot
//!    leave two consecutive user messages) and before the hoist/strip/
//!    trailing-repair;
//! 5. **tool_result hoist** (MW-1 D5 stage 4,
//!    [`hoist_tool_results_to_front`]) — within a user message,
//!    `tool_result` blocks are stable-partitioned to the front (Vertex
//!    backed endpoints reject the other ordering); live since R1 produces
//!    merged messages mixing tool_result and text blocks;
//! 6. **thinking replay** (MW-1 D5 stage 5,
//!    [`strip_thinking_blocks`]) — `replay_older` (the row key
//!    `thinking_replay`: `None`/default = ON, `"off"` = legacy) selects the
//!    policy: cap-aware verbatim replay, where the cap drops thinking only
//!    as an oldest contiguous run of assistant messages before the last real
//!    user message (over `MAX_OLDER_THINKING_REPLAY_TOKENS`, or no
//!    non-thinking block), and never inside the open turn; or the LEGACY
//!    one-request strip (non-latest messages lose all thinking blocks; the
//!    latest keeps a block only as a verbatim pair; signature-only blocks
//!    dropped; `RedactedThinking` dropped). Emptied assistant messages are
//!    removed in both. R8's suppression runs BEFORE this strip (the strip is a
//!    superset gate over what R8 leaves behind);
//! 7. **trailing-assistant repair** (MW-1 D5 stage 6,
//!    [`repair_trailing_assistant`]) — a history ending on an assistant
//!    message gets a synthetic user sentinel (`[Awaiting tool result]` /
//!    `[Continue]`), because the proxy-routed endpoints reject assistant
//!    prefill;
//! 8. **cache-control window** (MW-1 D5 stage 7,
//!    [`apply_cache_breakpoints`]) — runs last, so its tip can land on the
//!    synthetic sentinel user.
//!
//! Provenance: MW-1 messages-wire semantics + MW-2 builder strictness
//! (grok/plans/MW-1-spec.md + MW-2-spec.md) — re-expressed, never
//! copied; donors pinned in grok/plans/donors.md:
//! - xli@3d4a08271e (primary) + xli@6d3784158c (audited-ledger), donor
//!   file `codex-rs/provider-anthropic/src/wire.rs`: the MW-1 D5 stage
//!   fns (line numbers as of this backfill) — `clean_orphaned_items`
//!   :79, `clean_orphaned_blocks_by_adjacency` :136,
//!   `strip_thinking_blocks` :266, `hoist_tool_results_to_front` :326,
//!   `repair_trailing_assistant` :374, `apply_cache_breakpoints` :448 —
//!   and MW-2 R1 same-role merge (xli `append_to_role`, wire.rs:1071,
//!   verified at pin; the SHA-less inline refs in this doc resolve to
//!   it).
//! - hyper-grok-build@45e984f3 — MW-2 R8 model-identity thinking
//!   suppression, re-expressing
//!   `packages/ai/xai-grok-sampler/src/pi_messages.rs:1050`
//!   (`identity_mismatch_falls_back_to_portable_text_and_tool_calls`;
//!   endpoint-identity → model-id-identity divergence per MW-2-spec).
//!   HY's MW-2 bedrock/pi wire-evidence tests sit in the sibling
//!   `messages.rs` (8 markers), not this file.
//! Before this header only the companion tests were SHA-marked
//! (DESIGN-AUDIT-1 gap G3).

use super::*;

/// D5 stage 1 — item-level orphan cleanup (pre-translation).
///
/// A tool call with no matching result, and a result with no matching call,
/// is unsendable: the Anthropic API rejects unpaired tool_use/tool_result
/// with a 400, so both sides are removed before translation. Pairing is by
/// the stored (unsanitized) id, mirroring the port source; the message-level
/// stage re-checks pairing on the sanitized wire ids.
pub(crate) fn clean_orphaned_items(items: &[ConversationItem]) -> Vec<ConversationItem> {
    use std::collections::HashSet;

    let mut call_ids: HashSet<&str> = HashSet::new();
    let mut result_ids: HashSet<&str> = HashSet::new();
    for item in items {
        match item {
            ConversationItem::Assistant(a) => {
                for tc in &a.tool_calls {
                    call_ids.insert(&tc.id);
                }
            }
            ConversationItem::ToolResult(t) => {
                result_ids.insert(&t.tool_call_id);
            }
            // A discovery pair is NOT part of this pairing vocabulary: a
            // `tool_search_call` is answered by a `tool_search_output`, which the
            // /messages wire has no typed item for. Naming the arm so it can never
            // satisfy or defeat an owner pairing by falling through. (`Assistant`
            // and `ToolResult` are bound by their own arms above.)
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }
    let paired: HashSet<&str> = call_ids.intersection(&result_ids).map(|id| *id).collect();

    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Assistant(a) => {
                let kept_calls: Vec<ToolCall> = a
                    .tool_calls
                    .iter()
                    .filter(|tc| paired.contains(&tc.id[..]))
                    .cloned()
                    .collect();
                if kept_calls.is_empty() && a.content.is_empty() {
                    // The item carries nothing wire-visible once the orphaned
                    // calls are gone; drop it rather than emit an empty turn.
                    None
                } else {
                    Some(ConversationItem::Assistant(AssistantItem {
                        tool_calls: kept_calls,
                        ..a.clone()
                    }))
                }
            }
            ConversationItem::ToolResult(t) => paired
                .contains(t.tool_call_id.as_str())
                .then(|| item.clone()),
            // Every remaining item type is kept verbatim. A discovery pair is kept
            // unconditionally: its own pairing (`call_id` → `tool_search_output`) is
            // outside this Assistant↔ToolResult vocabulary, and dropping a half of it
            // is the A-26 desync this pass must never cause.
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => Some(item.clone()),
        })
        .collect()
}

/// D5 stage 3 — message-level adjacency cleanup (post-translation).
///
/// The Anthropic wire requires the adjacency, not just the pairing: a
/// `tool_use` block survives only if the immediately following user message
/// carries a `tool_result` for it, and a `tool_result` only if the
/// immediately preceding assistant message carries the matching `tool_use`.
/// A non-adjacent pair (e.g. split by an injected user message) 400s, so
/// both sides are stripped. Messages emptied by the strip are removed.
pub(crate) fn clean_orphaned_blocks_by_adjacency(messages: &mut Vec<crate::messages::Message>) {
    use crate::messages::{ContentBlock, MessageContent, MessageRole};

    let len = messages.len();
    // Assistant pass: keep only tool_use blocks answered by the next user message.
    for i in 0..len {
        if !matches!(messages[i].role, MessageRole::Assistant) {
            continue;
        }
        // Immutable phases first so the neighbour lookups do not fight the
        // later mutable strip.
        let use_ids: std::collections::HashSet<String> = match &messages[i].content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            MessageContent::Text(_) => continue,
        };
        if use_ids.is_empty() {
            continue;
        }
        let next_result_ids: std::collections::HashSet<String> = messages
            .get(i + 1)
            .filter(|m| matches!(m.role, MessageRole::User))
            .and_then(|m| match &m.content {
                MessageContent::Blocks(blocks) => Some(
                    blocks
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::ToolResult { tool_use_id, .. } => {
                                Some(tool_use_id.clone())
                            }
                            _ => None,
                        })
                        .collect(),
                ),
                MessageContent::Text(_) => None,
            })
            .unwrap_or_default();
        let matched: std::collections::HashSet<&String> =
            use_ids.intersection(&next_result_ids).collect();
        if matched.len() < use_ids.len() {
            tracing::debug!(
                stripped = use_ids.len() - matched.len(),
                "MW-1: stripping non-adjacent tool_use block(s) from assistant message {i}"
            );
            if let MessageContent::Blocks(blocks) = &mut messages[i].content {
                blocks.retain(|b| match b {
                    ContentBlock::ToolUse { id, .. } => {
                        matched.iter().any(|m| m.as_str() == id.as_str())
                    }
                    _ => true,
                });
            }
        }
    }
    // User pass: keep only tool_result blocks paired with the preceding assistant.
    for i in 0..len {
        if !matches!(messages[i].role, MessageRole::User) {
            continue;
        }
        let result_ids: std::collections::HashSet<String> = match &messages[i].content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                    _ => None,
                })
                .collect(),
            MessageContent::Text(_) => continue,
        };
        if result_ids.is_empty() {
            continue;
        }
        let prev_use_ids: std::collections::HashSet<String> =
            if i > 0 && matches!(messages[i - 1].role, MessageRole::Assistant) {
                match &messages[i - 1].content {
                    MessageContent::Blocks(blocks) => blocks
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect(),
                    MessageContent::Text(_) => std::collections::HashSet::new(),
                }
            } else {
                std::collections::HashSet::new()
            };
        let matched: std::collections::HashSet<&String> =
            result_ids.intersection(&prev_use_ids).collect();
        if matched.len() < result_ids.len() {
            tracing::debug!(
                stripped = result_ids.len() - matched.len(),
                "MW-1: stripping non-adjacent tool_result block(s) from user message {i}"
            );
            if let MessageContent::Blocks(blocks) = &mut messages[i].content {
                blocks.retain(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        matched.iter().any(|m| m.as_str() == tool_use_id.as_str())
                    }
                    _ => true,
                });
            }
        }
    }
    // Remove messages whose content became empty after stripping.
    messages.retain(|m| !matches!(&m.content, MessageContent::Blocks(blocks) if blocks.is_empty()));
}

/// Older-thinking replay estimate includes the entire compact JSON, including signatures.
fn item_token_estimate(msg: &crate::messages::Message) -> u64 {
    let item_json = serde_json::to_vec(msg).expect("Message serializes");
    xai_token_estimation::estimate_tokens(&String::from_utf8_lossy(&item_json))
}

/// D5 stage 5 — the thinking replay rule (xli S-031, spec rule 2; the
/// apex-ayl.108.1 all-older cap-aware replay extension).
///
/// `replay_older = false` (the operator's `thinking_replay = "off"` switch)
/// is the LEGACY one-request strip, byte-identical to the pre-108.1
/// behavior: (a) every assistant message before the latest loses ALL
/// thinking blocks — the API only requires the latest assistant's thinking
/// to replay verbatim, and earlier turns are safe to strip; (b) the latest
/// assistant message keeps a `Thinking` block only if it carries both
/// thinking text and a non-empty signature — the verbatim pair as stored by
/// the stream consumer, which is exactly what Anthropic's "thinking blocks
/// in the latest assistant message cannot be modified" check verifies;
/// (c) a signature-only block (empty thinking text, the opus47 shape) is
/// dropped entirely — there is nothing to replay. `RedactedThinking` blocks
/// are dropped at every position (the pre-108.1 predicate — the true
/// rollback). Assistant messages left empty by the strip are removed.
///
/// `replay_older = true` (default) replays signed `(thinking, signature)`
/// pairs (both fields non-empty) and non-empty-`data` `RedactedThinking`
/// blocks (ADJ-1: the docs mandate the echo). Unsigned and signature-only
/// blocks are dropped at every position.
///
/// The cap drops thinking only as an oldest contiguous run (apex ruling 13).
/// `k` is the newest assistant message *before the last real user message*
/// whose thinking would be dropped — the pre-decision item estimate is over
/// `MAX_OLDER_THINKING_REPLAY_TOKENS` (`100_000`), or the message has thinking
/// and no non-thinking block (redacted counts as non-thinking). Every assistant
/// message at or before `k` loses its `Thinking` blocks. A message after `k`
/// is not dropped. Items are immutable and `k` only moves forward as history
/// grows, so "once out, keep out" holds by recomputation.
///
/// The open turn is exempt: no thinking drop in any assistant message after
/// the last real user message. That is the whole open turn, every D2 half,
/// not only the last assistant message. A user message that contains only
/// `tool_result` blocks is not a real user message, so it does not end the
/// turn. An open-turn message over the cap is left intact (PR #31 removed the
/// per-item Messages request rejection).
///
/// `RedactedThinking` still rides on a cap drop (no cap branch for redacted).
/// R8's suppression runs BEFORE this strip, so a suppressed block never
/// reaches the replay decision.
pub(crate) fn strip_thinking_blocks(
    messages: &mut Vec<crate::messages::Message>,
    replay_older: bool,
) {
    use crate::messages::{ContentBlock, MessageContent, MessageRole};

    let Some(last_idx) = messages
        .iter()
        .rposition(|m| matches!(m.role, MessageRole::Assistant))
    else {
        return;
    };
    // Newest older assistant whose thinking the cap or the orphan rule would
    // drop. Open-turn indexes are not candidates, so `i <= k` never selects
    // one. `None` when every older message keeps its signed thinking.
    let drop_through = if replay_older {
        let open_from = messages.iter().rposition(is_real_user_message);
        let mut k = None;
        for (i, msg) in messages.iter().enumerate() {
            if !matches!(msg.role, MessageRole::Assistant) || open_from.is_some_and(|user| i > user)
            {
                continue;
            }
            if older_thinking_drop_point(msg) {
                k = Some(i);
            }
        }
        k
    } else {
        None
    };
    for (i, msg) in messages.iter_mut().enumerate() {
        if !matches!(msg.role, MessageRole::Assistant) {
            continue;
        }
        let MessageContent::Blocks(blocks) = &mut msg.content else {
            continue;
        };
        if !replay_older {
            if i < last_idx {
                // Legacy strip: non-latest assistant loses ALL thinking
                // blocks (byte-identical to the pre-108.1 behavior).
                blocks.retain(|b| {
                    !matches!(
                        b,
                        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                    )
                });
            } else {
                retain_replayable_thinking(blocks);
            }
        } else if drop_through.is_some_and(|k| i <= k) {
            // Oldest-prefix drop. Redacted blocks ride (ADJ-1).
            blocks.retain(|b| !matches!(b, ContentBlock::Thinking { .. }));
        } else {
            // After k, or in the open turn: predicate only. Not cap-gated.
            retain_replayable_thinking(blocks);
        }
    }
    // Remove assistant messages left empty by the strip.
    messages.retain(|m| {
        !(matches!(m.role, MessageRole::Assistant)
            && matches!(&m.content, MessageContent::Blocks(blocks) if blocks.is_empty()))
    });
}

/// A user message that carries something other than `tool_result` blocks.
/// Tool-result-only messages are the `U` of a D2 split inside a turn.
fn is_real_user_message(msg: &crate::messages::Message) -> bool {
    use crate::messages::{ContentBlock, MessageContent, MessageRole};
    if !matches!(msg.role, MessageRole::User) {
        return false;
    }
    match &msg.content {
        MessageContent::Text(_) => true,
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .any(|b| !matches!(b, ContentBlock::ToolResult { .. })),
    }
}

/// Older assistant whose thinking the cap, or the thinking-only orphan rule,
/// would drop. Messages with no `Thinking` block are not drop points.
fn older_thinking_drop_point(msg: &crate::messages::Message) -> bool {
    use crate::messages::{ContentBlock, MessageContent};
    let MessageContent::Blocks(blocks) = &msg.content else {
        return false;
    };
    let has_thinking = blocks
        .iter()
        .any(|b| matches!(b, ContentBlock::Thinking { .. }));
    if !has_thinking {
        return false;
    }
    let has_non_thinking = blocks
        .iter()
        .any(|b| !matches!(b, ContentBlock::Thinking { .. }));
    if !has_non_thinking {
        return true;
    }
    item_token_estimate(msg) > crate::request_validation::MAX_OLDER_THINKING_REPLAY_TOKENS
}

fn retain_replayable_thinking(blocks: &mut Vec<crate::messages::ContentBlock>) {
    use crate::messages::ContentBlock;
    blocks.retain(|b| match b {
        ContentBlock::Thinking {
            thinking,
            signature,
        } => !thinking.is_empty() && !signature.is_empty(),
        ContentBlock::RedactedThinking { data } => !data.is_empty(),
        _ => true,
    });
}

/// D5 stage 4 — hoist `tool_result` blocks to the front of their user
/// message (S-022).
///
/// Vertex-backed Claude endpoints reject a request where a user message
/// following a `tool_use`-bearing assistant message does not *begin* with
/// the matching `tool_result` block(s); the direct API accepts either
/// ordering, which is why the failure only surfaces on proxy/Vertex routes.
/// A stable partition (tool_result blocks first, everything else after,
/// relative order preserved within each group) restores the required
/// ordering. Runs after the adjacency stage, so every `tool_result` here
/// already pairs with the preceding assistant message.
///
/// Live since MW-2 R1: the same-role merge produces user messages mixing
/// tool_result and text blocks, so the stable partition (tool_result blocks
/// first, everything else after, relative order preserved) is what keeps the
/// merged shape in the Vertex-required ordering.
pub(crate) fn hoist_tool_results_to_front(messages: &mut [crate::messages::Message]) {
    use crate::messages::{ContentBlock, MessageContent, MessageRole};

    for msg in messages.iter_mut() {
        if !matches!(msg.role, MessageRole::User) {
            continue;
        }
        let MessageContent::Blocks(blocks) = &mut msg.content else {
            continue;
        };
        let result_count = blocks
            .iter()
            .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .count();
        if result_count == 0 {
            continue;
        }
        let leading_results = blocks
            .iter()
            .take_while(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .count();
        if leading_results == result_count {
            continue;
        }
        // Stable partition: tool_result blocks first, everything else after.
        let owned = std::mem::take(blocks);
        let (results, rest): (Vec<ContentBlock>, Vec<ContentBlock>) = owned
            .into_iter()
            .partition(|b| matches!(b, ContentBlock::ToolResult { .. }));
        blocks.extend(results);
        blocks.extend(rest);
    }
}

/// D5 stage 6 — trailing-assistant repair (S-014).
///
/// The Vertex-backed endpoints the proxy routes to reject assistant prefill
/// ("This model does not support assistant message prefill"), so the repair
/// is unconditional — grok is proxy-routed and there is no
/// prefill-capability gate to consult. When the translated history ends on
/// an assistant message, a synthetic user message is appended whose single
/// text block is `"[Awaiting tool result]"` if the trailing assistant still
/// carries a `tool_use` block, else `"[Continue]"`. The sentinel is
/// model-visible: parity with the port source, not an oversight. Nothing is
/// appended when the history ends on a user message (a `tool_result`
/// included). Runs after the thinking strip and before the cache-control
/// window, so the window's tip lands on the synthetic message when it
/// exists.
pub(crate) fn repair_trailing_assistant(messages: &mut Vec<crate::messages::Message>) {
    use crate::messages::{ContentBlock, Message, MessageContent, MessageRole};

    let Some(last) = messages.last() else {
        return;
    };
    if !matches!(last.role, MessageRole::Assistant) {
        return;
    }
    let has_tool_use = match &last.content {
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. })),
        MessageContent::Text(_) => false,
    };
    let sentinel = if has_tool_use {
        "[Awaiting tool result]"
    } else {
        "[Continue]"
    };
    messages.push(Message {
        role: MessageRole::User,
        content: MessageContent::Blocks(vec![ContentBlock::Text {
            text: sentinel.to_string(),
            citations: crate::presence::WirePresence::missing(),
            cache_control: None,
        }]),
    });
}

/// Marks the last block that can carry one, scanning back past `Thinking`, which the API rejects a breakpoint on.
fn mark_message_cache_breakpoint(msg: &mut crate::messages::Message) -> bool {
    mark_message_cache_breakpoint_with(msg, crate::messages::CacheControl::ephemeral())
}

fn mark_message_cache_breakpoint_with(
    msg: &mut crate::messages::Message,
    marker: crate::messages::CacheControl,
) -> bool {
    use crate::messages::{ContentBlock, MessageContent};

    match &mut msg.content {
        MessageContent::Blocks(blocks) => {
            for block in blocks.iter_mut().rev() {
                let cache_control = match block {
                    ContentBlock::Text { cache_control, .. }
                    | ContentBlock::ToolResult { cache_control, .. }
                    | ContentBlock::Image { cache_control, .. }
                    | ContentBlock::ToolUse { cache_control, .. } => cache_control,
                    ContentBlock::Thinking { .. }
                    | ContentBlock::RedactedThinking { .. }
                    // apex-xk51: discovery blocks carry no `cache_control`
                    // field by construction — same as Thinking/Unknown, so a
                    // breakpoint scans past them.
                    | ContentBlock::ServerToolUse { .. }
                    | ContentBlock::ToolSearchToolResult { .. }
                    // N-4: `ToolReference` is harness-SENT transcript data and
                    // carries no `cache_control` by construction — the
                    // breakpoint scans past it, same as Thinking/Unknown.
                    | ContentBlock::ToolReference { .. }
                    | ContentBlock::Unknown { .. } => {
                        continue;
                    }
                };
                *cache_control = Some(marker.clone());
                return true;
            }
            false
        }
        // Plain text cannot carry a breakpoint, so promote it to block form.
        MessageContent::Text(text) => {
            let text = std::mem::take(text);
            msg.content = MessageContent::Blocks(vec![ContentBlock::Text {
                text,
                citations: crate::presence::WirePresence::missing(),
                cache_control: Some(marker),
            }]);
            true
        }
    }
}

/// An entry is written only at a breakpoint, so marking the system prompt alone leaves the transcript uncached.
/// The third covers a turn that appends more than the API's 20 block lookback.
/// The fourth slot stays free: a gateway that turns on automatic caching takes it, and five is rejected outright.
fn apply_cache_breakpoints(
    system_blocks: &mut [crate::messages::TextBlock],
    messages: &mut [crate::messages::Message],
    head_ttl: Option<&str>,
) {
    use crate::messages::{CacheControl, MessageRole};

    let head = match head_ttl {
        Some(ttl) => CacheControl::ephemeral_with_ttl(ttl),
        None => CacheControl::ephemeral(),
    };

    if let Some(last) = system_blocks.last_mut() {
        last.cache_control = Some(head.clone());
    }

    let tip = (0..messages.len()).rev().find(|&i| {
        messages
            .get_mut(i)
            .is_some_and(mark_message_cache_breakpoint)
    });

    // Where the previous request ended. R1's same-role merge keeps one user
    // message per user-role run, so the previous tip is the last user
    // message before the last assistant (pre-merge, a turn could append
    // several user messages in a row and the lookup had to skip the whole
    // trailing run).
    if let Some(tip) = tip
        && let Some(before_tip) = messages.get(..tip)
        && let Some(prev) = before_tip
            .iter()
            .rposition(|m| matches!(m.role, MessageRole::Assistant))
            .and_then(|assistant| {
                before_tip.get(..assistant).and_then(|before_asst| {
                    before_asst
                        .iter()
                        .rposition(|m| matches!(m.role, MessageRole::User))
                })
            })
        && let Some(msg) = messages.get_mut(prev)
    {
        mark_message_cache_breakpoint(msg);
    }

    // ANTHROPIC-WIRE-1 (cut 3): with no system prefix the stable head is
    // the FIRST message. Marked LAST so it wins the head/previous-boundary
    // collision on that same message; without a configured tier no extra
    // breakpoint is added (the default wire stays byte-identical).
    if system_blocks.is_empty()
        && head_ttl.is_some()
        && let Some(first) = messages.first_mut()
    {
        mark_message_cache_breakpoint_with(first, head);
    }
}

/// Tool-call arguments must serialize as a JSON object (MW-2 R2).
///
/// Parseable non-object values and unparseable strings both coerce to `{}`:
/// grok's own tool calls are always object-shaped, so a non-object replayed
/// argument is a local artifact, and `{}` is the safe form that keeps the
/// `tool_use` block serializable. The unparseable case carries a
/// `tracing::warn!` (xli parity, wire.rs:173); the non-object arm is
/// hardening beyond xli (which guards only the unparseable case) and beyond
/// the pin, which types `ToolUseBlockParam.input` as `unknown`
/// (wirejig/refs/anthropic@d3d5028 messages.ts:2355).
fn tool_call_input(arguments: &str, tool_name: &str) -> serde_json::Value {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) if value.is_object() => value,
        Ok(value) => {
            tracing::warn!(
                tool = %tool_name,
                %value,
                "tool_call arguments parsed to a non-object JSON value; substituting an empty object"
            );
            serde_json::json!({})
        }
        Err(err) => {
            tracing::warn!(
                tool = %tool_name,
                "unparseable tool_call arguments; substituting an empty object: {err}"
            );
            serde_json::json!({})
        }
    }
}

/// Parse an image reference into an Anthropic image source, or a labeled
/// text fallback (MW-2 R3).
///
/// One helper serves both the user-content and the tool-result image paths
/// (they diverged pre-MW-2: the tool-result path misclassified non-base64
/// `data:` URIs as Url sources). A well-formed
/// `data:<media_type>;base64,<data>` URI whose media type is in the pinned
/// closed union (wirejig/refs/anthropic@d3d5028
/// spec/src/resources/messages/messages.ts:204) becomes a `Base64` source
/// with the media type extracted exactly — no silent default. `http(s)://`
/// URLs become `Url` sources (the API accepts them). Everything else —
/// malformed data URIs, out-of-union media types, unknown schemes — degrades
/// to the `[invalid image: {url}]` text fallback so a broken reference never
/// fails the request.
fn image_source_or_fallback(url: &str) -> Result<crate::messages::ImageSource, String> {
    use crate::messages::ImageSource;

    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((media_type, data)) = rest.split_once(";base64,") {
            return match media_type {
                "image/jpeg" | "image/png" | "image/gif" | "image/webp" => {
                    Ok(ImageSource::Base64 {
                        media_type: media_type.to_string(),
                        data: data.to_string(),
                    })
                }
                _ => Err(format!("[invalid image: {url}]")),
            };
        }
        return Err(format!("[invalid image: {url}]"));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Ok(ImageSource::Url {
            url: url.to_string(),
        });
    }
    Err(format!("[invalid image: {url}]"))
}

/// The Messages-wire client carrier for native discovery: the donor's CC1/CC2
/// conversations replay the client-executed search as a `tool_use` naming their
/// client carrier and declare that same name in `tools[]` — a name G-19 records as
/// the donor's `ToolSearch` spelling, NOT this constant. This value is this fork's
/// registry spelling of that role (TOOLSEARCH-NAME-1 below). This encoder's rule is
/// canonicalise-or-nothing: it rewrites the caller's own static entry of this name,
/// in place, and names the carrier nowhere else. A region without that entry gets
/// no declaration, no advertisement sentence and no replayed `tool_use` naming it.
/// Two of those three withholdings are measured, and neither dodges a 400: G-16b
/// for the replay leg (a history `tool_use` naming an undeclared tool is ACCEPTED —
/// 200 on our Vertex route, one model, non-streaming, request acceptance only),
/// G-17 for the advertisement leg (its arms carried no advertisement sentence and
/// no `DeferredToolPlaceholder` and still returned 200). No arm tests the
/// declaration leg on its own; the closest the record comes is that G-16b's arms
/// carried no client-carrier entry in `tools[]` at all and were accepted. So this
/// rule is policy — see the `d2_carrier_declared` gate below.
///
/// TOOLSEARCH-NAME-1 (apex-hw0c): the value is the name the registry actually
/// answers, not the donor's `ToolSearch` spelling. A call is dispatched by the
/// registry's client-facing name — `find(|t| t.client_name == tool_name)`
/// (`xai-grok-tools/src/registry/types.rs:1398`), which answers
/// `Tool not found: {tool_name}` for anything else (same file, :1387) — and the
/// search tool registers under `SEARCH_TOOL_NAME = "search_tool"`
/// (`xai-grok-tools/src/implementations/search_tool/mod.rs:14`, ToolId at :228,
/// registered at `xai-grok-tools/src/registry/types.rs:670`). `ToolSearch` is a
/// Claude allowlist matcher feeding `kind_for`
/// (`xai-grok-tools/src/types/claude_alias.rs:71`), never a registration or a
/// dispatch name; declaring it made an admitted row call a tool nothing could
/// answer. A production request's static region carries that same registry name
/// — the shell maps every registry definition through `ToolSpec::from(td.clone())`
/// (`xai-grok-shell/src/session/acp_session_impl/sampler_turn.rs:359`) — which
/// makes that name the gate on the R-3 declaration: a static region without it
/// declares no carrier at all (canonicalise-or-nothing, apex-hw0c fix-1).
///
/// A value-level mirror, not an import, and UNPINNED in this crate: this crate
/// declares no dependency edge to `xai-grok-tools`
/// (`xai-grok-sampling-types/Cargo.toml`), so `SEARCH_TOOL_NAME` is not nameable
/// here and no test in this crate can compare the two values.
/// `declared_search_carrier_name_resolves_in_the_registry_surface`
/// (`conversation/messages_tests.rs`) pins only that the encoder names tools its
/// caller declared, and that fixture spells the name with a second literal
/// (`D2_CARRIER`, same file). Rename `SEARCH_TOOL_NAME` and this const plus every
/// test in this crate stay green while dispatch breaks: dispatch keys on the
/// registry's `client_name` (registry/types.rs:1398, cited above) and this tool's
/// registration identity is built from `SEARCH_TOOL_NAME` (`SearchTool::id`,
/// `xai-grok-tools/src/implementations/search_tool/mod.rs:228`). The
/// acceptance's "resolvable by the dispatcher" leg needs a test in a crate that
/// can name both surfaces — build the static region from
/// `(&search_tool::SearchTool).into()` (xai-grok-agent/src/config.rs:264), encode
/// through `build_messages_request`, and match every emitted carrier name
/// against the built registry's `client_name`
/// (`xai-grok-tools/src/registry/types.rs:1398`). No such test exists yet, so
/// that leg stays open and this value is a manual mirror of `SEARCH_TOOL_NAME`.
pub const TOOL_SEARCH_CARRIER_NAME: &str = "search_tool";

/// R-2 (apex-waj.36 cut 2; SPEC-W2 R-2.1, G-7): the fixed advertisement
/// sentence, VERBATIM — the dash is U+2014 (an ASCII `-` is the T-2.1
/// mutant) and `select:<name>[,<name>...]` is literal text, not a pattern.
/// TOOLSEARCH-NAME-1 (apex-hw0c) splits it around the two carrier mentions so
/// the sentence renders [`TOOL_SEARCH_CARRIER_NAME`] instead of naming a tool
/// the request never declares; the three parts concatenate to the donor's bytes
/// with the name interpolated at both sites.
const DEFERRED_ADVERTISEMENT_PRE_NAME: &str = "The following deferred tools are now available via ";
const DEFERRED_ADVERTISEMENT_BETWEEN_NAMES: &str = ". Their schemas are NOT loaded — calling them directly will fail with InputValidationError. Use ";
const DEFERRED_ADVERTISEMENT_POST_NAME: &str =
    " with query \"select:<name>[,<name>...]\" to load tool schemas before calling them:";

/// R-2 (apex-waj.36 cut 2; SPEC-W2 R-2.1): the advertisement fragment — the
/// fixed sentence, a single `\n`, then the deferred names one per line,
/// ASCII-sorted, with NO trailing newline inside the fragment.
fn d2_advertisement_fragment(deferred_names: &[String]) -> String {
    let mut fragment = String::with_capacity(
        DEFERRED_ADVERTISEMENT_PRE_NAME.len()
            + DEFERRED_ADVERTISEMENT_BETWEEN_NAMES.len()
            + DEFERRED_ADVERTISEMENT_POST_NAME.len()
            + TOOL_SEARCH_CARRIER_NAME.len() * 2
            + deferred_names
                .iter()
                .map(|name| name.len() + 1)
                .sum::<usize>(),
    );
    fragment.push_str(DEFERRED_ADVERTISEMENT_PRE_NAME);
    fragment.push_str(TOOL_SEARCH_CARRIER_NAME);
    fragment.push_str(DEFERRED_ADVERTISEMENT_BETWEEN_NAMES);
    fragment.push_str(TOOL_SEARCH_CARRIER_NAME);
    fragment.push_str(DEFERRED_ADVERTISEMENT_POST_NAME);
    for name in deferred_names {
        fragment.push('\n');
        fragment.push_str(name);
    }
    fragment
}

/// R-3 (apex-waj.36 cut 2; SPEC-W2 R-3.4, G-9/G-10): the donor's 953-char
/// ToolSearch description, VERBATIM (the three query forms, G-10) — the only
/// place the model is told the `select:` grammar exists. The entry byte pin
/// (`sha256[:12] = 055d548fb923`) is N-1's CC5 gate; the constant and its
/// structure are pinned here (T-3.1).
const TOOL_SEARCH_D2_DESCRIPTION: &str = r#"Fetches full schema definitions for deferred tools so they can be called.

Deferred tools appear by name in <system-reminder> messages. Until fetched, only the name is known — there is no parameter schema, so the tool cannot be invoked. This tool takes a query, matches it against the deferred tool list, and returns the matched tools' complete JSONSchema definitions inside a <functions> block. Once a tool's schema appears in that result, it is callable exactly like any tool defined at the top of the prompt.

Result format: each matched tool appears as one <function>{"description": "...", "name": "...", "parameters": {...}}</function> line inside the <functions> block — the same encoding as the tool list at the top of this prompt.

Query forms:
- "select:Read,Edit,Grep" — fetch these exact tools by name
- "notebook jupyter" — keyword search, up to max_results best matches
- "+slack send" — require "slack" in the name, rank by remaining terms"#;

/// R-3 (apex-waj.36 cut 2; SPEC-W2 R-3.1/R-3.3, G-8): the search carrier's
/// `input_schema` — `query` and `max_results` BOTH in `required`,
/// `max_results` a number with `"default": 5`, `additionalProperties:
/// false`. Key order is the donor's (the crate's `serde_json`
/// `preserve_order` keeps it on the wire; the entry byte pin
/// `sha256[:12] = 055d548fb923` is N-1's CC5 gate). R-3.3: NO `limit`
/// key — that is the Responses spelling (optional, default 8) and it
/// must not cross into the Messages schema (T-3.2).
///
/// apex-hw0c: the dispatcher reads the count off `SearchToolInput::limit`, so
/// this donor spelling is honoured by a serde alias on that field
/// (`xai-grok-tools/src/implementations/search_tool/types.rs`,
/// `#[serde(alias = "max_results")]`) rather than by re-spelling this schema —
/// the alternative silently discarded the key the declaration requires.
/// `declared_max_results_spelling_reaches_the_limit_field` pins the pairing.
pub(super) fn tool_search_d2_input_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "query": {
                "description": "Query to find deferred tools. Use \"select:<tool_name>\" for direct selection, or keywords to search.",
                "type": "string"
            },
            "max_results": {
                "description": "Maximum number of results to return (default: 5)",
                "default": 5,
                "type": "number"
            }
        },
        "required": ["query", "max_results"],
        "additionalProperties": false
    })
}

/// The tool_reference names a discovery ANSWER half carries, FLAT (A-16 —
/// never the child short name), in select-list order, deduped by distinct
/// name. `tool_search_output` names come from the stored definitions (a
/// namespace group flattens to `<ns>__<name>`); `tool_search_tool_result`
/// names come verbatim from the provider's `content.tool_references`
/// (already FLAT). Call halves contribute nothing.
fn d2_answer_reference_names(item: &tool_search::ToolSearchItem) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    match item.kind() {
        tool_search::ToolSearchKind::Output | tool_search::ToolSearchKind::InteractionsOutput => {
            for tool in item.tools() {
                let namespace = match tool.kind() {
                    tool_search::DiscoveredToolKind::Namespace => tool.name(),
                    _ => None,
                };
                for definition in tool.callable_definitions() {
                    let Some(name) = definition
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .filter(|n| !n.is_empty())
                    else {
                        continue;
                    };
                    let flat = tool_name::flat_tool_name(name, namespace).into_string();
                    if seen.insert(flat.clone()) {
                        names.push(flat);
                    }
                }
            }
        }
        tool_search::ToolSearchKind::ToolSearchToolResult => {
            for reference in item
                .raw()
                .pointer("/content/tool_references")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(name) = reference
                    .get("tool_name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|n| !n.is_empty())
                else {
                    continue;
                };
                if seen.insert(name.to_owned()) {
                    names.push(name.to_owned());
                }
            }
        }
        _ => {}
    }
    names
}

pub(super) struct GeneratedMessagesDeclarations {
    configured: Vec<crate::messages::ToolParam>,
    placeholder: Option<crate::messages::ToolParam>,
    fallbacks: Vec<crate::messages::ToolParam>,
}

impl GeneratedMessagesDeclarations {
    pub(super) fn replay_names(&self) -> std::collections::BTreeSet<String> {
        use crate::messages::{ToolParam, ToolServer};
        let mut names: std::collections::BTreeSet<_> = self
            .configured
            .iter()
            .chain(self.fallbacks.iter())
            .filter_map(|tool| match tool {
                ToolParam::Server(
                    ToolServer::ToolSearchToolBm2520251119 { name, .. }
                    | ToolServer::ToolSearchToolRegex20251119 { name, .. },
                ) => Some(name.clone()),
                _ => None,
            })
            .collect();
        if let Some(ToolParam::Custom(placeholder)) = &self.placeholder {
            names.insert(placeholder.name.clone());
        }
        names
    }
}

pub(super) fn generated_messages_declarations(
    req: &ConversationRequest,
) -> GeneratedMessagesDeclarations {
    use crate::messages::{ToolParam, ToolServer};
    let mut configured = {
        let mut emitted = Vec::new();
        // Canonical dated type strings (the config layer resolved family
        // names + soft-refused unknown slugs).
        if let Some(ref members) = req.server_tools {
            for t in members {
                match crate::messages::server_tool_from_type(t) {
                    Some(mut member) => {
                        // mcp_toolset: the producer fills the required
                        // mcp_server_name from the row's pairing key. The
                        // config layer HARD-refuses pairing violations,
                        // so the None arm is a defensive backstop, never
                        // a panic (SDD §3.5, FIX-PASS R4/R5).
                        if let crate::messages::ToolServer::McpToolset {
                            ref mut mcp_server_name,
                            ..
                        } = member
                        {
                            match req.mcp_toolset_server.clone() {
                                Some(name) => *mcp_server_name = name,
                                None => {
                                    tracing::warn!(
                                        "mcp_toolset without mcp_toolset_server \
                                         (config-layer hard-refusal backstop); \
                                         skipping member"
                                    );
                                    continue;
                                }
                            }
                        }
                        emitted.push(ToolParam::Server(member));
                    }
                    None => tracing::warn!(
                        type = %t,
                        "unknown server-tool type string (config-layer \
                         validated); skipping"
                    ),
                }
            }
        }
        emitted
    };
    let admitted = req.search_admission.is_some_and(SearchAdmission::admitted);
    let placeholder = admitted.then(|| ToolParam::Custom(crate::messages::ToolCustom {
        name: "DeferredToolPlaceholder".to_owned(),
        description: Some("Reserved placeholder that keeps deferred tool loading active; never call this tool.".to_owned()),
        input_schema: serde_json::json!({"type":"object","properties":{}}),
        cache_control: None, defer_loading: Some(true),
    }));
    // C7: never emit hosted tool_search server tools (bm25/regex) on an M2 Client row,
    // even if pre-configured in `req.server_tools`.
    if req.tool_search == crate::ToolSearchMode::Client {
        configured.retain(|tool| {
            !matches!(
                tool,
                ToolParam::Server(
                    ToolServer::ToolSearchToolBm2520251119 { .. }
                        | ToolServer::ToolSearchToolRegex20251119 { .. }
                )
            )
        });
    }
    let fallbacks = if admitted && req.tool_search != crate::ToolSearchMode::Client {
        if let Some(variants) = &req.tool_search_variants {
            // An explicit list owns the native search subset, not other server tools.
            configured.retain(|tool| {
                !matches!(
                    tool,
                    ToolParam::Server(
                        ToolServer::ToolSearchToolBm2520251119 { .. }
                            | ToolServer::ToolSearchToolRegex20251119 { .. }
                    )
                )
            });
            variants
                .as_slice()
                .iter()
                .map(|variant| {
                    ToolParam::Server(match variant {
                        crate::ToolSearchVariant::Bm25 => {
                            ToolServer::ToolSearchToolBm2520251119 {
                                name: "tool_search_tool_bm25".to_owned(),
                                allowed_callers: None,
                                cache_control: None,
                                defer_loading: None,
                                strict: None,
                            }
                        }
                        crate::ToolSearchVariant::Regex => {
                            ToolServer::ToolSearchToolRegex20251119 {
                                name: "tool_search_tool_regex".to_owned(),
                                allowed_callers: None,
                                cache_control: None,
                                defer_loading: None,
                                strict: None,
                            }
                        }
                    })
                })
                .collect()
        } else if !configured.iter().any(|tool| {
            matches!(
                tool,
                ToolParam::Server(ToolServer::ToolSearchToolBm2520251119 { .. })
            )
        }) {
            vec![ToolParam::Server(ToolServer::ToolSearchToolBm2520251119 {
                name: "tool_search_tool_bm25".to_owned(),
                allowed_callers: None,
                cache_control: None,
                defer_loading: None,
                strict: None,
            })]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    GeneratedMessagesDeclarations {
        configured,
        placeholder,
        fallbacks,
    }
}

/// Returns `true` when `item` is a server-kind Messages discovery block whose
/// raw JSON round-trips cleanly through `ContentBlock`.
pub fn messages_server_discovery_raw_round_trips(item: &tool_search::ToolSearchItem) -> bool {
    if !matches!(
        item.kind(),
        tool_search::ToolSearchKind::ServerToolUse
            | tool_search::ToolSearchKind::ToolSearchToolResult
    ) {
        return false;
    }
    let Ok(block) = serde_json::from_value::<crate::messages::ContentBlock>(item.raw().clone())
    else {
        return false;
    };
    serde_json::to_value(&block).ok().as_ref() == Some(item.raw())
}

/// Returns `true` when `items` contains any `ConversationItem::Discovery` that
/// the Selected Messages encoder cannot emit raw:
/// - any client-kind `Call` / `Output` (ruling 4),
/// - any server-kind `ServerToolUse` / `ToolSearchToolResult` whose raw JSON
///   fails to round-trip through `ContentBlock` (ruling 2), or
/// - an invalid server-kind join (missing/duplicate `ServerToolUse.id`, or
///   unpaired/duplicate `ToolSearchToolResult.call_id`).
pub fn has_non_raw_messages_discovery(items: &[ConversationItem]) -> bool {
    let mut native_calls = std::collections::BTreeSet::new();
    let mut native_answers = std::collections::BTreeSet::new();
    for retained in items {
        let ConversationItem::Discovery { item } = retained else {
            continue;
        };
        match item.kind() {
            tool_search::ToolSearchKind::Call
            | tool_search::ToolSearchKind::Output
            | tool_search::ToolSearchKind::InteractionsCall
            | tool_search::ToolSearchKind::InteractionsOutput => {
                return true;
            }
            tool_search::ToolSearchKind::ServerToolUse => {
                if !messages_server_discovery_raw_round_trips(item) {
                    return true;
                }
                if item
                    .id()
                    .filter(|id| !id.is_empty())
                    .is_none_or(|id| !native_calls.insert(id.to_owned()))
                {
                    return true;
                }
            }
            tool_search::ToolSearchKind::ToolSearchToolResult => {
                if !messages_server_discovery_raw_round_trips(item) {
                    return true;
                }
                if item
                    .call_id()
                    .filter(|id| native_calls.contains(*id))
                    .is_none_or(|id| !native_answers.insert(id.to_owned()))
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn build_messages_request(req: &ConversationRequest) -> crate::messages::MessagesRequest {
    use crate::messages::{
        ContentBlock, Message, MessageContent, MessageRole, MessagesRequest, MessagesRequestParts,
        OutputConfig, SystemParam, TextBlock, ToolChoiceParam, ToolParam, ToolResultContent,
    };
    use crate::presence::RequestPresence;

    let native_context = req
        .native_history
        .as_ref()
        .map(crate::request_validation::NativeHistoryRequest::context)
        .or_else(|| {
            req.native_bound_preparation
                .as_ref()
                .and_then(|prepared| prepared.context())
        });
    let native_messages_selected = native_context.is_some_and(|context| {
        context.requirement() == super::native_search_history::NativeHistoryRequirement::Selected
            && context.capture().target.backend == crate::ApiBackend::Messages
            && context.capture().target.dialect == super::projection::NativeReplayDialect::Messages
            && req.model.as_deref() == Some(context.capture().target.model.as_str())
            && req.search_admission == Some(context.capture().original_admission)
    });
    // F3/W01: a lone `server_tool_use` followed by user text is a 400 on this
    // Selected Messages path (ant-harness q4, harness-lab
    // swarm/kp-port-b/HANDOFF-ant-harness-r2.md @49fa775a) — the only path that
    // emits a raw `ServerToolUse` block. Drop it from the encoder's local copy
    // only; stored history is untouched. `user_text_follows` is false because
    // any user text is already in `items`; an empty trailing assistant turn
    // still counts (this encoder would close it with a `[Continue]` sentinel).
    // A pending block whose following user turn is tool_result-only is kept (q1).
    let mut items = req.items.clone();
    if native_messages_selected {
        super::drop_lone_server_tool_uses(&mut items, false);
    }
    let mut native_calls = std::collections::BTreeSet::new();
    let mut native_answers = std::collections::BTreeSet::new();
    let mut native_invalid_join = false;
    if native_messages_selected {
        for retained in &items {
            let ConversationItem::Discovery { item } = retained else {
                continue;
            };
            match item.kind() {
                tool_search::ToolSearchKind::ServerToolUse => {
                    native_invalid_join |= item
                        .id()
                        .filter(|id| !id.is_empty())
                        .is_none_or(|id| !native_calls.insert(id.to_owned()));
                }
                tool_search::ToolSearchKind::ToolSearchToolResult => {
                    native_invalid_join |= item
                        .call_id()
                        .filter(|id| native_calls.contains(*id))
                        .is_none_or(|id| !native_answers.insert(id.to_owned()));
                }
                tool_search::ToolSearchKind::Call
                | tool_search::ToolSearchKind::Output
                | tool_search::ToolSearchKind::InteractionsCall
                | tool_search::ToolSearchKind::InteractionsOutput => {}
            }
        }
    }

    let native_live_pending =
        native_messages_selected && native_calls.iter().any(|id| !native_answers.contains(id));
    // A live handoff must retain every original client obligation for the encoder.
    // Use the local `items` (already F3-dropped when Selected) so a now-unpending
    // history still gets adjacency cleanup.
    let items = if native_live_pending {
        items
    } else {
        clean_orphaned_items(&items)
    };

    // D2 Materialise (apex-waj.36 cut 1; SPEC-W2 R-0/R-1/R-5): the /messages
    // wire has no typed discovery item, so the loaded set is replayed as a
    // tool_use/tool_result pair with a tool_reference list AND declared in
    // tools[] (A-15/A-23: the Messages arm materialises, the Responses arm
    // must not). The tier decision (`projection::discovery_tier`:
    // Messages => Materialise) is EXECUTED here, not re-derived (R-0): this
    // encoder carries no tier conditional.
    //
    // `d2_materialised`: one (FLAT name, stored definition) per distinct
    // FLAT name the conversation has loaded — the append-only region of
    // tools[] (R-1.3, ASCII by flat name; the donor's ASCII interleave is
    // deliberately NOT copied, G-4). `d2_declared`: static ∪ materialised
    // names — the backing set the transcript reference list is gated on
    // (an undeclared reference is the proven G-16 400; H-11 fails closed on
    // it locally, so an unbacked half degrades to text with a loud warn).
    //
    // // R-0.2: the `mid-conversation-tool-changes-2026-07-01` beta is a
    // // catalog fact (catalog_overlay.json, applied at the sampler HTTP
    // // layer) — NOT visible on ConversationRequest at this seam, so it
    // // cannot be fail-closed-checked here. Cut 2 replaces the warn below
    // // with the real check; until then it fires whenever materialisation
    // // actually appends.
    let generated = generated_messages_declarations(req);
    let emitted_server_tools = generated.configured;
    // History must not create a tool surface for a deliberately tool-free request.
    let no_current_tool_surface = req.tools.is_empty()
        && emitted_server_tools.is_empty()
        && !req.search_admission.is_some_and(SearchAdmission::admitted);
    let (d2_materialised, d2_declared, d2_deferred) = if no_current_tool_surface {
        (Vec::new(), Vec::new(), Vec::new())
    } else {
        let discovery = tool_search::discovery_items(&items);
        let loaded = tool_search::loaded_tool_set(discovery.iter().map(|(_, item)| *item));
        let mut declared: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        let mut seen: std::collections::BTreeSet<String> = declared.iter().cloned().collect();
        let static_names: std::collections::BTreeSet<String> =
            req.tools.iter().map(|t| t.name.clone()).collect();
        // R-2.2 (apex-waj.36 cut 2): the deferred set — every name this
        // row KNOWS from discovery that the static tools[] region does not
        // carry (the search surface, the placeholder, and static tools are
        // excluded by construction — T-2.3). Computed from the row's
        // history; R-2.3's promotion invariance follows from the replayed
        // answer pair staying in history — a promoted name is NOT
        // subtracted (the `deferred − promoted` recompute is the T-2.2
        // mutant).
        let mut deferred: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut entries: Vec<(String, &serde_json::Value)> = Vec::new();
        for definition in loaded {
            let Some(name) = definition.name() else {
                continue;
            };
            let flat = tool_name::flat_tool_name(name, definition.namespace()).into_string();
            // R-2.2 (cut 2): the deferred set admits the name before `flat`
            // moves into the materialised entries (the BTreeSet dedupes by
            // name, so first-seen wins here too).
            if !static_names.contains(&flat) {
                deferred.insert(flat.clone());
            }
            // R-1.4: dedup by DISTINCT FLAT name, not occurrence count —
            // first-seen wins (a reloaded schema does not re-declare), and a
            // name the static region already holds keeps its BASE entry
            // unchanged (G-4).
            if seen.insert(flat.clone()) {
                declared.push(flat.clone());
                entries.push((flat, definition.definition()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        (
            entries,
            declared,
            deferred.into_iter().collect::<Vec<String>>(),
        )
    };

    // R-3 (apex-waj.36 cut 2; re-ruled by apex-hw0c fix-1): the CLIENT carrier
    // `tool_use` is backed ONLY when the caller's own static region declares the
    // carrier. Cut 2 also accepted a bare `admitted()` here: the committed blob
    // (HEAD:890-894, open with `git show HEAD:` + this path) gates on
    // `static-declares || admitted()` and its R-3 declaration appends the carrier
    // entry when the static region omits the name (`None => mapped.push(…)`,
    // HEAD:1469-1475). With canonicalise-or-nothing that self-declaration is
    // gone, so on a
    // carrier-absent surface the non-`ServerToolUse` arm of the `name` match
    // (`:1272-1273`) yields no name and BOTH halves of that client-carrier pair
    // degrade to the text summary — the call half through its own arm
    // (`:1296-1305`), and the answer half through `paired_id` (`:1315-1334`), which
    // is `backed.then(…).filter(…)`: for a completed, non-empty answer `backed`
    // holds (the promoted names are in `d2_declared`, `:911-954`) and it is the
    // filter that finds no `tool_use` to close against; an empty or unloaded answer
    // degrades one gate earlier, on `backed` itself. Both halves go either way, and
    // on this path no lone
    // half reaches the provider: a pair split across a message boundary is the loud
    // G-20 leg of SPEC-W2 R-5.2. The `ServerToolUse` arm takes its name from the
    // stored body (`:1261-1266`) and is not gated by this boolean.
    //
    // What this gate buys is a SILENT outcome, not a dodged 400: R-5.2 row 1
    // (drop the reference result AND its `tools[]` entries) is "Silent: 200,
    // degraded behaviour, extra round trips and extra spend", and row 2 (drop the
    // result, keep the entries) is "Silent today" only because the damage it leaves
    // is R-1.1's — "`tools[]` carries names no history justifies", which a future
    // provider-side re-derivation turns into a desync (A-26). Row 2 is this path's
    // shape, since the R-1 materialised append (`:1624-1648`) is not gated on the
    // carrier. G-16 is NOT the authority for withholding the replay: it measured a
    // `tool_reference` inside a `tool_result` whose name `tools[]` does not carry,
    // which is the separate backing gate on `d2_declared` (`:1313-1314`) and the H-11
    // lint (`outbound_lint.rs:460`).
    //
    // The plain-`tool_use`-NAME leg has its own measurement and it goes the other
    // way: SPEC-W2 G-16b — R-5.2 row 4's measurement — on our Vertex route a
    // history `tool_use` naming a tool absent from `tools[]` is ACCEPTED (200; the
    // probed name was `lookup_weather`, an ordinary tool name, and that run's own
    // FINDINGS.md forbids generalising past its table; the endpoint continued from
    // that
    // history and minted a `server_tool_use`,
    // ~/hts-o-durable/captures/20261008T022355Z-undeclared-tooluse2/), replicated
    // at ~/hts-o-durable/captures/20261008T024456Z-undeclared-tooluse/, where the
    // same battery's `tool_reference` arm 400s for the SAME name on the same route
    // — the asymmetry that keeps the two gates apart. Scope limits bind: one model,
    // non-streaming, request acceptance only. This leg therefore rests on
    // canonicalise-or-nothing as policy plus G-20 pair atomicity, never on an
    // undeclared-name 400. Its first live attempt was VACUOUS: the `tools[]` filter
    // left every tool deferred, so the all-deferred 400 of G-18 fired before the
    // name leg was reached, and that directory's FINDINGS.md carries the corrected
    // arm design (~/hts-o-durable/captures/20261008T022136Z-undeclared-tooluse/).
    //
    // One predicate gates the carrier wherever the request may name it — the
    // caller's static region must carry its name — but it is read two ways: the
    // replay (`:1272-1273`) and the advertisement (`:1466`) both read the
    // `d2_carrier_declared` boolean bound here, while the R-3 canonicalisation
    // below (`:1604-1613`) recomputes the same name test over `mapped` and, as the
    // advertisement already does (`:1463-1465`), adds `admitted()`. `mapped` starts
    // as a 1:1 map of `req.tools` (`:1515-1537`), but by the canonicalisation
    // lookup an admitted row has also pushed the R-7 placeholder
    // (`:1569-1581`) — so it is the name test, not the length, that stays
    // equivalent to the boolean bound at `:1017`.
    let d2_carrier_declared = req.tools.iter().any(|t| t.name == TOOL_SEARCH_CARRIER_NAME);

    let mut system_blocks: Vec<TextBlock> = Vec::new();
    let mut messages: Vec<Message> = Vec::new();
    let mut pending_assistant: Vec<ContentBlock> = Vec::new();
    // R1: ONE user-role buffer — consecutive user text and tool_result
    // content merges into a single user message, flushed on an assistant
    // role change (or a System boundary).
    // C3c carve-out (apex-ayl.89): a run that contains a CompactionMeta
    // item flushes on a synthetic-class change (see the User arm), so the
    // compaction metadata pieces project as separate sub-cap user
    // messages; CM-free runs keep the plain R1 coalescing byte-for-byte.
    let mut pending_user: Vec<ContentBlock> = Vec::new();
    let mut pending_user_cm = false;
    let mut pending_user_class: Option<SyntheticReason> = None;

    // R8 (Messages arm only; apex ruling 14 item 3, øp 07:04 ET; t4″, øp
    // 08:19 ET, apex r15 addenda 3 and 5): a Reasoning item's Thinking block
    // is suppressed when its owner is
    //   - Some(m) with m != the request slug and NOT both m and the slug
    //     Claude (`model_boundary_class == Vertex`): a non-Claude owner on a
    //     Claude row, or any foreign owner on a non-"claude"-named Messages
    //     row. A row's own same-slug thinking is never suppressed, whatever
    //     the slug is called (t5b); Claude-owned blocks ride on a Claude row
    //     even from a different Claude model (t3; the API drops ones it
    //     cannot use);
    //   - None and the block is signed: no `Some` owner follows it (a legacy
    //     orphan or a trailing run) — fail-closed (n3).
    // The owner is `projection::forward_owner_models`, the one rule shared
    // with switch-time projection: the next Assistant with a `Some` model_id,
    // skipping `None` (the neutral native render). There is no backward
    // (buffered previous assistant) branch: every producer stores reasoning
    // before its assistant (apex r15 addendum 5). A None/empty request model
    // makes the rule a no-op (a None-model request is invalid anyway; the
    // guard must not silently strip signed thinking). Gemini's own strip is
    // not this arm.
    let model_slug = req.model.as_deref().unwrap_or_default();
    let r8_active = !model_slug.is_empty();
    let slug_is_claude =
        projection::model_boundary_class(model_slug) == projection::Boundary::Vertex;
    let owner_models = projection::forward_owner_models(&items);

    let sanitize_tool_call_id = |id: &str| -> String {
        id.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };

    let content_parts_to_anthropic_blocks = |parts: &[ContentPart]| -> Vec<ContentBlock> {
        parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => ContentBlock::Text {
                    citations: crate::presence::WirePresence::missing(),
                    text: text.as_ref().to_owned(),
                    cache_control: None,
                },
                // R3: the unified source parse (same helper as the
                // tool-result image path).
                ContentPart::Image { url } => match image_source_or_fallback(url) {
                    Ok(source) => ContentBlock::Image {
                        source,
                        cache_control: None,
                    },
                    Err(text) => ContentBlock::Text {
                        text,
                        citations: crate::presence::WirePresence::missing(),
                        cache_control: None,
                    },
                },
            })
            .collect()
    };

    let flush_assistant = |pending: &mut Vec<ContentBlock>, msgs: &mut Vec<Message>| {
        if !pending.is_empty() {
            msgs.push(Message {
                role: MessageRole::Assistant,
                content: MessageContent::Blocks(pending.clone()),
            });
            pending.clear();
        }
    };

    let flush_user = |pending: &mut Vec<ContentBlock>, msgs: &mut Vec<Message>| {
        if !pending.is_empty() {
            msgs.push(Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(pending.clone()),
            });
            pending.clear();
        }
    };

    for (item_idx, item) in items.iter().enumerate() {
        match item {
            ConversationItem::System(s) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                // R1 edge: System flushes the pending user run (no message
                // is produced).
                flush_user(&mut pending_user, &mut messages);
                pending_user_cm = false;
                pending_user_class = None;
                system_blocks.push(TextBlock {
                    r#type: "text".to_string(),
                    text: s.content.as_ref().to_owned(),
                    cache_control: None,
                });
            }
            ConversationItem::User(u) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                // R1: accumulate instead of pushing a fresh user message per
                // item (xli append_to_role merge, wire.rs:1071) — consecutive
                // user-role content becomes ONE user message.
                // C3c (apex-ayl.89): within a run that contains a
                // CompactionMeta item, a synthetic-class change flushes the
                // run first, so each compaction metadata piece and the real
                // query stay their own sub-cap messages. `cm_present` is
                // assigned after the flush on purpose: a same-class run
                // never re-splits, so adjacent real users (and adjacent
                // same-tag items) keep coalescing exactly as pre-cut.
                let class = u.synthetic_reason.clone();
                let cm_present = pending_user_cm || class == SyntheticReason::CompactionMeta;
                if cm_present
                    && !pending_user.is_empty()
                    && pending_user_class.as_ref() != Some(&class)
                {
                    flush_user(&mut pending_user, &mut messages);
                }
                pending_user_cm = cm_present;
                pending_user_class = Some(class);
                pending_user.extend(content_parts_to_anthropic_blocks(&u.content));
            }
            ConversationItem::Assistant(a) => {
                flush_user(&mut pending_user, &mut messages);
                pending_user_cm = false;
                pending_user_class = None;
                if !a.content.is_empty() {
                    pending_assistant.push(ContentBlock::Text {
                        text: a.content.as_ref().to_owned(),
                        citations: crate::presence::WirePresence::missing(),
                        cache_control: None,
                    });
                }

                for tc in &a.tool_calls {
                    let input = tool_call_input(&tc.arguments, &tc.name);
                    pending_assistant.push(ContentBlock::ToolUse {
                        id: sanitize_tool_call_id(&tc.id),
                        name: crate::project_stored_tool_call_name(tc.namespace.as_deref(), &tc.name),
                        input,
                        caller: None,
                        cache_control: None,
                    });
                }
            }
            ConversationItem::ToolResult(t) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                let content = if t.images.is_empty() {
                    ToolResultContent::Text(t.content.as_ref().to_owned())
                } else {
                    let mut blocks = vec![ContentBlock::Text {
                        text: t.content.as_ref().to_owned(),
                        citations: crate::presence::WirePresence::missing(),
                        cache_control: None,
                    }];
                    for img in &t.images {
                        if let ContentPart::Image { url } = img {
                            // R3: the unified source parse — a degraded
                            // reference becomes a labeled text block instead
                            // of a misclassified image source.
                            match image_source_or_fallback(url) {
                                Ok(source) => {
                                    blocks.push(ContentBlock::Image {
                                        source,
                                        cache_control: None,
                                    });
                                }
                                Err(text) => {
                                    blocks.push(ContentBlock::Text {
                                        text,
                                        citations: crate::presence::WirePresence::missing(),
                                        cache_control: None,
                                    });
                                }
                            }
                        }
                    }
                    ToolResultContent::Blocks(blocks)
                };
                // R1: tool results accumulate in the shared user buffer.
                pending_user.push(ContentBlock::ToolResult {
                    tool_use_id: sanitize_tool_call_id(&t.tool_call_id),
                    content,
                    // Provenance: fresh — spec L3898-3902 (GAP-B4): failed
                    // executions project as `"is_error": true`.
                    is_error: t.is_error,
                    cache_control: None,
                });
            }
            // No native equivalent, so emit synthetic text to retain context.
            ConversationItem::BackendToolCall(b) => {
                flush_user(&mut pending_user, &mut messages);
                pending_user_cm = false;
                pending_user_class = None;
                pending_assistant.push(ContentBlock::Text {
                    text: b.text_summary(),
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                });
            }
            // D2 Materialise (apex-waj.36 cut 1; SPEC-W2 R-5): the /messages
            // wire has no typed discovery item, so each half replays as the
            // discovery PAIR — the assistant tool_use naming the discovery
            // tool (id echoed byte-for-byte, R-5.4) and, adjacent, the user
            // tool_result whose content is the tool_reference list (FLAT
            // names, A-16 — never the child short name) in select-list order
            // (R-5.1). The halves are pushed through the pending buffers in
            // item order, so the pair lands INSIDE
            // clean_orphaned_blocks_by_adjacency (R-5.3): a pair split across
            // a message boundary is silently stripped and 400s one turn later
            // (G-20). The reference list is gated on `d2_declared` (static ∪
            // materialised): a reference naming a tool this request cannot declare
            // is the proven G-16 400, so an unbacked half degrades to the bounded
            // text summary with a loud warn. The `paired_id` binding stacks the G-20
            // pairing test ON TOP of that same backing test (`:1313-1314` then
            // `:1318-1334`), so an unpairable half degrades on the same arm —
            // the names are G-16's reason, the split is G-20's — never a stub
            // declaration, never an invented id.
            ConversationItem::Discovery { item } => {
                // Parallel search answers share the user message after their call batch.
                let continues_d2_result_batch = !native_messages_selected
                    && !no_current_tool_surface
                    && matches!(
                        item.kind(),
                        tool_search::ToolSearchKind::Output
                            | tool_search::ToolSearchKind::ToolSearchToolResult
                    )
                    && item_idx
                        .checked_sub(1)
                        .and_then(|previous| items.get(previous))
                        .is_some_and(|previous| {
                            matches!(previous, ConversationItem::Discovery { item: prior }
                                if matches!(prior.kind(), tool_search::ToolSearchKind::Output
                                    | tool_search::ToolSearchKind::ToolSearchToolResult))
                        })
                    && pending_assistant.is_empty()
                    && !pending_user.is_empty()
                    && item.call_id().is_some_and(|id| {
                        pending_user.iter().all(|block| {
                            matches!(block, ContentBlock::ToolResult { tool_use_id, .. }
                                if tool_use_id.as_str() != id)
                        }) && messages.last().is_some_and(|message| {
                            matches!(message.role, MessageRole::Assistant)
                                && matches!(&message.content, MessageContent::Blocks(blocks)
                                if blocks.iter().any(|block| {
                                    matches!(block, ContentBlock::ToolUse { id: emitted, .. }
                                        if emitted.as_str() == id)
                                }))
                        })
                    });
                if !continues_d2_result_batch {
                    flush_user(&mut pending_user, &mut messages);
                }
                pending_user_cm = false;
                pending_user_class = None;
                if native_messages_selected
                    && matches!(
                        item.kind(),
                        tool_search::ToolSearchKind::ServerToolUse
                            | tool_search::ToolSearchKind::ToolSearchToolResult
                    )
                {
                    let raw: Result<ContentBlock, _> = serde_json::from_value(item.raw().clone());
                    match raw {
                        Ok(block)
                            if !native_invalid_join
                                && serde_json::to_value(&block).ok().as_ref()
                                    == Some(item.raw()) =>
                        {
                            pending_assistant.push(block);
                        }
                        _ => {
                            // The infallible builder exposes malformed raw input to the encoder's refusal gate.
                            pending_assistant.push(ContentBlock::Unknown {
                                kind: "invalid native Messages history".into(),
                            });
                        }
                    }
                    continue;
                }
                if no_current_tool_surface {
                    pending_assistant.push(ContentBlock::Text {
                        text: item.text_summary(),
                        citations: crate::presence::WirePresence::missing(),
                        cache_control: None,
                    });
                    continue;
                }
                match item.kind() {
                    tool_search::ToolSearchKind::ServerToolUse
                    | tool_search::ToolSearchKind::Call
                    | tool_search::ToolSearchKind::InteractionsCall => {
                        // CALL half: the tool_use naming the discovery tool.
                        let name = match item.kind() {
                            tool_search::ToolSearchKind::ServerToolUse => item
                                .raw()
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .filter(|n| !n.is_empty())
                                .map(str::to_owned),
                            // The Responses-family call carries no tool name;
                            // the donor's Messages-wire carrier is the row's
                            // declared search carrier tool (G-19; CC1/CC2).
                            // Replay it only when the caller's static region
                            // declares it — see `d2_carrier_declared`.
                            _ => d2_carrier_declared.then(|| TOOL_SEARCH_CARRIER_NAME.to_owned()),
                        };
                        let id = item.call_id().or_else(|| item.id()).map(str::to_owned);
                        match (name, id) {
                            (Some(name), Some(id)) => {
                                pending_assistant.push(ContentBlock::ToolUse {
                                    id,
                                    name,
                                    // The search payload verbatim (R-5.1):
                                    // `arguments` on the Responses family,
                                    // `input` on the Messages family —
                                    // `arguments()` covers both.
                                    input: item.arguments().cloned().unwrap_or_default().into(),
                                    caller: None,
                                    cache_control: None,
                                })
                            }
                            _ => {
                                tracing::warn!(
                                    "D2 discovery call half degraded to the \
                                     text summary: no recoverable name or id"
                                );
                                pending_assistant.push(ContentBlock::Text {
                                    text: item.text_summary(),
                                    citations: crate::presence::WirePresence::missing(),
                                    cache_control: None,
                                });
                            }
                        }
                    }
                    tool_search::ToolSearchKind::Output
                    | tool_search::ToolSearchKind::ToolSearchToolResult
                    | tool_search::ToolSearchKind::InteractionsOutput => {
                        // ANSWER half: the tool_result with the
                        // tool_reference list (or paired text result for C4 zero-hit client output).
                        let names = d2_answer_reference_names(item);
                        let native_answer =
                            item.kind() == tool_search::ToolSearchKind::ToolSearchToolResult;
                        let zero_hit_client_answer = req
                            .search_admission
                            .is_some_and(SearchAdmission::admitted)
                            && item.is_client_output()
                            && names.is_empty();
                        let backed = zero_hit_client_answer
                            || (!names.is_empty()
                                && if native_answer {
                                    names.iter().any(|n| d2_declared.contains(n))
                                } else {
                                    names.iter().all(|n| d2_declared.contains(n))
                                });
                        let paired_id = (backed)
                            .then(|| item.call_id().map(str::to_owned))
                            .flatten()
                            .filter(|id| {
                                // Match the open assistant buffer or its adjacent result batch.
                                continues_d2_result_batch
                                    || pending_assistant.iter().any(|b| {
                                        matches!(
                                            b,
                                            ContentBlock::ToolUse {
                                                id: emitted, ..
                                            } if emitted == id
                                        )
                                    })
                            });
                        match paired_id {
                            Some(tool_use_id) => {
                                let content = if zero_hit_client_answer {
                                    ToolResultContent::Text(
                                        "No matching deferred tools found.".to_owned(),
                                    )
                                } else {
                                    let names = if native_answer {
                                        let (names, dropped_names): (Vec<_>, Vec<_>) = names
                                            .into_iter()
                                            .partition(|name| d2_declared.contains(name));
                                        if !dropped_names.is_empty() {
                                            tracing::warn!(
                                                n_dropped = dropped_names.len(),
                                                ?dropped_names,
                                                "D2 discovery answer references filtered"
                                            );
                                        }
                                        names
                                    } else {
                                        names
                                    };
                                    ToolResultContent::Blocks(
                                        names
                                            .into_iter()
                                            .map(|tool_name| ContentBlock::ToolReference {
                                                tool_name,
                                            })
                                            .collect(),
                                    )
                                };
                                // Close the assistant message carrying the
                                // tool_use BEFORE the tool_result opens, so
                                // the pair is adjacent whatever item follows
                                // (G-20).
                                flush_assistant(&mut pending_assistant, &mut messages);
                                pending_user.push(ContentBlock::ToolResult {
                                    tool_use_id,
                                    content,
                                    is_error: false,
                                    cache_control: None,
                                });
                            }
                            _ => {
                                tracing::warn!(
                                    n_refs = names.len(),
                                    "D2 discovery answer half degraded to \
                                     the text summary: the reference list is \
                                     unbacked, unkeyed, or unpaired (G-16 \
                                     400 guard — no stub declaration, no \
                                     invented id)"
                                );
                                flush_user(&mut pending_user, &mut messages);
                                pending_assistant.push(ContentBlock::Text {
                                    text: item.text_summary(),
                                    citations: crate::presence::WirePresence::missing(),
                                    cache_control: None,
                                });
                            }
                        }
                    }
                }
            }
            // `tco_*` blobs carry only `signature`; real reasoning sets `thinking`
            ConversationItem::Reasoning(r) => {
                flush_user(&mut pending_user, &mut messages);
                pending_user_cm = false;
                pending_user_class = None;
                let thinking = reasoning_item_text(r);
                let signature = r
                    .encrypted_content
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_default();
                let redacted = r
                    .redacted_thinking
                    .as_deref()
                    .filter(|data| !data.is_empty());
                // R8 / t4″: see the rule above. The assistant's text +
                // tool_use always stand.
                let r8_suppressed = r8_active
                    && match owner_models[item_idx] {
                        Some(m) => {
                            m != model_slug
                                && !(slug_is_claude
                                    && projection::model_boundary_class(m)
                                        == projection::Boundary::Vertex)
                        }
                        None => !signature.is_empty() || redacted.is_some(),
                    };
                // Ruling 8 & 14 (kp-u4): positional thinking cut recorded on a
                // raw -> D2 flip at prompt start. Purely positional — never
                // consults `owner_models[item_idx]`.
                let cut_suppressed = req.thinking_cut_after_item.is_some_and(|cut| {
                    item_idx > cut
                        && req.thinking_cut_before_item.is_none_or(|end| item_idx < end)
                });
                if !r8_suppressed && !cut_suppressed {
                    if let Some(data) = redacted {
                        pending_assistant.push(ContentBlock::RedactedThinking {
                            data: data.to_owned(),
                        });
                    } else if !thinking.is_empty() || !signature.is_empty() {
                        pending_assistant.push(ContentBlock::Thinking {
                            thinking,
                            signature,
                        });
                    }
                }
            }
        }
    }

    flush_assistant(&mut pending_assistant, &mut messages);
    flush_user(&mut pending_user, &mut messages);

    // MW-1 D5 stage 3: adjacency cleanup (emptied user and assistant
    // messages are removed).
    if !native_live_pending {
        clean_orphaned_blocks_by_adjacency(&mut messages);
    }

    // MW-2 D2 (leading-assistant repair): post-merge, pre-strip,
    // pre-trailing-repair — run AFTER the adjacency cleanup so a leading
    // assistant removed by the strip cannot leave two consecutive user
    // messages, and BEFORE the hoist/strip/repair so the synthetic head is
    // part of the shape those stages see. A leading assistant is never the
    // *latest* in a shape that also trails with assistant, so this stage
    // does not interact with the thinking strip. The sentinel is
    // unconditional `[Continue]` — a head has no tool result awaiting, so
    // S-014's label would misdescribe it.
    if messages
        .first()
        .is_some_and(|m| matches!(m.role, MessageRole::Assistant))
    {
        messages.insert(
            0,
            Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(vec![ContentBlock::Text {
                    text: "[Continue]".to_string(),
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                }]),
            },
        );
    }

    // MW-1 D5 stages 4-6: tool_result hoist, the thinking replay / legacy
    // strip (`replay_older` = `thinking_replay != Some("off")` — the row
    // key `thinking_replay`: `None`/default = replay ON), then the
    // trailing-assistant repair.
    hoist_tool_results_to_front(&mut messages);
    strip_thinking_blocks(&mut messages, req.thinking_replay.as_deref() != Some("off"));
    repair_trailing_assistant(&mut messages);

    // R-2 (apex-waj.36 cut 2; SPEC-W2 R-2.4, C-6): the deferred-name
    // advertisement is a `system[]` TEXT BLOCK — not a `role:"system"`
    // message (R-2.5: `MessageRole` has only User/Assistant; a system
    // message landing between a tool_use and its tool_result would be
    // silently stripped by the adjacency cleanup, G-20 — exactly the
    // failure a message-form ad invites). Placed after the row's STABLE
    // instruction blocks (the leading System run) and before any
    // turn-variable block, INSIDE the cached prefix (the marker pass
    // below marks the last system block — T-2.6). An empty deferred set
    // emits nothing (a sentence-only ad has no information to carry).
    // apex-hw0c fix-1: the ad also requires the carrier to be declared by the
    // caller's static region (`d2_carrier_declared`), because the sentence names
    // that tool twice as the way to load the deferred schemas. On a surface that
    // never registers it the encoder declares it neither (the R-3 declaration),
    // so the sentence would otherwise invite a call the dispatcher cannot answer
    // — the cites are on the `TOOL_SEARCH_CARRIER_NAME` doc.
    if req
        .search_admission
        .is_some_and(|admission| admission.admitted())
        && d2_carrier_declared
        && !d2_deferred.is_empty()
    {
        let stable_system_count = items
            .iter()
            .take_while(|item| matches!(item, ConversationItem::System(_)))
            .count();
        let at = stable_system_count.min(system_blocks.len());
        system_blocks.insert(
            at,
            TextBlock {
                r#type: "text".to_string(),
                text: d2_advertisement_fragment(&d2_deferred),
                cache_control: None,
            },
        );
    }

    // ANTHROPIC-WIRE-1 (cut 3): only "1h" reaches the wire; "5m"/absent and
    // unknown tiers map to the wire default (no ttl field).
    let head_ttl = crate::messages::cache_control_ttl(req.cache_ttl.as_deref());
    apply_cache_breakpoints(&mut system_blocks, &mut messages, head_ttl);

    let system: Option<SystemParam> = if system_blocks.is_empty() {
        None
    } else if let [block] = system_blocks.as_slice()
        && block.cache_control.is_none()
    {
        Some(SystemParam::Text(block.text.clone()))
    } else {
        Some(SystemParam::Blocks(system_blocks))
    };

    // MW-2 R6 (delta row 6) — namespace flattening: N/A in V1. This crate's
    // `ToolSpec` is flat (name/description/parameters — zero `namespace` hits
    // in the crate), so there is nothing to flatten here. xli's actual
    // behavior, if a namespaced spec ever reaches the MCP seam (cite the
    // CODE, gap 15 — the `ToolSpec::Namespace` arm's comment claims a
    // single-dot `<namespace>.<name>` convention and is self-contradictory;
    // the code wins): wire.rs:967 `format!("{}__{}", ns.name, f.name)` +
    // `flat_mcp_tool_name` (codex-wire-extensions/src/tool_name.rs:68,
    // `FLAT_MCP_TOOL_NAME_DELIMITER = "__"` :54) — double-underscore flat
    // names, round-tripped by the decoder. RE-AUDIT TRIGGER: any MCP seam
    // change introducing a namespaced tool spec re-opens delta row 6.
    // MGW F1 (apex-ayl.115): client tools first in original order (the
    // untagged Custom variant is the pre-cut flat struct — byte-identical
    // wire shape), then config-selected server-tool members in config
    // order (binding emission order, cache-stability). A server-tools-only
    // row (no client tools) still projects a non-empty tools array.
    let tools: Option<Vec<ToolParam>> = {
        let admitted = req.search_admission.is_some_and(SearchAdmission::admitted);
        let mut mapped: Vec<ToolParam> = req
            .tools
            .iter()
            .map(|t| {
                ToolParam::Custom(crate::messages::ToolCustom {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    input_schema: t.parameters.clone(),
                    cache_control: None,
                    // MSGDEFERLOWER-1 (apex-lk0d): the Messages twin of
                    // `conversation/responses.rs:834`. A static client tool whose
                    // `exposure` (`conversation.rs:922`) the shell already set to
                    // `Deferred` — `turn_base_tool_specs`,
                    // `xai-grok-shell/src/session/acp_session_impl/sampler_turn.rs:361`
                    // — rides an ADMITTED row with `defer_loading: true`. It keeps its
                    // full declaration: the lowering withholds it from the provider's
                    // eager corpus, it never drops it from `tools[]`. Every other cell
                    // emits `None`, which serialises no key (`src/messages.rs:620`), so
                    // an un-admitted row and an admitted row with nothing withheld stay
                    // byte-identical to pre-cut (the scope rule). `Some(false)` is
                    // unrepresentable here, which is R-1.6's donor divergence.
                    defer_loading: (admitted && t.exposure == ToolExposure::Deferred)
                        .then_some(true),
                })
            })
            .collect();
        // F5 per-tool breakpoint: the marker spends the free 4th marker
        // slot on the LAST CLIENT tool. Union-forced re-wrap (MSGW F1):
        // server members are appended AFTER this block, so "last" keeps
        // its pre-cut semantics — the final client tool, never a server
        // member (which carries no cc by config).
        if req.tool_cache_breakpoint == Some(ToolCacheBreakpoint::Last) && !mapped.is_empty() {
            let last = mapped.len() - 1;
            // R-6 (apex-waj.36 cut 1): the marker is PINNED to the last
            // STATIC client tool — this block runs BEFORE the placeholder
            // and materialised appends below, so `last` (and the bytes of
            // tools[0..=last]) are promotion-invariant. Marking the
            // pre-cut `mapped[len-1]` after the appends would move the
            // marker onto a materialised entry on every promotion (the R-6
            // money mutant: a silent, billed per-promotion cache write of
            // the whole tools block). Off/None = zero cache_control under
            // tools[].
            // The scrutinee is `&mut mapped[last]`: the field binds by
            // implicit `&mut` (an explicit `ref mut` is illegal here).
            if let ToolParam::Custom(crate::messages::ToolCustom { cache_control, .. }) =
                &mut mapped[last]
            {
                *cache_control = Some(crate::messages::CacheControl::ephemeral());
            }
        }
        // D2 Materialise (apex-waj.36 cut 1; SPEC-W2 R-7): the
        // DeferredToolPlaceholder takes a FIXED index — the first slot
        // after the static region — when the row admits native discovery.
        // Emitted verbatim (the sha256[:12]=c1b7a0ad4cfe byte pin is N-1's
        // CC5 gate, not this cut's). It is donor parity, NOT a provider
        // requirement (R-7.4): never dispatched, and it counts as deferred
        // for H-12 (a `[placeholder]`-only tools[] trips it by design).
        if let Some(placeholder) = generated.placeholder {
            mapped.push(placeholder);
        }
        // R-3 (apex-waj.36 cut 2; SPEC-W2 R-3; re-ruled by apex-hw0c fix-1): the
        // search carrier declaration — the only tool that loads deferred schemas.
        // An admitted row CANONICALISES the caller's own entry, in place, or
        // declares nothing. The name lookup below is the gate: no match means the
        // caller's surface has no carrier to canonicalise, and cut 2's fallback
        // `None => mapped.push(..)` is gone because it declared a tool no
        // dispatcher can answer (the `TOOL_SEARCH_CARRIER_NAME` doc above carries
        // the dispatch cites). Presets that never register it:
        // `grok_computer_toolset` (xai-grok-agent/src/config.rs:165),
        // `grok_build_concise_toolset` (:279), `explore_toolset` (:349),
        // `plan_toolset` (:362), `opencode_toolset` (:511) — none pushes
        // `search_tool::SearchTool`, and admission cannot see that:
        // `admitted() = supports_search_tool && has_searchable_tools`
        // (conversation/responses.rs:1199-1201) with
        // `has_searchable_tools = !declared_tools.is_empty()` (:1245-1247).
        // In place also keeps the entry position-stable, so the R-6 `Last`
        // breakpoint pin above keeps its pre-cut meaning. R-3.1: `query` +
        // `max_results` both required, `max_results` default 5; R-3.3: NO `limit`
        // key (that is the Responses spelling — optional, default 8).
        // `defer_loading` is not touched here — the static map decides it at
        // `:1535`: a live declared carrier is `None` (no such key on the donor
        // entry — N-1's CC5 byte pin); `true` only if it is itself `Deferred`.
        if admitted
            && let Some(ToolParam::Custom(custom)) = mapped.iter_mut().find(|tool| {
                matches!(
                    tool,
                    ToolParam::Custom(crate::messages::ToolCustom {
                        name,
                        ..
                    }) if name == TOOL_SEARCH_CARRIER_NAME
                )
            })
        {
            custom.description = Some(TOOL_SEARCH_D2_DESCRIPTION.to_owned());
            custom.input_schema = tool_search_d2_input_schema();
        }
        // R-1 (apex-waj.36 cut 1): the materialised region — one entry per
        // distinct FLAT name the conversation has loaded, appended AFTER
        // the static region (and the placeholder), ASCII by flat name
        // (R-1.3). Full schema from the stored definition (R-1.5 — never a
        // {name}-only stub), defer_loading: Some(true) as a class marker,
        // never a load-state flag (R-1.6).
        for (flat, definition) in &d2_materialised {
            let description = definition
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let input_schema = definition
                .get("parameters")
                .cloned()
                .filter(|schema| schema.is_object())
                .unwrap_or_else(|| {
                    tracing::warn!(
                        tool = flat.as_str(),
                        "D2 materialised definition carries no object \
                         `parameters`; declaring a minimal schema"
                    );
                    serde_json::json!({"type": "object"})
                });
            mapped.push(ToolParam::Custom(crate::messages::ToolCustom {
                name: flat.clone(),
                description,
                input_schema,
                cache_control: None,
                defer_loading: Some(true),
            }));
        }
        if !d2_materialised.is_empty() {
            // // R-0.2: the `mid-conversation-tool-changes-2026-07-01`
            // // beta cannot be verified at this seam (catalog fact,
            // // sampler HTTP layer); Cut 2 replaces this warn with the
            // // real check.
            tracing::warn!(
                n = d2_materialised.len(),
                "D2 materialise: {} tool(s) declared from the loaded \
                 discovery set; the mid-conversation-tool-changes beta is \
                 a catalog fact not visible at the encoder seam (R-0.2)",
                d2_materialised.len()
            );
        }
        mapped.extend(emitted_server_tools);
        // The fallback(s) retain their position after configured server tools and client cache markers.
        mapped.extend(generated.fallbacks);
        if mapped.is_empty() {
            None
        } else {
            Some(mapped)
        }
    };

    let dptu = req.disable_parallel_tool_use;
    let tool_choice: Option<ToolChoiceParam> = match req.tool_choice.as_ref() {
        Some(tc) => Some(match tc {
            ConversationToolChoice::Auto => ToolChoiceParam::Auto {
                disable_parallel_tool_use: dptu,
            },
            ConversationToolChoice::Required => ToolChoiceParam::Any {
                disable_parallel_tool_use: dptu,
            },
            ConversationToolChoice::Function(name) => ToolChoiceParam::Tool {
                name: name.clone(),
                disable_parallel_tool_use: dptu,
            },
            // GA {"type":"none"} (docs L1372–1376): the fallback to Auto dies here.
            ConversationToolChoice::None => ToolChoiceParam::None,
        }),
        // Operator declared the toggle with no explicit choice: emit explicit auto (behavior-preserving
        // — auto is the default) carrying the toggle.
        None => dptu.map(|v| ToolChoiceParam::Auto {
            disable_parallel_tool_use: Some(v),
        }),
    };

    // WIRE-NEUTRAL-2 (apex-ayl.86): ultra is resolved at the REQUEST level,
    // not the enum level — `to_messages_api` still maps Ultra to the raw
    // "ultra" (untouched, pinned by M4); this arm intercepts before
    // emission and carries the shell-resolved menu tier, falling back to
    // wire "max" when it is None (no menu / legacy row). The raw "ultra"
    // never reaches the messages wire (I9). Sub-ultra efforts ride the
    // pre-cut `to_messages_api` path, zero-diff (M2).
    let effort = match req.reasoning_effort {
        Some(crate::ReasoningEffort::Ultra) => Some(
            req.ultra_wire_effort
                .unwrap_or(crate::ReasoningEffort::Max)
                .as_str()
                .to_string(),
        ),
        other => other
            .and_then(|e| e.to_messages_api())
            .map(|s| s.to_string()),
    };

    // A wire schema here suppresses tool calls, so the agent routes structured output through the StructuredOutput tool instead
    let format = req
        .json_schema
        .as_ref()
        .map(|schema| crate::messages::OutputFormat::JsonSchema {
            schema: schema.clone(),
        });

    // Per-model thinking knowledge (D4): the table row wins when the slug
    // has one; until MW-3 fills the table this is exactly the current
    // effort-driven default (effort -> Adaptive summarized; else none).
    // Driven by reasoning_effort only, not by json_schema.
    let model = req.model.as_deref().unwrap_or_default();
    let thinking = crate::messages_model::messages_thinking_config(model, req.reasoning_effort);

    let output_config = if effort.is_some() || format.is_some() {
        Some(OutputConfig {
            effort: effort.map(RequestPresence::value).unwrap_or_default(),
            format: format.map(RequestPresence::value).unwrap_or_default(),
        })
    } else {
        None
    };

    // REQVALID-1 47b (D-4): the trusted pipeline producer builds through
    // the in-crate from_parts seam (the struct fields are private to the
    // messages module; the empty-model output stays legal here — the
    // client funnel's fill_model seam is the pre-fill contract).
    MessagesRequest::from_parts(MessagesRequestParts {
        model: req.model.clone().unwrap_or_default(),
        messages,
        max_tokens: match req.max_output_tokens {
            Some(budget) => budget.max(crate::messages_model::MESSAGES_MAX_OUTPUT_TOKENS_FLOOR),
            // D4 ruling (ledger 2026-09-12): no budget falls back to the
            // R5 pin-sourced table row (9 endpoint-agreement slugs + the
            // cut-5 dotted aliases), else 0 — the live proxy tolerates 0
            // (pre-MW-1 wire parity); a
            // floor-1 fallback truncated every no-budget turn (L2
            // l2_messages_wire, stop_reason=max_tokens).
            // ANTHROPIC-WIRE-1 (cut 5): the no-row case warns — the
            // pipeline client fill (responses_budget_fallback) is what
            // floors those slugs; the standalone builder keeps 0.
            None => match crate::messages_model::messages_max_output_tokens_opt(model) {
                Some(cap) => cap,
                None => {
                    tracing::warn!(
                        model = %model,
                        "no-budget messages request: no R5 table row (or alias) for the \
                         slug; serializing max_tokens: 0 (pre-warm semantics)"
                    );
                    0
                }
            },
        },
        system,
        tools,
        tool_choice,
        temperature: req.temperature,
        top_p: req.top_p,
        top_k: req.top_k,
        stream: None, // The caller sets this
        stop_sequences: req.stop_sequences.clone(),
        thinking,
        output_config,
        metadata: req.user_id.clone().map(|uid| crate::messages::Metadata {
            user_id: RequestPresence::value(uid),
        }),
        // MGW F1 (apex-ayl.115): the config-declared servers ride the
        // wire in BETA param form (r#type "url").
        mcp_servers: req.mcp_servers.clone().map(|decls| {
            decls
                .into_iter()
                .map(|d| crate::messages::McpServerParam {
                    r#type: "url".to_string(),
                    name: d.name,
                    url: d.url,
                    authorization_token: d.authorization_token,
                    tool_configuration: d.tool_configuration,
                })
                .collect()
        }),
    })
}

/// `Thinking` is dropped because this `From` returns a single item; the streaming consumer emits the sibling `Reasoning` item instead.
impl From<crate::messages::MessagesResponse> for ConversationItem {
    fn from(resp: crate::messages::MessagesResponse) -> Self {
        use crate::messages::ContentBlock;

        let mut content = String::new();
        let mut tool_calls = Vec::new();

        for block in resp.content {
            match block {
                ContentBlock::Text { text, .. } => {
                    if !content.is_empty() {
                        content.push('\n');
                    }
                    content.push_str(&text);
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => {
                    tool_calls.push(ToolCall {
                        namespace: None,
                        id: Arc::<str>::from(id),
                        name,
                        arguments: Arc::<str>::from(
                            serde_json::to_string(&input).unwrap_or_default(),
                        ),
                    });
                }
                // Thinking is dropped; see the doc comment above
                ContentBlock::Thinking { .. } => {}
                _ => {} // Image and ToolResult are not expected in assistant responses
            }
        }

        ConversationItem::Assistant(AssistantItem {
            content: Arc::<str>::from(content),
            tool_calls,
            model_id: Some(resp.model),
            model_fingerprint: None,
            reasoning_effort: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::build_messages_request;
    use crate::conversation::ConversationRequest;

    /// M1 (SDD §4, WIRE-NEUTRAL-2): a messages-wire request carrying ultra
    /// with the shell-resolved menu tier emits the RESOLVED tier in
    /// `output_config.effort` — and the raw string "ultra" appears NOWHERE
    /// in the encoded body (I9).
    #[test]
    fn messages_ultra_resolves_to_menu_tier() {
        let mut req = ConversationRequest::default();
        req.model = Some("claude-opus-5-test".to_owned());
        req.reasoning_effort = Some(crate::ReasoningEffort::Ultra);
        req.ultra_wire_effort = Some(crate::ReasoningEffort::Xhigh);
        let built = build_messages_request(&req);
        let encoded = serde_json::to_string(&built).expect("messages request encodes");
        assert!(
            encoded.contains("\"effort\":\"xhigh\""),
            "ultra must resolve to the menu-derived tier: {encoded}"
        );
        assert!(
            !encoded.contains("ultra"),
            "raw ultra must never reach the messages wire (I9): {encoded}"
        );
    }

    /// M2 (SDD §4, WIRE-NEUTRAL-2): sub-ultra messages bytes are UNCHANGED
    /// — the field is inert when the effort is not ultra, and
    /// None/Minimal leave `output_config` absent, as today.
    #[test]
    fn messages_subultra_unchanged() {
        let mut req = ConversationRequest::default();
        req.model = Some("claude-opus-5-test".to_owned());
        req.reasoning_effort = Some(crate::ReasoningEffort::Xhigh);
        req.ultra_wire_effort = Some(crate::ReasoningEffort::Xhigh);
        let built = build_messages_request(&req);
        let encoded = serde_json::to_string(&built).expect("messages request encodes");
        assert!(
            encoded.contains("\"effort\":\"xhigh\""),
            "sub-ultra goes through the pre-cut to_messages_api path: {encoded}"
        );
        for effort in [
            Some(crate::ReasoningEffort::None),
            Some(crate::ReasoningEffort::Minimal),
            None,
        ] {
            let mut req = ConversationRequest::default();
            req.model = Some("claude-opus-5-test".to_owned());
            req.reasoning_effort = effort;
            req.ultra_wire_effort = Some(crate::ReasoningEffort::Xhigh);
            let built = build_messages_request(&req);
            assert!(
                built.output_config().is_none(),
                "{effort:?}: output_config stays absent, as today"
            );
        }
    }

    /// M3 (SDD §4, WIRE-NEUTRAL-2): a fieldless ultra (menu-less /
    /// ultra-only edge — the S4/S5 analog) falls back to wire "max" —
    /// no raw "ultra" (I9; the R-MENU-DERIVED no-menu fallback).
    #[test]
    fn messages_ultra_fieldless_falls_back_to_max() {
        let mut req = ConversationRequest::default();
        req.model = Some("claude-opus-5-test".to_owned());
        req.reasoning_effort = Some(crate::ReasoningEffort::Ultra);
        // `ultra_wire_effort` stays `None` (default).
        let built = build_messages_request(&req);
        let encoded = serde_json::to_string(&built).expect("messages request encodes");
        assert!(
            encoded.contains("\"effort\":\"max\""),
            "fieldless ultra falls back to wire-legal max: {encoded}"
        );
        assert!(
            !encoded.contains("ultra"),
            "no raw ultra on the messages wire (I9): {encoded}"
        );
    }

    /// M4 (SDD §4, WIRE-NEUTRAL-2): the resolution happens at the REQUEST
    /// level, not the enum level — `to_messages_api` still maps Ultra to
    /// the raw "ultra" at the enum level (untouched), and the
    /// `build_messages_request` ultra arm intercepts before emission
    /// (pins the §3.4b field-approach decision).
    #[test]
    fn resolution_happens_at_request_level_not_enum_level() {
        assert_eq!(
            crate::ReasoningEffort::Ultra.to_messages_api(),
            Some("ultra"),
            "the enum-level mapping is untouched by this cut"
        );
        let mut req = ConversationRequest::default();
        req.model = Some("claude-opus-5-test".to_owned());
        req.reasoning_effort = Some(crate::ReasoningEffort::Ultra);
        req.ultra_wire_effort = Some(crate::ReasoningEffort::Xhigh);
        let built = build_messages_request(&req);
        let encoded = serde_json::to_string(&built).expect("messages request encodes");
        assert!(
            !encoded.contains("ultra"),
            "the request-level consumption intercepts the raw value: {encoded}"
        );
        assert!(
            encoded.contains("\"effort\":\"xhigh\""),
            "the resolved tier reaches the wire: {encoded}"
        );
    }
}
