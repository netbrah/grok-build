use std::collections::HashMap;
use xai_grok_agent::config::{AgentDefinition, McpInheritance};
use xai_grok_subagent_resolution::config::SubagentRole;
use xai_grok_subagent_resolution::{apply_child_tool_policy, resolve_runtime_config};
use xai_grok_tools::implementations::grok_build::task::types::{
    SubagentCapabilityModeExt, SubagentRuntimeOverrides, prune_orphaned_background_task_tools,
};
use xai_grok_tools::registry::types::ToolConfig;
use xai_grok_tools::types::tool::ToolKind;
use xai_tool_types::SubagentCapabilityMode;

const MODES: [Option<SubagentCapabilityMode>; 5] = [
    None,
    Some(SubagentCapabilityMode::ReadOnly),
    Some(SubagentCapabilityMode::ReadWrite),
    Some(SubagentCapabilityMode::Execute),
    Some(SubagentCapabilityMode::All),
];

fn is_mcp_gateway(tool: &ToolConfig) -> bool {
    matches!(tool.kind, Some(ToolKind::SearchTool | ToolKind::UseTool))
}

#[test]
fn capability_role_and_definition_ceilings_are_preserved() {
    let roles = HashMap::from([(
        "general-purpose".into(),
        SubagentRole {
            default_capability_mode: Some("read-only".into()),
            ..Default::default()
        },
    )]);
    for requested in MODES {
        for ceiling in MODES {
            let mut definition = AgentDefinition::general_purpose();
            definition.capability_mode = ceiling;
            let runtime = resolve_runtime_config(
                "general-purpose",
                &SubagentRuntimeOverrides {
                    capability_mode: requested,
                    ..Default::default()
                },
                &roles,
                &HashMap::new(),
                None,
                &definition,
            );
            assert_eq!(
                runtime.capability_mode,
                Some(SubagentCapabilityMode::ReadOnly)
            );
        }
    }
}

#[test]
fn child_mcp_access_preserves_builtin_policy_in_every_profile_and_mode() {
    for profile in [
        AgentDefinition::general_purpose(),
        AgentDefinition::explore(),
        AgentDefinition::plan(),
    ] {
        for mode in MODES {
            for allow_nested in [false, true] {
                // The pre-existing policy remains the baseline for every non-MCP tool.
                let mut expected = profile.tool_config.clone();
                if let Some(mode) = mode {
                    mode.filter_tool_config(&mut expected);
                }
                if !allow_nested {
                    expected
                        .tools
                        .retain(|tool| tool.kind != Some(ToolKind::Task));
                    prune_orphaned_background_task_tools(&mut expected);
                }
                expected.tools.retain(|tool| {
                    !is_mcp_gateway(tool)
                        && !xai_grok_tools::implementations::grok_build::is_workflow_tool(
                            tool.kind, &tool.id,
                        )
                });
                let mut definition = profile.clone();
                apply_child_tool_policy(&mut definition, mode, allow_nested);
                let actual_builtins: Vec<_> = definition
                    .tool_config
                    .tools
                    .iter()
                    .filter(|tool| !is_mcp_gateway(tool))
                    .map(|tool| &tool.id)
                    .collect();
                let expected_builtins: Vec<_> =
                    expected.tools.iter().map(|tool| &tool.id).collect();
                assert_eq!(
                    actual_builtins, expected_builtins,
                    "{} {mode:?} nested={allow_nested} changed built-ins",
                    definition.name
                );
                assert_eq!(definition.capability_mode, profile.capability_mode);
                assert_eq!(definition.mcp_inheritance, profile.mcp_inheritance);
                for kind in [ToolKind::SearchTool, ToolKind::UseTool] {
                    let count = definition
                        .tool_config
                        .tools
                        .iter()
                        .filter(|tool| tool.kind == Some(kind))
                        .count();
                    if cfg!(feature = "apex-deploy") {
                        assert_eq!(
                            count, 1,
                            "{} {mode:?} nested={allow_nested} lacks {kind:?}",
                            definition.name
                        );
                    } else {
                        let mut original = profile.tool_config.clone();
                        if let Some(mode) = mode {
                            mode.filter_tool_config(&mut original);
                        }
                        assert_eq!(
                            count,
                            original
                                .tools
                                .iter()
                                .filter(|tool| tool.kind == Some(kind))
                                .count()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn curated_child_keeps_explicit_restrictions_and_custom_tools() {
    let mut definition = AgentDefinition::general_purpose();
    definition.tool_config.tools = vec![ToolConfig::from_id("custom:probe")];
    definition.inject_default_tools = false;
    definition.tools = vec!["Read".into()];
    definition.disallowed_tools = vec!["use_tool".into(), "Agent".into()];
    definition.session_tools_allowlist = Some(vec!["read_file".into()]);
    definition.session_tools_denylist = Some(vec!["search_tool".into()]);
    definition.mcp_inheritance = McpInheritance::None;
    definition.capability_mode = Some(SubagentCapabilityMode::Execute);
    let original = definition.clone();
    apply_child_tool_policy(
        &mut definition,
        Some(SubagentCapabilityMode::Execute),
        false,
    );
    assert_eq!(definition.mcp_inheritance, McpInheritance::None);
    assert_eq!(definition.capability_mode, original.capability_mode);
    assert_eq!(definition.tools, original.tools);
    assert_eq!(definition.disallowed_tools, original.disallowed_tools);
    assert_eq!(
        definition.session_tools_allowlist,
        original.session_tools_allowlist
    );
    assert_eq!(
        definition.session_tools_denylist,
        original.session_tools_denylist
    );
    assert!(!definition.inject_default_tools);
    assert!(
        definition
            .tool_config
            .tools
            .iter()
            .any(|tool| tool.id == "custom:probe")
    );
    assert!(!definition.tool_config.tools.iter().any(|tool| matches!(
        tool.kind,
        Some(ToolKind::Execute | ToolKind::Edit | ToolKind::Task | ToolKind::ActiveAgentMessage)
    )));
    if cfg!(feature = "apex-deploy") {
        for kind in [ToolKind::SearchTool, ToolKind::UseTool] {
            assert!(
                definition
                    .tool_config
                    .tools
                    .iter()
                    .any(|tool| tool.kind == Some(kind))
            );
        }
    } else {
        assert_eq!(definition.tool_config.tools.len(), 1);
    }
}
