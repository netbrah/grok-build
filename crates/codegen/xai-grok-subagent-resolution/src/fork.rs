//! Fork raw context only within a verified replay domain.
use xai_grok_sampling_types::{BackendToolKind, ConversationItem, ReplayAffinity};
use xai_tool_types::{SubagentContextMode, SubagentContextRequest};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkDirective {
    /// Fresh spawn — no inherited history.
    None,
    /// Same-model fork: the parent's raw items are copied (window/tail
    /// guards, summarized `<background_context>` fallback).
    Verbatim,
    /// Cross-model fork: the parent history is rendered into a plaintext
    /// `<forked_context>` digest. Raw items never cross the model boundary.
    Digest,
}

impl ForkDirective {
    /// Resolve the directive from the caller's context request, the child
    /// model's catalog default, and the resolved child and parent bindings.
    pub fn resolve(
        requested: SubagentContextRequest,
        child_model_default: Option<SubagentContextMode>,
        child: &ReplayAffinity,
        parent: &ReplayAffinity,
    ) -> Self {
        let effective = requested.resolve(child_model_default);
        if effective != SubagentContextMode::Fork {
            return Self::None;
        }
        if parent.opaque_compatible(child) {
            Self::Verbatim
        } else {
            Self::Digest
        }
    }
}

/// Portable legacy text has no native state to leak. Unbound opaque artifacts
/// require a digest even when the child has the same display name.
pub fn fork_crosses_model(items: &[ConversationItem], child: &ReplayAffinity) -> bool {
    let mut owned = false;
    for item in items.iter().rev() {
        match item {
            ConversationItem::Assistant(assistant) => {
                let source = assistant
                    .replay
                    .as_ref()
                    .and_then(|meta| meta.affinity.as_ref());
                if let Some(origin) = source {
                    if !origin.opaque_compatible(child) {
                        return true;
                    }
                } else if assistant
                    .model_id
                    .as_deref()
                    .is_some_and(|model| model != child.wire_model_id)
                {
                    return true;
                }
                owned = source.is_some();
            }
            ConversationItem::Discovery { .. } if !owned => return true,
            ConversationItem::BackendToolCall(call) => match &call.kind {
                BackendToolKind::CodexRawInput(raw) => {
                    if raw
                        .source_affinity
                        .as_ref()
                        .is_none_or(|s| !s.opaque_compatible(child))
                    {
                        return true;
                    }
                }
                _ if !owned => return true,
                _ => {}
            },
            ConversationItem::Reasoning(r) if !owned && r.encrypted_content.is_some() => {
                return true;
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_) => {
                owned = false;
            }
            _ => {}
        }
    }
    false
}

pub fn fork_directive_for_items(
    items: &[ConversationItem],
    child: &ReplayAffinity,
) -> ForkDirective {
    if fork_crosses_model(items, child) {
        ForkDirective::Digest
    } else {
        ForkDirective::Verbatim
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xai_grok_sampling_types::{HistoryProjector, ReplayWire};

    fn binding(model: &str) -> ReplayAffinity {
        ReplayAffinity {
            wire: ReplayWire::GenerateContent,
            provider_id: "provider".into(),
            endpoint_origin: "https://example.test".into(),
            wire_model_id: model.into(),
            account_scope: "account".into(),
            enc_affinity_pin: "pin".into(),
            responses_framing: "standard".into(),
            thinking_enabled: true,
            replay_affecting_betas: Default::default(),
        }
    }

    #[test]
    fn fork_crosses_model_compares_account_origin_and_pin_even_for_the_same_model() {
        let source = binding("model");
        let mut items = [ConversationItem::assistant_with_model("text", "alias")];
        HistoryProjector::stamp(&mut items, &source, 0, &Default::default());
        assert_eq!(
            fork_directive_for_items(&items, &source),
            ForkDirective::Verbatim
        );
        for child in [
            ReplayAffinity {
                account_scope: "different".into(),
                ..source.clone()
            },
            ReplayAffinity {
                endpoint_origin: "https://other.test".into(),
                ..source.clone()
            },
            ReplayAffinity {
                enc_affinity_pin: "different".into(),
                ..source.clone()
            },
            ReplayAffinity {
                account_scope: String::new(),
                ..source.clone()
            },
            binding("other"),
        ] {
            assert_eq!(
                fork_directive_for_items(&items, &child),
                ForkDirective::Digest
            );
            assert_eq!(
                ForkDirective::resolve(SubagentContextRequest::FORK, None, &child, &source),
                ForkDirective::Digest
            );
        }
        assert!(!fork_crosses_model(
            &[ConversationItem::user("hi")],
            &source
        ));
    }

    #[test]
    fn review_2a_discovery_needs_a_compatible_owner_even_on_legacy_forks() {
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
        let source = binding("model");
        let discovery = ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(serde_json::json!({
                "type": "tool_search_call", "id": "tsc_1", "call_id": "call_1",
                "status": "completed", "execution": "client",
                "arguments": { "query": "lookup", "limit": 1 }
            }))
            .unwrap(),
        };
        let mut items = [
            discovery,
            ConversationItem::assistant_with_model("text", "model"),
        ];
        assert_eq!(
            fork_directive_for_items(&items, &source),
            ForkDirective::Digest
        );
        assert_eq!(
            fork_directive_for_items(&items[1..], &source),
            ForkDirective::Verbatim
        );
        assert_eq!(
            fork_directive_for_items(&items[1..], &binding("other")),
            ForkDirective::Digest
        );

        HistoryProjector::stamp(&mut items, &source, 0, &Default::default());
        assert_eq!(
            fork_directive_for_items(&items, &source),
            ForkDirective::Verbatim
        );
        let foreign = ReplayAffinity {
            wire: ReplayWire::Messages,
            ..source
        };
        assert_eq!(
            fork_directive_for_items(&items, &foreign),
            ForkDirective::Digest
        );
    }

    #[test]
    fn fork_directive_resolution_precedence_and_model_routing() {
        use xai_tool_types::SubagentContextMode as Mode;
        let model = binding("m");
        for (requested, default, expected) in [
            (
                SubagentContextRequest::FRESH,
                Some(Mode::Fork),
                ForkDirective::None,
            ),
            (
                SubagentContextRequest::FORK,
                Some(Mode::Fresh),
                ForkDirective::Verbatim,
            ),
            (
                SubagentContextRequest::Default,
                Some(Mode::Fork),
                ForkDirective::Verbatim,
            ),
            (
                SubagentContextRequest::Default,
                Some(Mode::Fresh),
                ForkDirective::None,
            ),
            (SubagentContextRequest::Default, None, ForkDirective::None),
        ] {
            assert_eq!(
                ForkDirective::resolve(requested, default, &model, &model),
                expected
            );
        }
    }
}
