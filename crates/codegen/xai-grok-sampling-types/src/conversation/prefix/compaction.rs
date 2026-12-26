//! A remote checkpoint occupies one canonical row. Its local text is always
//! readable. Exact native replay can substitute that row only on the send copy.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use xai_grok_session_kernel::{
    compaction::{self, CompactionCommitted, CompactionError},
    frame::CasBlobRef,
};

use crate::{
    BackendToolCallItem, BackendToolKind, CodexRawInputItem, ConversationItem as Item,
    HistoryProjector, ReplayWire,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CompactionView {
    checkpoint: CompactionCommitted,
    branch: Vec<u64>,
    pairs: Vec<(u64, u64)>,
    native: CodexRawInputItem,
}

pub(crate) fn read_sidecar<'de, D>(d: D) -> Result<Option<Box<CompactionView>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value).ok())
}

fn source_pairs(history: &[Item]) -> Result<Vec<(u64, u64)>, CompactionError> {
    let mut pending = BTreeMap::<&str, u64>::new();
    let mut pairs = Vec::new();
    for (index, item) in history.iter().enumerate() {
        let position = index as u64 + 1;
        match item {
            Item::Assistant(a) => {
                for call in &a.tool_calls {
                    if pending.insert(call.id.as_ref(), position).is_some() {
                        return Err(CompactionError::InvalidPair);
                    }
                }
            }
            Item::ToolResult(result) => {
                if let Some(call) = pending.remove(result.tool_call_id.as_str()) {
                    pairs.push((call, position));
                }
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        return Err(CompactionError::InvalidPair);
    }
    Ok(pairs)
}

impl HistoryProjector {
    /// V1 rows lack permanent kernel entry IDs. Allocate opaque coordinates
    /// once for this immutable source snapshot and persist them with the cut.
    pub fn seal_remote_compaction(
        items: &mut [Item],
        source: &[Item],
        snapshot_id: u64,
        fallback: String,
    ) -> Result<(), CompactionError> {
        let branch = (1..=source.len() as u64)
            .map(|position| {
                snapshot_id
                    .checked_add(position)
                    .ok_or(CompactionError::InvalidCursor)
            })
            .collect::<Result<_, _>>()?;
        Self::seal_remote_branch(items, branch, source_pairs(source)?, fallback)
    }

    /// Share the owner's immutable cut, including discovery pairs, with replay.
    pub fn seal_remote_branch(
        items: &mut [Item],
        branch: Vec<u64>,
        pairs: Vec<(u64, u64)>,
        fallback: String,
    ) -> Result<(), CompactionError> {
        if fallback.lines().skip(1).all(|line| line.trim().is_empty()) {
            return Err(CompactionError::InvalidCheckpoint);
        }
        let Some(row @ Item::BackendToolCall(_)) = items.last_mut() else {
            return Err(CompactionError::InvalidCheckpoint);
        };
        let Item::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(raw),
        }) = &*row
        else {
            return Err(CompactionError::InvalidCheckpoint);
        };
        if !matches!(
            raw.raw.get("type").and_then(serde_json::Value::as_str),
            Some("compaction" | "context_compaction")
        ) || raw
            .raw
            .get("encrypted_content")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(CompactionError::InvalidCheckpoint);
        }
        let source_binding = raw
            .source_affinity
            .as_deref()
            .ok_or(CompactionError::InvalidCheckpoint)?;
        if source_binding.wire != ReplayWire::Responses {
            return Err(CompactionError::InvalidCheckpoint);
        }
        let len = branch.len() as u64;
        compaction::validate_cut(len, len, &pairs)?;
        let through = branch.last().copied().ok_or(CompactionError::InvalidCut)?;
        let native_bytes =
            serde_json::to_vec(raw).map_err(|_| CompactionError::InvalidCheckpoint)?;
        let checkpoint = CompactionCommitted {
            base_seq: len,
            canonical_through_entry_id: through,
            source_binding: source_binding.clone(),
            canonical_summary_blob: Some(CasBlobRef::new(fallback.as_bytes())),
            native_compaction_blob: Some(CasBlobRef::new(&native_bytes)),
            provider_replay_through_entry_id: Some(through),
        };
        checkpoint.validate_shape()?;
        let mut canonical = Item::assistant(fallback);
        if let Item::Assistant(a) = &mut canonical {
            let replay = a.replay.get_or_insert_with(Default::default);
            replay.affinity = Some(source_binding.clone());
            replay.compaction = Some(Box::new(CompactionView {
                checkpoint,
                branch,
                pairs,
                native: raw.clone(),
            }));
        }
        *row = canonical;
        Ok(())
    }

    /// Return only a validated native checkpoint with a readable fallback.
    /// The kernel's affinity projection independently decides target eligibility.
    pub fn compaction_native(item: &Item) -> Option<&CodexRawInputItem> {
        if let Item::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(raw),
        }) = item
        {
            return (matches!(
                raw.raw.get("type").and_then(serde_json::Value::as_str),
                Some("compaction" | "context_compaction")
            ) && raw
                .cross_provider_fallback
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
                && raw.source_affinity.as_ref().is_some_and(|binding| {
                    binding.wire == ReplayWire::Responses && binding.opaque_compatible(binding)
                }))
            .then_some(raw);
        }
        let Item::Assistant(a) = item else {
            return None;
        };
        let view = a.replay.as_ref()?.compaction.as_deref()?;
        let checkpoint = &view.checkpoint;
        if !a.tool_calls.is_empty()
            || checkpoint.source_binding.wire != ReplayWire::Responses
            || view.native.source_affinity.as_deref() != Some(&checkpoint.source_binding)
            || checkpoint.base_seq != view.branch.len() as u64
            || view.branch.last() != Some(&checkpoint.canonical_through_entry_id)
            || checkpoint.canonical_summary_blob.as_ref()
                != Some(&CasBlobRef::new(a.content.as_bytes()))
        {
            return None;
        }
        let actual = CasBlobRef::new(&serde_json::to_vec(&view.native).ok()?);
        let selection = compaction::project(
            &view.branch,
            &view.pairs,
            std::slice::from_ref(checkpoint),
            &checkpoint.source_binding,
            |blob| blob == &actual || Some(blob) == checkpoint.canonical_summary_blob.as_ref(),
        )
        .ok()?;
        // The active request carries the tail after the canonical row exactly once.
        // A shorter cursor would need intervening raw rows that this image lacks.
        (selection.blob == Some(&actual) && selection.tail.is_empty()).then_some(&view.native)
    }

    /// Only the attempt-owned request may be edited. A successful retry's
    /// binding-specific overlay is committed separately by the terminal owner.
    pub fn suppress_compaction(item: &mut Item) -> bool {
        match item {
            Item::Assistant(a) => a
                .replay
                .as_mut()
                .is_some_and(|meta| meta.compaction.take().is_some()),
            Item::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(raw),
            }) => {
                let Some(fallback) = raw.cross_provider_fallback.as_ref() else {
                    return false;
                };
                *item = Item::assistant(fallback.clone());
                true
            }
            _ => false,
        }
    }

    pub(crate) fn materialize_compaction(item: &mut Item) -> bool {
        let Item::Assistant(a) = item else {
            return false;
        };
        let Some(view) = a.replay.as_deref().and_then(|m| m.compaction.as_deref()) else {
            return false;
        };
        let mut raw = view.native.clone();
        raw.cross_provider_fallback = Some(a.content.to_string());
        *item = Item::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(raw),
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConversationRequest, ReplayAffinity};

    fn binding() -> ReplayAffinity {
        ReplayAffinity {
            provider_id: "provider".into(),
            wire: ReplayWire::Responses,
            endpoint_origin: "origin".into(),
            wire_model_id: "test-model".into(),
            account_scope: "scope".into(),
            enc_affinity_pin: "pin".into(),
            responses_framing: "responses".into(),
            thinking_enabled: true,
            replay_affecting_betas: Default::default(),
        }
    }

    fn native_row() -> Item {
        Item::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                id: "compact".into(),
                source_affinity: Some(Box::new(binding())),
                raw: serde_json::json!({"type":"compaction","encrypted_content":"opaque"}),
                cross_provider_fallback: None,
                mint_tag: None,
            }),
        })
    }

    #[test]
    fn remote_compaction_keeps_readable_text_across_reload_corruption_and_foreign_bindings() {
        let source = vec![Item::user("question"), Item::assistant("answer")];
        let fallback = crate::codex_cross_provider_fallback(&source, 4096);
        let mut rows = vec![native_row()];
        HistoryProjector::seal_remote_compaction(&mut rows, &source, 50, fallback.clone()).unwrap();
        rows.push(Item::user("new tail"));
        let saved = serde_json::to_value(&rows).unwrap();
        let load = |value| {
            ConversationRequest::from_items(serde_json::from_value::<Vec<Item>>(value).unwrap())
        };
        let mut exact = load(saved.clone());
        HistoryProjector::project(&mut exact, &binding(), &Default::default());
        assert!(matches!(
            exact.items.first(),
            Some(Item::BackendToolCall(_))
        ));
        assert_eq!(exact.items.len(), 2);
        assert_eq!(exact.items[1].text_content(), "new tail");

        let mut other = binding();
        other.account_scope = "other".into();
        let mut switched = load(saved.clone());
        HistoryProjector::project(&mut switched, &other, &Default::default());
        assert_eq!(switched.items[0].text_content(), fallback);
        assert_eq!(switched.items[1].text_content(), "new tail");
        assert_eq!(switched.items.len(), 2);
        for damage in ["cursor", "blob", "schema"] {
            let mut damaged = saved.clone();
            let sidecar = &mut damaged[0]["replay"]["compaction"];
            assert!(sidecar.is_object());
            match damage {
                "cursor" => sidecar["checkpoint"]["provider_replay_through_entry_id"] = 777.into(),
                "blob" => sidecar["native"]["raw"]["encrypted_content"] = "damaged".into(),
                _ => *sidecar = false.into(),
            }
            let mut request = load(damaged);
            HistoryProjector::project(&mut request, &binding(), &Default::default());
            assert_eq!(request.items[0].text_content(), fallback);
        }
        assert_eq!(serde_json::to_value(&rows).unwrap(), saved);
    }

    #[test]
    fn remote_compaction_refuses_a_header_without_readable_context() {
        let source = vec![Item::system("controls")];
        let fallback = crate::codex_cross_provider_fallback(&source, 4096);
        let mut rows = vec![native_row()];
        assert!(HistoryProjector::seal_remote_compaction(&mut rows, &source, 1, fallback).is_err());
        assert!(matches!(rows.first(), Some(Item::BackendToolCall(_))));
    }
}
