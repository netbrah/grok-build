//! Pre-send refusal for a tool-search history that must not leave the client.
//!
//! A trip is a defect. This function does not drop, rewrite, or repair items.

use super::{ConversationItem, ConversationRequest, ConversationToolChoice, SyntheticReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalBlock {
    ServerMintedAnswer,
    OrphanOutput,
    DuplicateOutput,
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
/// from the in-flight stream (ruling B3 on #36). Such a `server_tool_use`
/// counts as answered for the unanswered-call check: the API accepts a
/// server_tool_use with no result next to client tool_use blocks, and the
/// server result arrives in the next response (platform docs,
/// agents-and-tools/tool-use/server-tools.md, "mixing server and client
/// tools"). A server_tool_use outside `live_pending` with no result is still
/// `UnansweredCall`.
pub fn local_tool_search_guard_with_live_pending(
    request: &ConversationRequest,
    xai_endpoint: bool,
    live_pending: &[String],
) -> Result<(), LocalBlock> {
    if xai_endpoint {
        for tool in &request.tools {
            let declared = serde_json::to_string(tool).unwrap_or_default();
            if declared.contains("\"execution\":\"client\"")
                || declared.contains("\"execution\": \"client\"")
            {
                return Err(LocalBlock::ClientExecutionOnXai);
            }
        }
    }
    if let Some(ConversationToolChoice::Function(name)) = &request.tool_choice {
        if !request.tools.iter().any(|tool| tool.name == *name) {
            return Err(LocalBlock::ForcedMissingTool);
        }
    }

    let mut calls: Vec<String> = Vec::new();
    let mut server_calls: Vec<String> = Vec::new();
    let mut outputs: Vec<String> = Vec::new();
    for item in &request.items {
        if let ConversationItem::User(user) = item {
            if user.synthetic_reason == SyntheticReason::CompactionMeta {
                continue;
            }
        }
        match item {
            ConversationItem::Assistant(message) => {
                for call in &message.tool_calls {
                    if !request.tools.iter().any(|tool| tool.name == call.name) {
                        return Err(LocalBlock::DanglingTool);
                    }
                    calls.push(call.id.to_string());
                }
            }
            ConversationItem::ToolResult(result) => {
                let id = result.tool_call_id.as_str();
                if id.is_empty() || id.starts_with("srvtoolu_") {
                    return Err(LocalBlock::ServerMintedAnswer);
                }
                if !calls.iter().any(|call| call == id) {
                    return Err(LocalBlock::OrphanOutput);
                }
                if outputs.iter().any(|output| output == id) {
                    return Err(LocalBlock::DuplicateOutput);
                }
                outputs.push(id.to_string());
            }
            ConversationItem::Discovery { item } => {
                use super::tool_search::ToolSearchKind;
                let id = item.call_id().unwrap_or("").to_string();
                match item.kind() {
                    ToolSearchKind::ServerToolUse => {
                        if id.is_empty() {
                            return Err(LocalBlock::OrphanOutput);
                        }
                        server_calls.push(id.clone());
                        calls.push(id);
                    }
                    ToolSearchKind::ToolSearchToolResult => {
                        if id.is_empty() || !calls.iter().any(|call| call == &id) {
                            return Err(LocalBlock::OrphanOutput);
                        }
                        if outputs.iter().any(|output| output == &id) {
                            return Err(LocalBlock::DuplicateOutput);
                        }
                        outputs.push(id);
                    }
                    ToolSearchKind::Call => {
                        if !id.is_empty() {
                            calls.push(id);
                        }
                    }
                    ToolSearchKind::Output => {
                        if id.is_empty() || !calls.iter().any(|call| call == &id) {
                            return Err(LocalBlock::OutputBeforeCall);
                        }
                        if outputs.iter().any(|output| output == &id) {
                            return Err(LocalBlock::DuplicateOutput);
                        }
                        outputs.push(id);
                    }
                }
            }
            _ => {}
        }
    }
    if calls.iter().any(|call| {
        !outputs.iter().any(|output| output == call)
            && !(server_calls.contains(call) && live_pending.contains(call))
    }) {
        return Err(LocalBlock::UnansweredCall);
    }
    Ok(())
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
                name: "alpha__lookup".into(),
                description: None,
                parameters: serde_json::json!({"type": "object"}),
                exposure: Default::default(),
            }],
            ..Default::default()
        }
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

    /// B3 negative control: the same shape with a stale server search (not
    /// live, no result) is still refused, with or without other live ids.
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
