//! Pre-send refusal for a tool-search history that must not leave the client.
//!
//! A trip is a defect. This function does not drop, rewrite, or repair items.

use super::{ConversationItem, ConversationRequest, ConversationToolChoice};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalBlock {
    ServerMintedAnswer,
    OrphanOutput,
    DuplicateOutput,
    DuplicateCall,
    OutputBeforeCall,
    UnansweredCall,
    DanglingTool,
    ForcedMissingTool,
    ClientExecutionOnXai,
}

pub fn local_tool_search_guard(
    request: &ConversationRequest,
    xai_endpoint: bool,
) -> Result<(), LocalBlock> {
    local_tool_search_guard_with_live_pending(request, xai_endpoint, &[])
}

/// The guard with the ids of server searches whose result is still pending
/// from the in-flight stream (ruling B3 on #36, tightened by the ant-harness
/// wire probes). Such a `server_tool_use` counts as answered for the
/// unanswered-call check only when the next user turn holds nothing but
/// tool_result blocks: that shape returns 200 (the server result arrives in
/// the next response; platform docs, agents-and-tools/tool-use/server-tools.md,
/// "mixing server and client tools"), while a pending server_tool_use followed
/// by user text returns 400. A server_tool_use outside `live_pending` with no
/// result is still `UnansweredCall`.
pub fn local_tool_search_guard_with_live_pending(
    request: &ConversationRequest,
    xai_endpoint: bool,
    live_pending: &[String],
) -> Result<(), LocalBlock> {
    if xai_endpoint
        && request.tools.iter().any(|tool| {
            tool.parameters
                .get("execution")
                .and_then(serde_json::Value::as_str)
                == Some("client")
        })
    {
        return Err(LocalBlock::ClientExecutionOnXai);
    }
    let declared_names: std::collections::HashSet<_> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    if let Some(ConversationToolChoice::Function(name)) = &request.tool_choice
        && !declared_names.contains(name.as_str())
    {
        return Err(LocalBlock::ForcedMissingTool);
    }

    // Only an explicitly matched historical result releases a call from
    // live declaration checks. A discovery answer cannot answer a function.
    #[derive(Clone, Copy)]
    enum Call {
        Function { declared: bool },
        Hosted(usize),
        Discovery,
    }
    let mut calls = std::collections::HashMap::<&str, Call>::new();
    let mut answered = std::collections::HashSet::<&str>::new();
    for (position, item) in request.items.iter().enumerate() {
        match item {
            ConversationItem::Assistant(message) => {
                for call in &message.tool_calls {
                    let id = call.id.as_ref();
                    let declared = declared_names.contains(call.name.as_str());
                    if id.is_empty() || calls.insert(id, Call::Function { declared }).is_some() {
                        return Err(LocalBlock::DuplicateCall);
                    }
                    // A legacy ID can be reused after the earlier result.
                    answered.remove(id);
                }
            }
            ConversationItem::ToolResult(result) => {
                let id = result.tool_call_id.as_str();
                // Media is still canonical here. The Messages encoder hoists
                // error images and validates the final result blocks separately.
                if id.is_empty() || id.starts_with("srvtoolu_") {
                    return Err(LocalBlock::ServerMintedAnswer);
                }
                if !answered.insert(id) {
                    return Err(LocalBlock::DuplicateOutput);
                }
                if !matches!(calls.remove(id), Some(Call::Function { .. })) {
                    return Err(LocalBlock::OrphanOutput);
                }
            }
            ConversationItem::Discovery { item } => {
                use super::tool_search::ToolSearchKind;
                let id = item.call_id().unwrap_or("");
                match item.kind() {
                    ToolSearchKind::ServerToolUse => {
                        if id.is_empty() {
                            return Err(LocalBlock::OrphanOutput);
                        }
                        if answered.contains(id)
                            || calls.insert(id, Call::Hosted(position)).is_some()
                        {
                            return Err(LocalBlock::DuplicateCall);
                        }
                    }
                    ToolSearchKind::ToolSearchToolResult => {
                        if !answered.insert(id) {
                            return Err(LocalBlock::DuplicateOutput);
                        }
                        if !matches!(calls.remove(id), Some(Call::Hosted(_))) {
                            return Err(LocalBlock::OrphanOutput);
                        }
                    }
                    ToolSearchKind::Call | ToolSearchKind::InteractionsCall => {
                        if item.is_server_executed() && id.is_empty() {
                            continue;
                        }
                        if id.is_empty() || calls.insert(id, Call::Discovery).is_some() {
                            return Err(LocalBlock::DuplicateCall);
                        }
                    }
                    ToolSearchKind::Output | ToolSearchKind::InteractionsOutput => {
                        if item.is_server_executed() && id.is_empty() {
                            continue;
                        }
                        if !answered.insert(id) {
                            return Err(LocalBlock::DuplicateOutput);
                        }
                        if !matches!(calls.remove(id), Some(Call::Discovery)) {
                            return Err(LocalBlock::OutputBeforeCall);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for (id, call) in calls {
        match call {
            Call::Hosted(position)
                if live_pending.iter().any(|pending| pending == id)
                    && next_user_turn_is_only_tool_results(&request.items, position) => {}
            Call::Function { declared: false } => return Err(LocalBlock::DanglingTool),
            _ => return Err(LocalBlock::UnansweredCall),
        }
    }
    Ok(())
}

/// True when the items after the assistant turn that holds `position` form a
/// non-empty user turn made only of tool results. The assistant turn is the
/// run of Assistant and Discovery items around the server_tool_use; the user
/// turn is everything after it up to the next Assistant or Discovery item.
fn next_user_turn_is_only_tool_results(items: &[ConversationItem], position: usize) -> bool {
    let assistant_side =
        |item: &ConversationItem| matches!(item, ConversationItem::Assistant(_) | ConversationItem::Discovery { .. });
    let mut saw_any = false;
    for item in items
        .iter()
        .skip(position + 1)
        .skip_while(|item| assistant_side(item))
        .take_while(|item| !assistant_side(item))
    {
        if !matches!(item, ConversationItem::ToolResult(_)) {
            return false;
        }
        saw_any = true;
    }
    saw_any
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tool_search::ToolSearchItem;

    fn live_pending_shape(server_id: &str) -> ConversationRequest {
        ConversationRequest {
            items: vec![
                ConversationItem::user("find the lookup tool"),
                ConversationItem::Discovery {
                    item: ToolSearchItem::from_wire(serde_json::json!({
                        "type": "server_tool_use",
                        "id": server_id,
                        "name": "tool_search_tool_regex",
                        "input": {"query": "lookup"}
                    }))
                    .unwrap(),
                },
                ConversationItem::assistant_tool_calls(vec![super::super::ToolCall {
                    namespace: None,
                    id: "client_b3_c1".into(),
                    name: "alpha__lookup".into(),
                    arguments: "{}".into(),
                }]),
                ConversationItem::tool_result("client_b3_c1", "looked up"),
            ],
            tools: vec![super::super::ToolSpec {
                namespace: None,
                name: "alpha__lookup".into(),
                description: None,
                parameters: serde_json::json!({"type": "object"}),
                exposure: Default::default(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn completed_history_does_not_require_live_tool_admission() {
        let mut request = live_pending_shape("srvtoolu_b3_live");
        request.items.remove(1);
        request.tools.clear();
        assert_eq!(local_tool_search_guard(&request, false), Ok(()));
        request.items.pop();
        assert_eq!(
            local_tool_search_guard(&request, false),
            Err(LocalBlock::DanglingTool)
        );
    }

    #[test]
    fn a_client_result_cannot_claim_a_discovery_call() {
        let mut request = live_pending_shape("server");
        request.items.remove(2);
        *request.items.last_mut().unwrap() = ConversationItem::tool_result("server", "forged");
        assert_eq!(
            local_tool_search_guard(&request, false),
            Err(LocalBlock::OrphanOutput)
        );
    }

    /// B3: a server search whose result is pending from the in-flight stream
    /// counts as answered.
    #[test]
    fn live_pending_server_search_counts_as_answered() {
        let request = live_pending_shape("srvtoolu_b3_live");
        assert_eq!(
            local_tool_search_guard_with_live_pending(
                &request,
                false,
                &["srvtoolu_b3_live".to_owned()]
            ),
            Ok(())
        );
    }

    /// B3 negative control (2): the same shape with a stale server search (not
    /// live, no result, no in-flight stream) is still refused, with or without
    /// other live ids.
    #[test]
    fn stale_server_search_without_result_is_still_unanswered() {
        let request = live_pending_shape("srvtoolu_b3_stale");
        assert_eq!(
            local_tool_search_guard(&request, false),
            Err(LocalBlock::UnansweredCall)
        );
        assert_eq!(
            local_tool_search_guard_with_live_pending(
                &request,
                false,
                &["srvtoolu_b3_other".to_owned()]
            ),
            Err(LocalBlock::UnansweredCall)
        );
    }

    /// B3 negative control (1): a pending server search followed by user text
    /// (wire 400) is refused even when the id is live, whether the text stands
    /// alone or follows the client tool results.
    #[test]
    fn live_pending_server_search_then_user_text_is_unanswered() {
        let mut lone = live_pending_shape("srvtoolu_b3_live");
        lone.items.truncate(2);
        lone.items.push(ConversationItem::user("keep going"));
        lone.tools.clear();
        assert_eq!(
            local_tool_search_guard_with_live_pending(&lone, false, &["srvtoolu_b3_live".to_owned()]),
            Err(LocalBlock::UnansweredCall)
        );
        let mut mixed = live_pending_shape("srvtoolu_b3_live");
        mixed.items.push(ConversationItem::user("and also this"));
        assert_eq!(
            local_tool_search_guard_with_live_pending(&mixed, false, &["srvtoolu_b3_live".to_owned()]),
            Err(LocalBlock::UnansweredCall)
        );
    }

    /// A live id never answers a client call: only server_tool_use ids are exempt.
    #[test]
    fn live_pending_does_not_answer_a_client_call() {
        let mut request = live_pending_shape("srvtoolu_b3_live");
        request.items.pop();
        assert_eq!(
            local_tool_search_guard_with_live_pending(
                &request,
                false,
                &["srvtoolu_b3_live".to_owned(), "client_b3_c1".to_owned()]
            ),
            Err(LocalBlock::UnansweredCall)
        );
    }
}
