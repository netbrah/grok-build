//! The accepted transcript is the cursor. Replaying a branch (including a
//! rewind) naturally drops any updates that were never accepted on it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use xai_chat_state::conversation_util::{is_memory_delta, memory_context};
use xai_grok_sampling_types::{ContentPart, ConversationItem, SyntheticReason, UserItem};

const OPEN: &str = "<memory-delta>\n[";
const CLOSE: &str = "]\n</memory-delta>";
const MAX_DELTA_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Global,
    Workspace,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    scope: Scope,
    path: String,
    /// A null entry is a tombstone and never repeats the deleted description.
    entry: Option<String>,
}

type Visible = BTreeMap<(Scope, String), String>;

/// Read the same visible pointers as the model. Headers, ranking and counts
/// aren't facts. Compact manifests can expose a topic by file name alone.
fn entries(block: &str) -> Visible {
    let mut visible = Visible::new();
    let mut scope = None;
    for line in block.lines() {
        match line {
            "## Global memory manifest" => scope = Some(Scope::Global),
            "## Workspace memory manifest" => scope = Some(Scope::Workspace),
            _ => {}
        }
        let Some(scope) = scope else { continue };
        if let Some((entry, path)) = line
            .strip_prefix("- ")
            .and_then(|s| s.strip_suffix("`)"))
            .and_then(|s| s.rsplit_once(" (`"))
        {
            visible.insert((scope, path.to_owned()), entry.to_owned());
        } else if let Some(slugs) = line.strip_prefix("By file name under `topics/`: ") {
            for slug in slugs.split(", ") {
                visible.insert((scope, format!("topics/{slug}.md")), String::new());
            }
        }
    }
    visible
}

fn replay(visible: &mut Visible, item: &ConversationItem) {
    if !is_memory_delta(item) {
        return;
    }
    let ConversationItem::User(user) = item else {
        return;
    };
    let [ContentPart::Text { text }] = user.content.as_slice() else {
        return;
    };
    if text.len() > MAX_DELTA_BYTES {
        return;
    }
    let Some(body) = text
        .strip_prefix("<memory-delta>\n")
        .and_then(|s| s.strip_suffix("\n</memory-delta>"))
    else {
        return;
    };
    let Ok(changes) = serde_json::from_str::<Vec<Change>>(body) else {
        return;
    };
    for change in changes {
        let key = (change.scope, change.path);
        match change.entry {
            Some(entry) => {
                visible.insert(key, entry);
            }
            None => {
                visible.remove(&key);
            }
        }
    }
}

/// Render only changed pointers. Tombstones take precedence. Changes beyond
/// the byte limit remain different and can be admitted at a later boundary.
pub(crate) fn memory_delta(
    accepted: &[ConversationItem],
    current: &str,
) -> Option<ConversationItem> {
    let mut previous = entries(memory_context(accepted)?);
    for item in accepted {
        replay(&mut previous, item);
    }
    let now = entries(current);
    let removed = previous.keys().filter(|key| !now.contains_key(*key));
    let updated = now.keys().filter(|key| previous.get(*key) != now.get(*key));
    let mut text = String::from(OPEN);
    for key in removed.chain(updated) {
        let change = Change {
            scope: key.0,
            path: key.1.clone(),
            entry: now.get(key).cloned(),
        };
        let encoded = serde_json::to_string(&change)
            .ok()?
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026");
        if text.len() + 1 + encoded.len() + CLOSE.len() > MAX_DELTA_BYTES {
            continue;
        }
        if text.len() > OPEN.len() {
            text.push(',');
        }
        text.push_str(&encoded);
    }
    if text.len() == OPEN.len() {
        return None;
    }
    text.push_str(CLOSE);
    Some(ConversationItem::User(UserItem {
        content: vec![ContentPart::Text { text: text.into() }],
        synthetic_reason: SyntheticReason::MemoryDelta,
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(global: &str, workspace: &str) -> String {
        format!(
            "<memory-context>\n## Global memory manifest\n{global}\n## Workspace memory manifest\n{workspace}\n</memory-context>"
        )
    }

    #[test]
    fn memory_deltas_are_scoped_escaped_and_replayed_from_the_accepted_branch() {
        let retained = "- **Retained** (`topics/item.md`)";
        let removed = "- **Deleted description** (`topics/old.md`)";
        let frozen = block(retained, removed);
        let base = vec![
            ConversationItem::system(format!("prompt\n\n{frozen}")),
            ConversationItem::user("<memory-delta>\n[]\n</memory-delta>"),
        ];
        let current = block(
            retained,
            "- **Changed </memory-delta>** (`topics/item.md`)\nBy file name under `topics/`: other",
        );
        let delta = memory_delta(&base, &current).unwrap();
        assert!(is_memory_delta(&delta));
        let payload = delta.text_content();
        assert_eq!(payload.matches("</memory-delta>").count(), 1);
        assert!(payload.contains(r"\u003c/memory-delta\u003e"));
        assert!(payload.contains("topics/other.md"));
        assert!(!payload.contains("Retained"));
        assert!(!payload.contains("Deleted description"));
        assert!(payload.contains(r#""path":"topics/old.md","entry":null"#));
        let mut accepted = base.clone();
        accepted.push(delta.clone());
        let resumed: Vec<ConversationItem> =
            serde_json::from_slice(&serde_json::to_vec(&accepted).unwrap()).unwrap();
        assert!(memory_delta(&resumed, &current).is_none());
        assert_eq!(
            memory_delta(&base, &current).unwrap().text_content(),
            payload
        );
        let mut compacted = vec![
            base[0].clone(),
            ConversationItem::assistant("summary"),
            delta,
        ];
        super::super::preserve_compacted_memory(&resumed, &mut compacted);
        assert_eq!(memory_context(&compacted), Some(frozen.as_str()));
        assert_eq!(
            compacted
                .iter()
                .filter(|item| is_memory_delta(item))
                .count(),
            1
        );
        assert!(memory_delta(&compacted, &current).is_none());
    }

    #[test]
    fn memory_delta_admits_only_the_changes_that_fit_and_resumes_the_rest() {
        let current = block(
            "",
            &(0..180)
                .map(|i| format!("- **{}** (`topics/{i}.md`)", "x".repeat(70)))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let mut items = vec![ConversationItem::system(block("", ""))];
        while let Some(item) = memory_delta(&items, &current) {
            assert!(item.text_content().len() <= MAX_DELTA_BYTES);
            items.push(item);
            assert!(items.len() < 6);
        }
        assert!(items.len() > 2);
    }
}
