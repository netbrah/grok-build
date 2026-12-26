//! One-based coordinates are local to one immutable branch. Provider IDs can be reused.
use std::collections::{BTreeMap, VecDeque};
use xai_grok_sampling_types::{ConversationItem as Item, HistoryProjector, ReplayPlan};
use xai_grok_session_kernel::compaction::{
    self, CompactionError, ShakeOverlayCommitted, carry_cut, validate_cut,
};

#[derive(Debug)]
pub(super) struct Branch {
    pub ids: Vec<u64>,
    pub pairs: Vec<(u64, u64)>,
    completed: Vec<(usize, usize, usize)>,
}

impl Branch {
    pub(super) fn capture(items: &[Item], base: u64) -> Result<Self, CompactionError> {
        let mut pending = BTreeMap::new();
        let mut searches = BTreeMap::new();
        let mut hosted = VecDeque::new();
        let mut completed = Vec::new();
        let mut pairs = Vec::new();
        let mut ids = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let position = index as u64 + 1;
            ids.push(
                base.checked_add(position)
                    .ok_or(CompactionError::InvalidCursor)?,
            );
            match item {
                Item::Assistant(a) => {
                    for (ordinal, call) in a.tool_calls.iter().enumerate() {
                        if pending.insert(call.id.as_ref(), (index, ordinal)).is_some() {
                            return Err(CompactionError::InvalidPair);
                        }
                    }
                }
                Item::ToolResult(r) => {
                    if let Some((owner, ordinal)) = pending.remove(r.tool_call_id.as_str()) {
                        pairs.push((owner as u64 + 1, position));
                        if r.repair.is_none() {
                            completed.push((owner, ordinal, index));
                        }
                    }
                }
                Item::Discovery { item } => {
                    use xai_grok_sampling_types::tool_search::ToolSearchKind::*;
                    // Server-executed searches can omit the join key. Their
                    // generated item IDs are distinct. Pair in protocol order.
                    if item.call_id().is_none() && item.is_server_executed() {
                        match item.kind() {
                            Call => hosted.push_back(position),
                            Output => {
                                if let Some(call) = hosted.pop_front() {
                                    pairs.push((call, position));
                                }
                            }
                            _ => {}
                        }
                    } else if let Some(id) = item.call_id().or_else(|| item.id()) {
                        match item.kind() {
                            Call | ServerToolUse | InteractionsCall => {
                                if searches.insert(id, position).is_some() {
                                    return Err(CompactionError::InvalidPair);
                                }
                            }
                            Output | ToolSearchToolResult | InteractionsOutput => {
                                if let Some(call) = searches.remove(id) {
                                    pairs.push((call, position));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            return Err(CompactionError::InvalidPair);
        }
        let len = ids.len() as u64;
        // Preserve an empty snapshot for the common operation's explicit
        // empty-history diagnostic. It has no legal checkpoint cursor.
        if len != 0 {
            validate_cut(len, len, &pairs)?;
        }
        Ok(Self {
            ids,
            pairs,
            completed,
        })
    }

    pub(super) fn split(&self, items: &[Item]) -> Result<usize, CompactionError> {
        let weighted = crate::session::two_pass::split_conversation_for_two_pass(
            items,
            crate::session::two_pass::TWO_PASS_DEFAULT_SPLIT_FRACTION,
        );
        let len = self.ids.len() as u64;
        let mut cut = carry_cut(len, weighted.split_idx.max(1) as u64, &self.pairs)?;
        if cut == len {
            // Keep a complete final exchange for the recent pass, including
            // unsorted overlapping pairs ending at the last position.
            cut = (1..len)
                .rev()
                .find(|&n| validate_cut(len, n, &self.pairs).is_ok())
                .ok_or(CompactionError::SplitPair)?;
        }
        validate_cut(len, cut, &self.pairs)?;
        Ok(cut as usize)
    }

    pub(super) fn reduce(
        &self,
        source: &[Item],
        protected: &[Item],
    ) -> Result<Option<(ShakeOverlayCommitted, Vec<Item>)>, CompactionError> {
        let active = source
            .iter()
            .rposition(|item| matches!(item, Item::User(u) if u.synthetic_reason.is_human()))
            .unwrap_or(0);
        let tail = active.min(source.len().saturating_sub(6));
        let protected_ids: std::collections::BTreeSet<_> = protected
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult(r) => Some(r.tool_call_id.as_str()),
                _ => None,
            })
            .collect();
        let mut items = source.to_vec();
        let mut selected = None;
        for &(owner, ordinal, index) in &self.completed {
            let Some(Item::ToolResult(r)) = source.get(index) else {
                continue;
            };
            if index >= tail
                || r.content.len() < 1024
                || r.content.contains("<persisted-output")
                || protected_ids.contains(r.tool_call_id.as_str())
                || !r.images.is_empty()
            {
                continue;
            }
            let Some(Item::Assistant(a)) = items.get_mut(owner) else {
                continue;
            };
            if a.replay
                .get_or_insert_with(Default::default)
                .shaken_results
                .insert(ordinal)
            {
                selected = self.ids.get(index).copied();
            }
        }
        let Some(id) = selected else { return Ok(None) };
        let overlay = compaction::shake(ReplayPlan::capture(source).watermark(), id)?;
        HistoryProjector::prefix_rewritten(&mut items, overlay.prefix_binding);
        Ok(Some((overlay, items)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xai_grok_sampling_types::ToolCall;

    fn call(id: &str) -> ToolCall {
        serde_json::from_value(serde_json::json!({"id":id,"name":"read","arguments":"{}"})).unwrap()
    }

    #[test]
    fn overlapping_hosted_searches_move_a_proposed_cut_but_never_a_receipt() {
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
        let discovery = |raw| Item::Discovery {
            item: ToolSearchItem::from_wire(raw).unwrap(),
        };
        let search = discovery(serde_json::json!({
            "type":"tool_search_call", "execution":"server", "call_id":null,
            "arguments":{"query":"files"}, "status":"completed"
        }));
        let answer = discovery(serde_json::json!({
            "type":"tool_search_output", "execution":"server", "call_id":null,
            "tools":[], "status":"completed"
        }));
        let source = [
            Item::user("find"),
            search.clone(),
            search,
            answer.clone(),
            answer,
            Item::user("tail"),
        ];
        let branch = Branch::capture(&source, 17).unwrap();
        assert_eq!(branch.pairs, [(2, 4), (3, 5)]);
        assert_eq!(carry_cut(6, 2, &branch.pairs), Ok(5));
        assert_eq!(
            validate_cut(6, 4, &branch.pairs),
            Err(CompactionError::SplitPair)
        );
    }

    #[test]
    fn shake_honors_ordinals_and_never_edits_the_source() {
        let mut assistant = Item::assistant("read");
        if let Item::Assistant(a) = &mut assistant {
            a.tool_calls = vec![call("one"), call("two")];
        }
        let mut source = vec![
            Item::system("sys"),
            Item::user("old"),
            assistant,
            Item::tool_result("two", "x".repeat(2000)),
            Item::tool_result("one", "y".repeat(2000)),
        ];
        source.extend((0..8).map(|i| Item::user(format!("new {i}"))));
        let branch = Branch::capture(&source, 10).unwrap();
        let (overlay, candidate) = branch.reduce(&source, &source[4..5]).unwrap().unwrap();
        assert_eq!(overlay.entry_id, 14);
        assert_eq!(overlay.prefix_binding, 1);
        let mut replayed: Vec<Item> =
            serde_json::from_slice(&serde_json::to_vec(&candidate).unwrap()).unwrap();
        assert_eq!(replayed[3].text_content(), source[3].text_content());
        HistoryProjector::project_shake(&mut replayed);
        assert!(replayed[3].text_content().len() < 100);
        assert_eq!(replayed[4].text_content(), source[4].text_content());
        assert_eq!(ReplayPlan::capture(&replayed).watermark(), 1);
        assert!(Branch::capture(&source[..4], 0).is_err());
        assert!(branch.reduce(&source[..5], &[]).unwrap().is_none());
    }
}
