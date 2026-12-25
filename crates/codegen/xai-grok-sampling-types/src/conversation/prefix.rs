//! Resolve the cacheable fields once from the binding that owns the request.
//! The caller owns the ordered history, tool selection, suffix and tracking IDs.
//! The wire encoder applies the route's replay and beta rules before sending.

use super::{ConversationRequest, HistoryProjector, LengthPolicy, SearchAdmission};
use crate::{ApiBackend, SamplingConfig};

pub(super) mod compaction;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrefixPurpose {
    Main,
    Compact,
    SideCall,
    /// Independent instructions and model. No parent declarations or cache identity.
    Utility,
}

/// Only pass an opaque lineage ID here. Arbitrary request content is never a cache key.
#[must_use]
pub fn lineage_cache_key(root: &str) -> String {
    if !root.is_empty() && root.len() <= 64 && root.bytes().all(|b| b.is_ascii_graphic()) {
        root.to_owned()
    } else {
        blake3::hash(root.as_bytes()).to_hex().to_string()
    }
}

impl HistoryProjector {
    /// Compile the shared portion before producing a wire carrier. A prepared
    /// admission can refer to the pre-strip tool inventory, so keep it together
    /// with the corresponding declarations and identity proof.
    #[must_use]
    pub fn compile_prefix(
        config: &SamplingConfig,
        mut request: ConversationRequest,
        purpose: PrefixPurpose,
    ) -> ConversationRequest {
        request.invalidate_encoded();
        request.prefix_generation = Some(Default::default());
        request.prefix_purpose = Some(purpose);
        request.model = Some(config.model.clone());
        request.reasoning_effort = config.reasoning_effort;
        request.ultra_wire_effort = config.ultra_wire_effort;
        request.max_output_tokens = match (request.max_output_tokens, config.max_completion_tokens)
        {
            (Some(limit), Some(cap)) => Some(limit.min(cap)),
            (limit, cap) => limit.or(cap),
        };
        request.temperature = request.temperature.or(config.temperature);
        request.top_p = config.top_p;
        request.top_k = config.top_k;
        request.stop_sequences.clone_from(&config.stop_sequences);
        request.cache_ttl.clone_from(&config.cache_ttl);
        request.thinking_replay.clone_from(&config.thinking_replay);
        request.responses_dialect = config.responses_dialect;
        if config.api_backend == ApiBackend::Messages
            && crate::request_validation::thinking_active(
                crate::messages_thinking_config(&config.model, request.reasoning_effort).as_ref(),
            )
        {
            request.temperature = None;
            request.top_p = None;
            request.top_k = None;
        }
        request.length_policy = match purpose {
            PrefixPurpose::Main => LengthPolicy::CompleteToolCalls,
            PrefixPurpose::Compact => LengthPolicy::CompletePartial,
            PrefixPurpose::SideCall | PrefixPurpose::Utility => LengthPolicy::Fail,
        };

        if purpose == PrefixPurpose::Utility {
            request.tools.clear();
            request.hosted_tools.clear();
            request.tool_search = Default::default();
            request.tool_search_variants = None;
            request.native_eligible_inputs = None;
            request.search_admission = None;
            request.tool_choice = None;
            request.tool_cache_breakpoint = None;
            request.disable_parallel_tool_use = None;
            request.server_tools = None;
            request.mcp_servers = None;
            request.mcp_toolset_server = None;
            request.prompt_cache_key = None;
            return request;
        }

        crate::file_edit::append_transition_note(&mut request);
        request.search_admission.get_or_insert_with(|| {
            SearchAdmission::for_row(config.supports_search_tool, &request.tools)
        });
        request.tool_search = config.tool_search;
        request
            .tool_search_variants
            .clone_from(&config.tool_search_variants);
        request.disable_parallel_tool_use = config.disable_parallel_tool_use;
        request.tool_cache_breakpoint = config.tool_cache_breakpoint;
        request.server_tools.clone_from(&config.server_tools);
        request.mcp_servers.clone_from(&config.mcp_servers);
        request
            .mcp_toolset_server
            .clone_from(&config.mcp_toolset_server);

        request.prompt_cache_key = config
            .conversation_group_id
            .as_ref()
            .map(AsRef::<str>::as_ref)
            .or(request.x_grok_session_id.as_deref())
            .or(request.x_grok_conv_id.as_deref())
            .filter(|id| !id.is_empty())
            .map(lineage_cache_key);
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConversationItem, ReasoningEffort, ToolCacheBreakpoint, ToolExposure, ToolSpec};
    use serde_json::json;

