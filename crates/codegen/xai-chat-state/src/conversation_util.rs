//! Pure conversation-shape helpers, kept crate-neutral so both the session
//! layer (`xai-grok-shell`) and the `ChatStateActor` can share one definition
//! of "align the leading System message with a prompt".

use std::sync::Arc;

use xai_grok_sampling_types::conversation::ConversationItem;

/// A memory block is a complete suffix of the primary system message. An
/// example in the prompt or a human message that quotes the tag has no effect.
pub fn split_memory_context(prompt: &str) -> (&str, Option<&str>) {
    let Some(start) = prompt.rfind(crate::MEMORY_CONTEXT_OPEN_TAG) else {
        return (prompt, None);
    };
    let (prefix, block) = prompt.split_at(start);
    if (!prefix.is_empty() && !prefix.ends_with("\n\n"))
        || !block
            .trim_end_matches(['\n', '\r'])
            .ends_with(crate::MEMORY_CONTEXT_CLOSE_TAG)
    {
        return (prompt, None);
    }
    (prefix.trim_end_matches('\n'), Some(block))
}

/// Instructions are pinned to the turn. The admitted manifest comes from
/// current history, including an insertion or privacy revocation after pinning.
pub fn with_current_memory(prompt: &str, canonical: &str) -> Arc<str> {
    let (instructions, old) = split_memory_context(prompt);
    let (_, current) = split_memory_context(canonical);
    if old == current {
        return Arc::from(prompt);
    }
    match current {
        Some(block) if !instructions.is_empty() => Arc::from(format!(
            "{}\n\n{block}",
            instructions.trim_end_matches('\n')
        )),
        Some(block) => Arc::from(block),
        None => Arc::from(instructions),
    }
}

/// A native checkpoint may cover the system item. In that case the runtime
/// appends the frozen block in one unprivileged reminder instead.
pub fn appended_memory_context(item: &ConversationItem) -> Option<&str> {
    use xai_grok_sampling_types::{ContentPart, SyntheticReason};
    let ConversationItem::User(user) = item else {
        return None;
    };
    if user.synthetic_reason != SyntheticReason::SystemReminder {
        return None;
    }
    let [ContentPart::Text { text }] = user.content.as_slice() else {
        return None;
    };
    let (open, body) = text.split_once('\n')?;
    let (body, close) = body.rsplit_once('\n')?;
    let tag = open.strip_prefix('<')?.strip_suffix('>')?;
    if close.strip_prefix("</")?.strip_suffix('>')? != tag
        || !body.starts_with(crate::MEMORY_CONTEXT_OPEN_TAG)
        || !body.ends_with(crate::MEMORY_CONTEXT_CLOSE_TAG)
    {
        return None;
    }
    Some(body)
}

pub fn memory_context(items: &[ConversationItem]) -> Option<&str> {
    if let Some(ConversationItem::System(system)) = items.first()
        && system.synthetic_reason.is_primary()
        && let (_, Some(block)) = split_memory_context(&system.content)
    {
        return Some(block);
    }
    items.iter().find_map(appended_memory_context)
}

pub fn is_memory_delta(item: &ConversationItem) -> bool {
    matches!(item, ConversationItem::User(user)
        if user.synthetic_reason == xai_grok_sampling_types::SyntheticReason::MemoryDelta)
}

/// Remove only runtime-origin memory data. In particular, a user's literal
/// XML examples survive both privacy revocation and a history replay.
pub fn remove_memory_context(items: &mut Vec<ConversationItem>) -> bool {
    let mut changed = false;
    if let Some(ConversationItem::System(system)) = items.first_mut()
        && system.synthetic_reason.is_primary()
        && let (prefix, Some(_)) = split_memory_context(&system.content)
    {
        system.content = Arc::from(prefix);
        changed = true;
    }
    let count = items.len();
    items.retain(|item| !is_memory_delta(item) && appended_memory_context(item).is_none());
    changed || items.len() != count
}

/// Equal after trimming trailing `\n`/`\r` from both sides.
/// Attach idempotency: a stored head that differs only by a trailing newline is already matching.
/// Interior and leading whitespace are significant.
pub fn canonical_system_prompt_eq(a: &str, b: &str) -> bool {
    a.trim_end_matches(['\n', '\r']) == b.trim_end_matches(['\n', '\r'])
}

/// Replace the leading `System` message with `prompt`, or insert one. Returns whether it changed.
/// A head already equal modulo trailing newlines is left untouched (KV-cache-friendly idempotency).
/// Shared by cold-load pre-apply and the atomic actor head swap.
#[must_use]
pub fn replace_or_insert_system_head(
    conversation: &mut Vec<ConversationItem>,
    prompt: &str,
) -> bool {
    match conversation.first_mut() {
        Some(ConversationItem::System(sys)) => {
            if canonical_system_prompt_eq(sys.content.as_ref(), prompt) {
                return false;
            }
            sys.content = Arc::from(prompt);
            true
        }
        // No usable head: prepend, which leaves every existing row where it is.
        // Named per variant rather than wildcarded (apex-waj.21): a leading
        // `Discovery` row must fall here too — inserting a System head in front of
        // it keeps both halves of the pair intact (ruling apex-waj.18 A-26) and
        // cannot be read as "the head already matches".
        Some(
            ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::Discovery { .. },
        )
        | None => {
            conversation.insert(0, ConversationItem::system(prompt));
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_prompt(conversation: &[ConversationItem]) -> Option<&str> {
        conversation.first().and_then(|item| match item {
            ConversationItem::System(s) => Some(s.content.as_ref()),
            _ => None,
        })
    }

    #[test]
    fn canonical_system_prompt_eq_ignores_trailing_newlines() {
        assert!(canonical_system_prompt_eq("hello\n", "hello"));
        assert!(canonical_system_prompt_eq("hello\r\n", "hello"));
        assert!(!canonical_system_prompt_eq("hello", "world"));
    }

    #[test]
    fn canonical_system_prompt_eq_respects_interior_and_leading_whitespace() {
        assert!(canonical_system_prompt_eq("a\nb\n", "a\nb"));
        assert!(!canonical_system_prompt_eq("a\nb", "ab"));
        assert!(!canonical_system_prompt_eq(" hello", "hello"));
    }

    #[test]
    fn replace_or_insert_system_head_replaces_stored_head() {
        let mut history = vec![
            ConversationItem::system("default system prompt"),
            ConversationItem::user("hi"),
        ];
        assert!(replace_or_insert_system_head(
            &mut history,
            "client override"
        ));
        assert_eq!(system_prompt(&history), Some("client override"));
        assert_eq!(history.len(), 2, "must not wipe user turns");
    }

    #[test]
    fn replace_or_insert_system_head_noop_when_unchanged() {
        let mut history = vec![
            ConversationItem::system("same prompt"),
            ConversationItem::user("hi"),
        ];
        assert!(!replace_or_insert_system_head(
            &mut history,
            "same prompt\n"
        ));
    }

    #[test]
    fn replace_or_insert_system_head_inserts_when_first_is_not_system() {
        let mut history = vec![ConversationItem::user("hi")];
        assert!(replace_or_insert_system_head(
            &mut history,
            "client override"
        ));
        assert_eq!(system_prompt(&history), Some("client override"));
        assert_eq!(history.len(), 2, "inserts at head, keeps existing turns");
    }

    #[test]
    fn replace_or_insert_system_head_inserts_into_empty() {
        let mut history: Vec<ConversationItem> = vec![];
        assert!(replace_or_insert_system_head(
            &mut history,
            "client override"
        ));
        assert_eq!(system_prompt(&history), Some("client override"));
    }
}
