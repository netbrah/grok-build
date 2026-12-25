//! A live edit surface is independent of an agent's identity and replayed calls.

use crate::{ConversationItem, ConversationRequest, PatchMode};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileEditToolProfile {
    ApplyPatchFreeform,
    ApplyPatchJson,
    StockEdit,
}

impl FileEditToolProfile {
    /// The model's declared harness selects a slot. The authenticated route
    /// and session negotiation select its encoding. Neither grants a tool.
    pub fn for_model(agent_type: &str, mode: PatchMode) -> Self {
        match (agent_type, mode) {
            ("codex", PatchMode::Freeform) => Self::ApplyPatchFreeform,
            ("codex", PatchMode::Json) => Self::ApplyPatchJson,
            _ => Self::StockEdit,
        }
    }

    pub fn uses_apply_patch(self) -> bool {
        self.patch_mode().is_some()
    }

    pub fn patch_mode(self) -> Option<PatchMode> {
        match self {
            Self::ApplyPatchFreeform => Some(PatchMode::Freeform),
            Self::ApplyPatchJson => Some(PatchMode::Json),
            Self::StockEdit => None,
        }
    }
}

/// Explain foreign pairs without changing the transcript, granting a tool or
/// interpolating provider-supplied names or arguments into the system prompt.
pub(crate) fn append_transition_note(request: &mut ConversationRequest) {
    fn edit(name: &str) -> Option<&'static str> {
        ["apply_patch", "search_replace", "hashline_edit"]
            .into_iter()
            .find(|id| *id == name)
    }
    let mut edits = request
        .tools
        .iter()
        .filter(|tool| tool.namespace.is_none())
        .filter_map(|tool| edit(&tool.name));
    let Some(live) = edits.next() else {
        return;
    };
    let last = request.items.iter().rev().find_map(|item| match item {
        ConversationItem::Assistant(a) => a
            .tool_calls
            .iter()
            .rev()
            .filter(|c| c.namespace.as_deref().is_none_or(|ns| ns == "functions"))
            .find_map(|c| edit(&c.name)),
        _ => None,
    });
    if edits.next().is_some() || last.is_none_or(|name| name == live) {
        return;
    }
    if let Some(ConversationItem::System(head)) = request.items.first_mut() {
        let note = format!(
            "\n\nFile editing tools have changed. Use `{live}` for new edits. Earlier edit calls and results are historical. Do not repeat them."
        );
        if !head.content.ends_with(&note) {
            head.content = format!("{}{note}", head.content).into();
        }
    }
}