    fn row() -> SamplingConfig {
        SamplingConfig {
            model: "fixture".into(),
            api_backend: ApiBackend::Messages,
            conversation_group_id: Some("opaque-root".into()),
            temperature: Some(0.3),
            reasoning_effort: Some(ReasoningEffort::High),
            max_completion_tokens: Some(2048),
            cache_ttl: Some("1h".into()),
            tool_cache_breakpoint: Some(ToolCacheBreakpoint::Last),
            disable_parallel_tool_use: Some(true),
            supports_search_tool: true,
            server_tools: Some(vec!["bash_20250124".into(), "mcp_toolset".into()]),
            mcp_servers: Some(vec![crate::messages::McpServerDecl {
                name: "docs".into(),
                url: "https://example.com/mcp".into(),
                authorization_token: None,
                tool_configuration: None,
            }]),
            mcp_toolset_server: Some("docs".into()),
            ..Default::default()
        }
    }

    fn fixture(purpose: PrefixPurpose) -> ConversationRequest {
        let tools = [ToolExposure::Immediate, ToolExposure::Deferred]
            .into_iter()
            .enumerate()
            .map(|(n, exposure)| ToolSpec {
                name: format!("lookup_{n}"),
                description: None,
                parameters: json!({"type":"object","properties":{}}),
                exposure,
                namespace: None,
            })
            .collect();
        ConversationRequest {
            items: vec![
                ConversationItem::system("frozen"),
                ConversationItem::user("query"),
            ],
            tools,
            x_grok_conv_id: Some(format!("{purpose:?}")),
            x_grok_req_id: Some(format!("req-{purpose:?}")),
            ..Default::default()
        }
    }

    #[test]
    fn compiled_prefix_messages_bytes_and_responses_lineage_match_across_purposes() {
        let mut config = row();
        let build = |row: &SamplingConfig, purpose| {
            HistoryProjector::compile_prefix(row, fixture(purpose), purpose)
        };
        let encode = |request: &ConversationRequest| {
            serde_json::to_vec(&crate::build_messages_request(request)).unwrap()
        };
        let main = encode(&build(&config, PrefixPurpose::Main));
        for purpose in [PrefixPurpose::Compact, PrefixPurpose::SideCall] {
            assert_eq!(main, encode(&build(&config, purpose)));
        }
        let wire: serde_json::Value = serde_json::from_slice(&main).unwrap();
        assert_eq!(wire["system"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(wire["tools"][0]["name"], "lookup_0");
        assert_eq!(wire["tools"][1]["cache_control"]["type"], "ephemeral");
        assert!(
            wire["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["type"] == "mcp_toolset")
        );
        assert_eq!(wire["mcp_servers"][0]["name"], "docs");
        assert_eq!(wire["thinking"]["type"], "adaptive");
        assert!(wire.get("temperature").is_none());

        config.api_backend = ApiBackend::Responses;
        let encode = |purpose| {
            let request = build(&config, purpose);
            let wire = crate::rs::CreateResponse::from(&request);
            assert_eq!(wire.prompt_cache_key.as_deref(), Some("opaque-root"));
            serde_json::to_vec(&wire).unwrap()
        };
        let main = encode(PrefixPurpose::Main);
        assert_eq!(main, encode(PrefixPurpose::Compact));
        assert_eq!(main, encode(PrefixPurpose::SideCall));
    }

    #[test]
    fn utility_is_tool_free_and_lineage_key_is_bounded() {
        let request = HistoryProjector::compile_prefix(
            &row(),
            fixture(PrefixPurpose::Utility),
            PrefixPurpose::Utility,
        );
        let wire = serde_json::to_value(crate::build_messages_request(&request)).unwrap();
        assert!(wire.get("tools").is_none());
        assert!(wire.get("mcp_servers").is_none());
        assert!(request.prompt_cache_key.is_none());
        let root = "a".repeat(64);
        assert_eq!(lineage_cache_key(&root), root);
        let long = format!("{root}b");
        let key = lineage_cache_key(&long);
        assert_eq!(key.len(), 64);
        assert!(key.is_ascii());
        assert_eq!(key, lineage_cache_key(&long));
        assert_ne!(key, lineage_cache_key(&format!("{root}c")));
        assert!(lineage_cache_key("é").is_ascii());
    }
}
