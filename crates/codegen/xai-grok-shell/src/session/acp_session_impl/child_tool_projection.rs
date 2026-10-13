use xai_grok_sampling_types::ToolSpec;
use xai_grok_tools::implementations::grok_build::{
    SEND_SUBAGENT_MESSAGE_TOOL_NAME, V2_COLLABORATION_TOOL_NAMES,
};
use xai_grok_tools::types::tool::ToolKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildToolProjection {
    Rebuilt,
    VerbatimMirror,
}

pub(super) fn child_safe_tool_specs(
    specs: Vec<ToolSpec>,
    projection: ChildToolProjection,
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    // Rebuilt and VerbatimMirror children both drop the v1 root-only active-message tool,
    // which only the root session may use.
    // The filter matches by kind so a renamed tool is still caught, and by canonical name when the child bridge no longer registers the tool.
    // The five v2 collaboration tools ride the same ActiveAgentMessage kind on purpose
    // (the WT has no dedicated agent-collaboration kind) and are exempt: v2 siblings
    // message each other through the mailbox, so children keep them (their wire names
    // are pinned by the v2 protocol, so the name exemption is stable).
    // VerbatimMirror leaves every other field of the parent's ToolSpecs unchanged so the child's request still hits the parent's radix cache.
    match projection {
        ChildToolProjection::Rebuilt | ChildToolProjection::VerbatimMirror => specs
            .into_iter()
            .filter(|spec| {
                let v2_collaboration = V2_COLLABORATION_TOOL_NAMES.contains(&spec.name.as_str());
                (kind_for_name(&spec.name) != Some(ToolKind::ActiveAgentMessage)
                    || v2_collaboration)
                    && spec.name != SEND_SUBAGENT_MESSAGE_TOOL_NAME
            })
            .collect(),
    }
}

#[cfg(feature = "apex-deploy")]
pub(super) fn apex_fork_tool_snapshot(
    specs: Vec<ToolSpec>,
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    // Capture non-MCP parent schemas verbatim while the parent bridge still knows
    // gateway aliases. The child restores gateways from its own filtered bridge.
    specs
        .into_iter()
        .filter(|tool| {
            !matches!(
                kind_for_name(&tool.name),
                Some(ToolKind::SearchTool | ToolKind::UseTool)
            ) && !matches!(tool.name.as_str(), "search_tool" | "use_tool")
        })
        .collect()
}

#[cfg(feature = "apex-deploy")]
pub(super) fn restore_apex_mcp_gateway_specs(
    mut specs: Vec<ToolSpec>,
    available: &[ToolSpec],
    kind_for_name: impl Fn(&str) -> Option<ToolKind>,
) -> Vec<ToolSpec> {
    let is_gateway = |name: &str| {
        matches!(
            kind_for_name(name),
            Some(ToolKind::SearchTool | ToolKind::UseTool)
        ) || matches!(name, "search_tool" | "use_tool")
    };
    // A copied parent schema must not bypass the child's explicit gateway filters.
    // Keep every other inherited spec unchanged for the verbatim fork contract.
    specs.retain(|spec| {
        !is_gateway(&spec.name) || available.iter().any(|tool| tool.name == spec.name)
    });
    for gateway in available.iter().filter(|tool| is_gateway(&tool.name)) {
        if !specs.iter().any(|tool| tool.name == gateway.name) {
            specs.push(gateway.clone());
        }
    }
    specs
}

#[cfg(test)]
#[path = "child_tool_projection_tests.rs"]
mod tests;
