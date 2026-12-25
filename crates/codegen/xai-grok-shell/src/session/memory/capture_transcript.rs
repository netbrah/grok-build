use std::sync::Arc;

use xai_grok_sampling_types::{
    BackendToolKind, ContentPart, ConversationItem, INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
    SyntheticReason, refusal_provenance,
};

/// Hard upper bound on the portable transcript, before request framing.
pub(crate) const BASE_MAX_TRANSCRIPT_BYTES: usize = 512 * 1024;
pub(crate) const BASE_MAX_TRANSCRIPT_ITEMS: usize = 512;

const TOOL_RESULT_TIERS: [usize; 3] = [4 * 1024, 1024, 256];
const TOOL_ARGS_TIERS: [usize; 3] = [2 * 1024, 512, 256];
const KEEP_EDGE_START: usize = 8;
const USER_TEXT_FLOOR_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TranscriptBudget {
    pub max_bytes: usize,
    pub max_items: usize,
}

impl TranscriptBudget {
    /// Preselection only. The caller must still price the complete encoded request.
    pub(crate) fn for_context_window(
        context_window: usize,
        reserved_output_tokens: usize,
        fixed_input_tokens: usize,
        remaining_wire_bytes: usize,
        attempt: u32,
    ) -> Option<Self> {
        let tokens = context_window
            .checked_sub(reserved_output_tokens)?
            .checked_sub(fixed_input_tokens)?;
        let shift = attempt.saturating_sub(1);
        let max_bytes = BASE_MAX_TRANSCRIPT_BYTES
            .min(tokens.saturating_mul(2))
            .min(remaining_wire_bytes)
            .checked_shr(shift)?;
        let max_items = BASE_MAX_TRANSCRIPT_ITEMS.checked_shr(shift)?;
        (max_bytes > 0 && max_items > 0).then_some(Self {
            max_bytes,
            max_items,
        })
    }

    #[cfg(test)]
    pub(crate) fn test_budget(attempt: u32) -> Self {
        Self::for_context_window(1_000_000, 16_384, 1024, usize::MAX, attempt).unwrap()
    }

    fn fits(self, json: &str, items: usize) -> bool {
        json.len() <= self.max_bytes && items <= self.max_items
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CondensationStats {
    pub original_bytes: usize,
    pub original_items: usize,
    pub final_bytes: usize,
    pub final_items: usize,
    pub reasoning_dropped: usize,
    pub images_dropped: usize,
    pub tool_results_trimmed: usize,
    pub tool_args_trimmed: usize,
    pub steps_omitted: usize,
    pub user_text_trimmed: usize,
}

impl CondensationStats {
    pub(crate) fn is_condensed(&self) -> bool {
        self.reasoning_dropped > 0
            || self.images_dropped > 0
            || self.tool_results_trimmed > 0
            || self.tool_args_trimmed > 0
            || self.steps_omitted > 0
            || self.user_text_trimmed > 0
    }

    pub(crate) fn prompt_note(&self) -> Option<String> {
        if !self.is_condensed() {
            return None;
        }
        let mut parts = Vec::new();
        if self.reasoning_dropped > 0 {
            parts.push("model reasoning omitted".to_owned());
        }
        if self.images_dropped > 0 {
            parts.push("images omitted".to_owned());
        }
        if self.tool_results_trimmed > 0 {
            parts.push("tool outputs truncated".to_owned());
        }
        if self.tool_args_trimmed > 0 {
            parts.push("tool arguments truncated".to_owned());
        }
        if self.steps_omitted > 0 {
            parts.push(format!("{} intermediate steps omitted", self.steps_omitted));
        }
        if self.user_text_trimmed > 0 {
            parts.push("user text truncated".to_owned());
        }
        Some(format!(
            "The transcript was condensed to fit the extraction budget ({}). \
             Text between \"[...\" and \"...]\" markers was removed, not written by a participant.",
            parts.join(", ")
        ))
    }
}

#[derive(Debug)]
pub(crate) struct CondensedTranscript {
    pub json: String,
    pub stats: CondensationStats,
}

/// Discard provider-specific and synthetic data before measuring, even for a tiny turn.
/// This is an owned view of durable history. Never normalize the persisted items in place.
fn portable_items(items: &mut Vec<ConversationItem>, stats: &mut CondensationStats) {
    let mut search_calls = std::collections::HashSet::<String>::new();
    items.retain_mut(|item| {
        if refusal_provenance(item).is_some() {
            return false;
        }
        match item {
            ConversationItem::System(_) => return false,
            ConversationItem::User(user) => {
                if !matches!(
                    user.synthetic_reason,
                    SyntheticReason::Human
                        | SyntheticReason::Interjection
                        | SyntheticReason::ParentHumanMessage
                ) {
                    return false;
                }
            }
            ConversationItem::Reasoning(reasoning) => {
                if reasoning.summary.is_empty() {
                    return false;
                }
                reasoning.encrypted_content = None;
                reasoning.mint_tag = None;
                reasoning.source_backend = None;
                reasoning.content = None;
                reasoning.id = None;
                reasoning.status = None;
            }
            ConversationItem::Discovery { item } => {
                if let Some(id) = item.call_id() {
                    search_calls.insert(id.to_owned());
                }
                return false;
            }
            ConversationItem::BackendToolCall(backend) => {
                let BackendToolKind::CodexRawInput(raw) = &mut backend.kind else {
                    return false;
                };
                let Some(text) = raw.cross_provider_fallback.take().filter(|s| !s.is_empty())
                else {
                    return false;
                };
                *item = ConversationItem::assistant(text);
            }
            ConversationItem::Assistant(assistant) => {
                assistant.replay = None;
                assistant.model_fingerprint = None;
                assistant.model_id = None;
                assistant.reasoning_effort = None;
                assistant.tool_calls.retain(|call| {
                    if call.name == INTERACTIONS_CLIENT_TOOL_SEARCH_NAME {
                        search_calls.insert(call.id.to_string());
                        return false;
                    }
                    search_calls.remove(call.id.as_ref());
                    true
                });
                if assistant.content.is_empty() && assistant.tool_calls.is_empty() {
                    return false;
                }
            }
            ConversationItem::ToolResult(result) => {
                if search_calls.contains(&result.tool_call_id) {
                    return false;
                }
            }
        }
        stats.images_dropped += strip_images(item);
        true
    });
}

/// Reduce summary text, tool bodies, the middle of the tool loop, then the user's words.
/// Return an error if even the smallest usable transcript cannot fit the route.
pub(crate) fn condense_turn_transcript(
    mut items: Vec<ConversationItem>,
    budget: TranscriptBudget,
) -> Result<CondensedTranscript, String> {
    let mut stats = CondensationStats::default();
    portable_items(&mut items, &mut stats);
    stats.original_items = items.len();
    let mut json = serialize(&items)?;
    stats.original_bytes = json.len();
    if budget.fits(&json, items.len()) {
        return Ok(finish(json, items.len(), stats));
    }

    let before = items.len();
    items.retain(|item| !matches!(item, ConversationItem::Reasoning(_)));
    stats.reasoning_dropped = before - items.len();
    json = serialize(&items)?;
    if budget.fits(&json, items.len()) {
        return Ok(finish(json, items.len(), stats));
    }

    for (result_cap, args_cap) in TOOL_RESULT_TIERS.into_iter().zip(TOOL_ARGS_TIERS) {
        for item in &mut items {
            match item {
                ConversationItem::ToolResult(result) => {
                    if let Some(trimmed) = trim_middle(&result.content, result_cap) {
                        result.content = Arc::from(trimmed);
                        stats.tool_results_trimmed += 1;
                    }
                }
                ConversationItem::Assistant(assistant) => {
                    for call in &mut assistant.tool_calls {
                        if let Some(trimmed) = trim_middle(&call.arguments, args_cap) {
                            call.arguments = Arc::from(trimmed);
                            stats.tool_args_trimmed += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        json = serialize(&items)?;
        if budget.fits(&json, items.len()) {
            return Ok(finish(json, items.len(), stats));
        }
    }

    let mut keep_edge = KEEP_EDGE_START;
    loop {
        let (reduced, omitted) = omit_middle_steps(&items, keep_edge);
        let reduced_json = serialize(&reduced)?;
        if budget.fits(&reduced_json, reduced.len()) || keep_edge == 1 {
            let final_items = reduced.len();
            items = reduced;
            json = reduced_json;
            stats.steps_omitted = omitted;
            if budget.fits(&json, final_items) {
                return Ok(finish(json, final_items, stats));
            }
            break;
        }
        keep_edge /= 2;
    }

    let user_count = items
        .iter()
        .filter(|item| matches!(item, ConversationItem::User(_)))
        .count()
        .max(1);
    let other_bytes: usize = items
        .iter()
        .filter(|item| !matches!(item, ConversationItem::User(_)))
        .map(|item| serde_json::to_string(item).map(|s| s.len()).unwrap_or(0))
        .sum();
    let mut share = budget
        .max_bytes
        .saturating_sub(other_bytes)
        .checked_div(user_count)
        .unwrap_or(0)
        .max(USER_TEXT_FLOOR_BYTES);
    loop {
        let mut trimmed_any = false;
        for item in &mut items {
            if let ConversationItem::User(user) = item {
                for part in &mut user.content {
                    if let ContentPart::Text { text } = part
                        && let Some(trimmed) = trim_middle(text, share)
                    {
                        *text = Arc::from(trimmed);
                        trimmed_any = true;
                    }
                }
            }
        }
        if trimmed_any {
            stats.user_text_trimmed += 1;
        }
        json = serialize(&items)?;
        if budget.fits(&json, items.len()) || share <= USER_TEXT_FLOOR_BYTES {
            break;
        }
        // JSON escaping and the envelope cost bytes the share did not count.
        share = (share * 9 / 10).max(USER_TEXT_FLOOR_BYTES);
    }
    if !budget.fits(&json, items.len()) {
        return Err("durable transcript exceeds the selected route budget".to_owned());
    }
    Ok(finish(json, items.len(), stats))
}

fn finish(json: String, items: usize, mut stats: CondensationStats) -> CondensedTranscript {
    stats.final_bytes = json.len();
    stats.final_items = items;
    CondensedTranscript { json, stats }
}

fn serialize(items: &[ConversationItem]) -> Result<String, String> {
    serde_json::to_string(items)
        .map_err(|error| format!("durable transcript encoding failed: {error}"))
}

fn strip_images(item: &mut ConversationItem) -> usize {
    let mut dropped = 0;
    let mut replace = |parts: &mut Vec<ContentPart>| {
        for part in parts.iter_mut() {
            if matches!(part, ContentPart::Image { .. }) {
                *part = ContentPart::Text {
                    text: Arc::from("[... image omitted ...]"),
                };
                dropped += 1;
            }
        }
    };
    match item {
        ConversationItem::User(user) => replace(&mut user.content),
        ConversationItem::ToolResult(result) => replace(&mut result.images),
        _ => {}
    }
    dropped
}

fn trim_middle(text: &str, max_bytes: usize) -> Option<String> {
    if text.len() <= max_bytes {
        return None;
    }
    let head_len = max_bytes * 2 / 3;
    let tail_len = max_bytes.saturating_sub(head_len);
    let head_end = floor_char_boundary(text, head_len);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_len)).max(head_end);
    let omitted = tail_start - head_end;
    let marker = format!("\n[... {omitted} bytes omitted ...]\n");
    Some(xai_grok_secrets::redact_secrets_head_tail(
        text, head_len, tail_len, &marker,
    ))
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn omit_middle_steps(
    items: &[ConversationItem],
    keep_edge: usize,
) -> (Vec<ConversationItem>, usize) {
    let step_positions: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !matches!(item, ConversationItem::User(_)))
        .map(|(index, _)| index)
        .collect();
    if step_positions.len() <= keep_edge * 2 {
        return (items.to_vec(), 0);
    }
    let (Some(&first_dropped), Some(&last_dropped)) = (
        step_positions.get(keep_edge),
        step_positions.get(step_positions.len().saturating_sub(keep_edge + 1)),
    ) else {
        return (items.to_vec(), 0);
    };
    let mut reduced = Vec::with_capacity(items.len());
    let mut omitted = 0;
    let mut marker_placed = false;
    for (index, item) in items.iter().enumerate() {
        let is_step = !matches!(item, ConversationItem::User(_));
        if is_step && (first_dropped..=last_dropped).contains(&index) {
            omitted += 1;
            if !marker_placed {
                reduced.push(ConversationItem::assistant(
                    "[... intermediate steps omitted ...]",
                ));
                marker_placed = true;
            }
            continue;
        }
        reduced.push(item.clone());
    }
    if let Some(ConversationItem::Assistant(marker)) = reduced.iter_mut().find(|item| {
        matches!(item, ConversationItem::Assistant(a) if a.content.as_ref() == "[... intermediate steps omitted ...]")
    }) {
        marker.content = Arc::from(format!("[... {omitted} intermediate steps omitted ...]"));
    }
    (reduced, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reasoning(text: String) -> ConversationItem {
        ConversationItem::Reasoning(
            xai_grok_sampling_types::synthesized_reasoning_item(text).into(),
        )
    }

    fn tool_loop(steps: usize, result_bytes: usize) -> Vec<ConversationItem> {
        let mut items = vec![ConversationItem::user("please refactor the workflow modal")];
        for step in 0..steps {
            items.push(reasoning(format!("thinking about step {step}")));
            let mut assistant = ConversationItem::assistant(format!("step {step}"));
            if let ConversationItem::Assistant(a) = &mut assistant {
                a.tool_calls.push(xai_grok_sampling_types::ToolCall {
                    namespace: None,
                    id: Arc::from(format!("call-{step}")),
                    name: "read_file".to_owned(),
                    arguments: Arc::from(format!("{{\"path\":\"src/file{step}.rs\"}}")),
                });
            }
            items.push(assistant);
            items.push(ConversationItem::tool_result(
                format!("call-{step}"),
                "x".repeat(result_bytes),
            ));
        }
        items.push(ConversationItem::assistant(
            "Done: the modal now confirms before deleting.",
        ));
        items
    }

    fn contains_all_users(json: &str, items: &[ConversationItem]) -> bool {
        items.iter().all(|item| match item {
            ConversationItem::User(user) => user.content.iter().all(|part| match part {
                ContentPart::Text { text } => json.contains(text.as_ref()),
                ContentPart::Image { .. } => true,
            }),
            _ => true,
        })
    }

    #[test]
    fn under_budget_turn_is_byte_identical() {
        let items = tool_loop(3, 100);
        let mut portable = items.clone();
        for item in &mut portable {
            if let ConversationItem::Reasoning(reasoning) = item {
                reasoning.id = None;
            }
        }
        let plain = serde_json::to_string(&portable).unwrap();
        let condensed = condense_turn_transcript(items, TranscriptBudget::test_budget(1)).unwrap();
        assert_eq!(condensed.json, plain);
        assert!(!condensed.stats.is_condensed());
        assert!(condensed.stats.prompt_note().is_none());
    }

    #[test]
    fn encrypted_reasoning_is_stripped_even_under_budget() {
        let mut items = tool_loop(2, 100);
        items.insert(
            1,
            ConversationItem::Reasoning(
                xai_grok_sampling_types::rs::ReasoningItem {
                    id: Some("rs_1".to_owned()),
                    summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                        xai_grok_sampling_types::rs::SummaryTextContent {
                            text: "user prefers tabs".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("SEALEDCIPHERTEXT".to_owned()),
                    status: None,
                }
                .into(),
            ),
        );
        let condensed = condense_turn_transcript(items, TranscriptBudget::test_budget(1)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&condensed.json).unwrap();
        let reasoning = parsed.get(1).expect("reasoning item survives");
        assert_eq!(
            Some("reasoning"),
            reasoning
                .pointer("/type")
                .and_then(serde_json::Value::as_str)
        );
        assert_eq!(
            Some("user prefers tabs"),
            reasoning
                .pointer("/summary/0/text")
                .and_then(serde_json::Value::as_str)
        );
        assert!(reasoning.get("encrypted_content").is_none());
        assert!(!condensed.json.contains("SEALEDCIPHERTEXT"));
        // Stripping the blob is not condensation: the model is not told reasoning was omitted.
        assert!(!condensed.stats.is_condensed());
        assert!(condensed.stats.prompt_note().is_none());
    }

    #[test]
    fn capture_scrubs_both_seams_of_tool_results_and_arguments() {
        fn crossing_seams(cap: usize) -> String {
            let head = cap * 2 / 3;
            let tail = cap - head;
            let prefix = " api_key=HeadEdge";
            let suffix = "TailEdge0123456789abcdef ";
            format!(
                "{}{prefix}0123456789abcdef {} Bearer {suffix}{}",
                "a".repeat(head - prefix.len()),
                "m".repeat(12 * 1024),
                "z".repeat(tail - suffix.len()),
            )
        }

        let mut items = tool_loop(1, 0);
        for item in &mut items {
            match item {
                ConversationItem::Assistant(a) if !a.tool_calls.is_empty() => {
                    a.tool_calls[0].arguments = crossing_seams(TOOL_ARGS_TIERS[0]).into();
                }
                ConversationItem::ToolResult(result) => {
                    result.content = crossing_seams(TOOL_RESULT_TIERS[0]).into();
                }
                _ => {}
            }
        }
        let budget = TranscriptBudget {
            max_bytes: 10 * 1024,
            max_items: 10,
        };
        let captured = condense_turn_transcript(items, budget).unwrap();
        assert_eq!(captured.stats.tool_args_trimmed, 1);
        assert_eq!(captured.stats.tool_results_trimmed, 1);
        assert_eq!(captured.json.matches("bytes omitted").count(), 2);
        assert_eq!(captured.json.matches("[REDACTED_SECRET]").count(), 4);
        assert!(!captured.json.contains("HeadEdge"));
        assert!(!captured.json.contains("TailEdge"));
    }

    #[test]
    fn tool_results_trim_head_and_tail_with_marker() {
        let items = tool_loop(60, 20 * 1024);
        let budget = TranscriptBudget::test_budget(1);
        let condensed = condense_turn_transcript(items.clone(), budget).unwrap();
        assert!(condensed.json.len() <= budget.max_bytes);
        assert!(condensed.stats.tool_results_trimmed > 0);
        assert!(condensed.json.contains("bytes omitted"));
        assert!(contains_all_users(&condensed.json, &items));
        assert!(
            condensed
                .json
                .contains("the modal now confirms before deleting")
        );
        assert_eq!(condensed.stats.steps_omitted, 0);
    }

    #[test]
    fn s4_shaped_turn_fits_first_attempt_budget() {
        let mut items = vec![ConversationItem::user("u".repeat(36 * 1024))];
        for step in 0..126 {
            if step % 3 == 0 {
                items.push(reasoning("r".repeat(4700)));
            }
            items.push(ConversationItem::assistant(format!("step {step}")));
            let size = if step % 20 == 0 { 14 * 1024 } else { 1800 };
            items.push(ConversationItem::tool_result(
                format!("c{step}"),
                "t".repeat(size),
            ));
        }
        items.push(ConversationItem::assistant("final summary"));
        let plain = serde_json::to_string(&items).unwrap().len();
        assert!(
            plain > BASE_MAX_TRANSCRIPT_BYTES,
            "fixture must overflow: {plain}"
        );
        let condensed = condense_turn_transcript(items, TranscriptBudget::test_budget(1)).unwrap();
        assert!(condensed.json.len() <= BASE_MAX_TRANSCRIPT_BYTES);
        assert!(condensed.json.contains("final summary"));
        assert!(condensed.stats.reasoning_dropped > 0);
        assert_eq!(condensed.stats.steps_omitted, 0);
    }

    #[test]
    fn thousand_step_turn_keeps_user_and_edges() {
        let items = tool_loop(1000, 3000);
        let budget = TranscriptBudget::test_budget(1);
        let condensed = condense_turn_transcript(items.clone(), budget).unwrap();
        assert!(condensed.json.len() <= budget.max_bytes);
        assert!(condensed.stats.final_items <= budget.max_items);
        assert!(condensed.stats.steps_omitted > 0);
        assert!(condensed.json.contains("intermediate steps omitted"));
        assert!(
            condensed
                .json
                .contains("please refactor the workflow modal")
        );
        assert!(
            condensed
                .json
                .contains("the modal now confirms before deleting")
        );
        assert!(condensed.json.contains("step 0\""));
    }

    #[test]
    fn oversized_user_text_is_trimmed_last() {
        let items = vec![
            ConversationItem::user("p".repeat(900 * 1024)),
            ConversationItem::assistant("short answer"),
        ];
        let budget = TranscriptBudget::test_budget(1);
        let condensed = condense_turn_transcript(items, budget).unwrap();
        assert!(condensed.stats.user_text_trimmed >= 1);
        assert!(condensed.json.len() <= budget.max_bytes);
        assert!(condensed.json.contains("short answer"));
    }

    #[test]
    fn route_budget_reserves_fixed_costs_and_rejects_overflow() {
        let budget = |attempt| {
            TranscriptBudget::for_context_window(32_768, 4096, 1024, 90_000, attempt).unwrap()
        };
        assert_eq!(budget(1).max_bytes, 55_296);
        assert_eq!(budget(2).max_bytes, 27_648);
        assert_eq!(
            TranscriptBudget::for_context_window(32_768, 4096, 1024, 900, 1)
                .unwrap()
                .max_bytes,
            900
        );
        for (window, output, fixed, bytes) in [
            (4096, 4096, 0, 90_000),
            (4096, 4097, 0, 90_000),
            (8192, 4096, usize::MAX, 90_000),
            (8192, 4096, 1, 0),
        ] {
            assert!(
                TranscriptBudget::for_context_window(window, output, fixed, bytes, 1).is_none()
            );
        }
        let tiny = TranscriptBudget::for_context_window(8192, 4096, 4095, 500, 1).unwrap();
        assert!(condense_turn_transcript(vec![ConversationItem::user("x")], tiny).is_err());
    }

    #[test]
    fn capture_uses_a_portable_copy_before_measuring_tiny_and_large_turns() {
        use xai_grok_sampling_types::{
            BackendToolCallItem, CodexRawInputItem, GeminiCodeExecutionItem,
            GeminiInteractionsServerToolItem, RefusalProvenance, ReplayMetadata, gemini,
            interactions, tool_search::ToolSearchItem,
        };
        let backend = |kind| ConversationItem::BackendToolCall(BackendToolCallItem { kind });
        let raw = |raw, text: &str| {
            backend(BackendToolKind::CodexRawInput(CodexRawInputItem {
                id: "private-id".into(),
                source_affinity: None,
                raw,
                mint_tag: Some("private-mint".into()),
                cross_provider_fallback: Some(text.into()),
            }))
        };
        let mut delta = ConversationItem::user("<memory-delta>private-update</memory-delta>");
        if let ConversationItem::User(user) = &mut delta {
            user.synthetic_reason = SyntheticReason::MemoryDelta;
        }
        let mut summary = reasoning("portable summary".into());
        if let ConversationItem::Reasoning(reasoning) = &mut summary {
            reasoning.mint_tag = Some("private-mint".into());
            reasoning.encrypted_content = Some("private-ciphertext".into());
        }
        let mut refused = ConversationItem::assistant("private-refusal");
        if let ConversationItem::Assistant(assistant) = &mut refused {
            let mut replay = ReplayMetadata::default();
            replay.refusal = Some(RefusalProvenance::SyntheticError);
            assistant.replay = Some(Box::new(replay));
        }
        let mut accepted = ConversationItem::assistant("visible answer");
        if let ConversationItem::Assistant(assistant) = &mut accepted {
            let mut replay = ReplayMetadata::default();
            replay.item_ids.insert(0, "private-item".into());
            assistant.replay = Some(Box::new(replay));
        }
        let mut items = vec![
            ConversationItem::user("real <memory-delta>lookalike</memory-delta>"),
            delta,
            summary,
            refused,
            raw(
                serde_json::json!({"encrypted_content":"private-blob"}),
                "portable fallback",
            ),
            raw(serde_json::json!({"type":"refusal"}), "private-refusal"),
            backend(BackendToolKind::GeminiCodeExecution(
                GeminiCodeExecutionItem {
                    id: "id".into(),
                    model_id: "model".into(),
                    parts: vec![gemini::Part {
                        thought_signature: Some("private-signature".into()),
                        ..Default::default()
                    }],
                },
            )),
            backend(BackendToolKind::GeminiInteractionsServerTool(
                GeminiInteractionsServerToolItem {
                    id: "id".into(),
                    model_id: "model".into(),
                    steps: vec![interactions::Step::CodeExecutionCall {
                        id: None,
                        arguments: serde_json::json!({}),
                        signature: Some("private-step".into()),
                    }],
                },
            )),
            ConversationItem::Discovery {
                item: ToolSearchItem::search_call("disco", "private-query", None),
            },
            ConversationItem::tool_result("disco", "private-result"),
            accepted,
        ];
        let before = serde_json::to_string(&items).unwrap();
        let small =
            condense_turn_transcript(items.clone(), TranscriptBudget::test_budget(1)).unwrap();
        assert!(!small.stats.is_condensed());
        assert_eq!(small.stats.original_bytes, small.json.len());
        for retained in [
            "lookalike",
            "portable summary",
            "portable fallback",
            "visible answer",
        ] {
            assert!(small.json.contains(retained));
        }
        assert!(!small.json.contains("private-"));
        assert_eq!(serde_json::to_string(&items).unwrap(), before);

        items.extend(tool_loop(32, 16 * 1024));
        items.push(ConversationItem::user("é".repeat(40 * 1024)));
        for item in &mut items {
            if let ConversationItem::Assistant(assistant) = item {
                for call in &mut assistant.tool_calls {
                    call.arguments = "a".repeat(4 * 1024).into();
                }
            }
        }
        let before = serde_json::to_string(&items).unwrap();
        let budget = TranscriptBudget {
            max_items: 10,
            max_bytes: 8192,
        };
        let large = condense_turn_transcript(items.clone(), budget).unwrap();
        assert!(large.stats.reasoning_dropped > 0);
        assert!(large.stats.tool_results_trimmed > 32);
        assert!(large.stats.tool_args_trimmed > 32);
        assert!(large.stats.steps_omitted > 0);
        assert!(large.stats.user_text_trimmed > 0);
        assert!(large.json.len() <= budget.max_bytes);
        assert!(!large.json.contains("private-"));
        assert_eq!(serde_json::to_string(&items).unwrap(), before);
    }

    #[test]
    fn trim_middle_respects_char_boundaries() {
        let text = "é".repeat(1000);
        let trimmed = trim_middle(&text, 100).unwrap();
        assert!(trimmed.contains("bytes omitted"));
        assert!(trimmed.starts_with('é') && trimmed.ends_with('é'));
        assert!(trim_middle("short", 100).is_none());
    }
}
