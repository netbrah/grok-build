use super::*;
use xai_grok_sampling_types::ToolExposure;
use xai_grok_tools::implementations::grok_build::SEND_SUBAGENT_MESSAGE_TOOL_NAME;

fn tool(name: &str, description: Option<&str>, parameters: serde_json::Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.map(str::to_owned),
        parameters,
        exposure: ToolExposure::default(),
        namespace: None,
    }
}

fn specs() -> Vec<ToolSpec> {
    vec![
        tool(
            "read_file",
            Some("read"),
            serde_json::json!({"type": "object"}),
        ),
        tool(
            "relay_to_subagent",
            Some("renamed message"),
            serde_json::json!({"required": ["text"]}),
        ),
        tool(
            "grep",
            None,
            serde_json::json!({"type": "object", "required": ["pattern"]}),
        ),
    ]
}

/// The child bridge as the projection sees it: anything it does not register (parent-only tools) is unknown.
fn kind_for_name(name: &str) -> Option<ToolKind> {
    match name {
        "read_file" => Some(ToolKind::Read),
        "grep" => Some(ToolKind::Search),
        "relay_to_subagent" => Some(ToolKind::ActiveAgentMessage),
        _ => None,
    }
}

#[test]
fn rebuilt_projection_removes_renamed_active_message_tool() {
    let projected = child_safe_tool_specs(
        specs(),
        ChildToolProjection::Rebuilt,
        ChildMessagingGrant::Ungranted,
        kind_for_name,
    );

    let [read, grep] = projected.as_slice() else {
        panic!("expected two projected tools: {projected:?}");
    };
    assert_eq!(read.name, "read_file");
    assert_eq!(read.description.as_deref(), Some("read"));
    assert_eq!(grep.name, "grep");
    assert_eq!(
        grep.parameters,
        serde_json::json!({"type": "object", "required": ["pattern"]})
    );
}

#[test]
fn granted_projection_keeps_only_child_resolvable_tools() {
    let parent = specs();
    let projected = child_safe_tool_specs(
        parent,
        ChildToolProjection::VerbatimMirror,
        ChildMessagingGrant::Granted,
        kind_for_name,
    );
    assert_eq!(
        projected
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read_file", "relay_to_subagent", "grep"]
    );
}

#[test]
fn verbatim_mirror_projection_strips_root_only_keeps_ordinary_byte_identical() {
    // Ordinary tools pass through unchanged, so the child's specs serialize to the parent's exact bytes and the radix cache stays aligned
    // The active-message tool exists only at the root, so even the mirror drops it: by kind when renamed, as unresolvable when the child never registered it
    let parent = vec![
        tool(
            "read_file",
            Some("read"),
            serde_json::json!({"type": "object"}),
        ),
        tool(
            "relay_to_subagent",
            Some("renamed message"),
            serde_json::json!({"required": ["text"]}),
        ),
        tool(
            SEND_SUBAGENT_MESSAGE_TOOL_NAME,
            Some("canonical message"),
            serde_json::json!({"required": ["subagent_id", "message"]}),
        ),
        tool(
            "grep",
            None,
            serde_json::json!({"type": "object", "required": ["pattern"]}),
        ),
    ];

    let projected = child_safe_tool_specs(
        parent.clone(),
        ChildToolProjection::VerbatimMirror,
        ChildMessagingGrant::Ungranted,
        kind_for_name,
    );
    let [first, _, _, last] = parent.as_slice() else {
        panic!("expected four parent tools: {parent:?}");
    };
    let expected = vec![first.clone(), last.clone()];

    assert_eq!(
        projected
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read_file", "grep"]
    );
    assert_eq!(
        serde_json::to_vec(&projected).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
}

#[test]
fn v2_collaboration_tools_survive_child_projection() {
    // Quarantine contract: all native v2 team-coordination tools use `ToolKind::TeamCoordination`
    // and are NEVER unconditionally whitelisted on the child wire. They are stripped when
    // ungranted (or when only v1 `ActiveAgentMessage` is granted) and survive ONLY when
    // `TeamCoordination` is explicitly granted.
    let parent = vec![
        tool(
            "read_file",
            Some("read"),
            serde_json::json!({"type": "object"}),
        ),
        tool(
            "spawn_agent",
            Some("v2 spawn"),
            serde_json::json!({"required": ["task_name", "message"]}),
        ),
        tool(
            "send_message",
            Some("v2 message"),
            serde_json::json!({"required": ["target", "message"]}),
        ),
        tool(
            "followup_task",
            Some("v2 work"),
            serde_json::json!({"required": ["target", "message"]}),
        ),
        tool(
            "list_agents",
            Some("v2 list"),
            serde_json::json!({"type": "object"}),
        ),
        tool(
            "wait_agent",
            Some("v2 wait"),
            serde_json::json!({"type": "object"}),
        ),
        tool(
            "interrupt_agent",
            Some("v2 interrupt"),
            serde_json::json!({"required": ["target"]}),
        ),
        tool(
            "relay_to_subagent",
            Some("renamed v1"),
            serde_json::json!({"required": ["text"]}),
        ),
        tool(
            SEND_SUBAGENT_MESSAGE_TOOL_NAME,
            Some("canonical v1"),
            serde_json::json!({"required": ["subagent_id", "message"]}),
        ),
        tool(
            "grep",
            None,
            serde_json::json!({"type": "object", "required": ["pattern"]}),
        ),
    ];
    let v2_kind_for_name = |name: &str| {
        const V2: &[&str] = &[
            "spawn_agent",
            "send_message",
            "followup_task",
            "list_agents",
            "wait_agent",
            "interrupt_agent",
        ];
        if V2.contains(&name) {
            Some(ToolKind::TeamCoordination)
        } else if name == "relay_to_subagent" || name == SEND_SUBAGENT_MESSAGE_TOOL_NAME {
            Some(ToolKind::ActiveAgentMessage)
        } else {
            kind_for_name(name)
        }
    };

    for projection in [
        ChildToolProjection::Rebuilt,
        ChildToolProjection::VerbatimMirror,
    ] {
        // Ungranted: BOTH v2 TeamCoordination tools and v1 ActiveAgentMessage tools are stripped.
        let ungranted = child_safe_tool_specs(
            parent.clone(),
            projection,
            ChildMessagingGrant::Ungranted,
            v2_kind_for_name,
        );
        assert_eq!(
            ungranted
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["read_file", "grep"],
            "projection {projection:?} with Ungranted must strip all v2 TeamCoordination and v1 ActiveAgentMessage tools"
        );

        // v1 ActiveAgentMessage grant alone must NOT leak v2 TeamCoordination tools.
        let v1_only = child_safe_tool_specs(
            parent.clone(),
            projection,
            ChildMessagingGrant::Granted,
            v2_kind_for_name,
        );
        assert_eq!(
            v1_only
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "read_file",
                "relay_to_subagent",
                SEND_SUBAGENT_MESSAGE_TOOL_NAME,
                "grep",
            ],
            "projection {projection:?} with v1 Granted must not leak v2 TeamCoordination tools"
        );

        // Explicit TeamCoordination grant retains v2 tools while still stripping v1 ActiveAgentMessage.
        let v2_only = child_safe_tool_specs(
            parent.clone(),
            projection,
            ChildMessagingGrant::TeamCoordination,
            v2_kind_for_name,
        );
        assert_eq!(
            v2_only
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "read_file",
                "spawn_agent",
                "send_message",
                "followup_task",
                "list_agents",
                "wait_agent",
                "interrupt_agent",
                "grep",
            ],
            "projection {projection:?} with TeamCoordination grant keeps v2 tools and strips v1 ActiveAgentMessage"
        );
    }
}

#[test]
fn verbatim_mirror_drops_parent_only_tools_the_child_cannot_resolve() {
    // Plan mode and ask-user exist only in the parent's bridge; the mirror must not advertise tools the child cannot run
    let parent = vec![
        tool("read_file", Some("read"), serde_json::json!({})),
        tool("enter_plan_mode", Some("plan"), serde_json::json!({})),
        tool("exit_plan_mode", Some("plan"), serde_json::json!({})),
        tool("ask_user_question", Some("ask"), serde_json::json!({})),
        tool("grep", None, serde_json::json!({})),
    ];

    let projected = child_safe_tool_specs(
        parent.clone(),
        ChildToolProjection::VerbatimMirror,
        ChildMessagingGrant::Ungranted,
        kind_for_name,
    );

    assert_eq!(
        projected
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read_file", "grep"]
    );
    assert_eq!(
        serde_json::to_vec(&projected).unwrap(),
        serde_json::to_vec(&[
            parent.first().expect("parent tool 0").clone(),
            parent.get(4).expect("parent tool 4").clone(),
        ])
        .unwrap()
    );
}

#[test]
fn ask_user_tool_kind_is_always_stripped_even_when_renamed() {
    let parent = vec![
        tool("read_file", Some("read"), serde_json::json!({})),
        tool("prompt_human", Some("renamed ask_user"), serde_json::json!({})),
        tool("grep", None, serde_json::json!({})),
    ];
    let resolve_kind = |name: &str| match name {
        "prompt_human" => Some(ToolKind::AskUser),
        other => kind_for_name(other),
    };
    for projection in [
        ChildToolProjection::Rebuilt,
        ChildToolProjection::VerbatimMirror,
    ] {
        for grant in [
            ChildMessagingGrant::Ungranted,
            ChildMessagingGrant::Granted,
            ChildMessagingGrant::TeamCoordination,
            ChildMessagingGrant::Both,
        ] {
            let projected = child_safe_tool_specs(parent.clone(), projection, grant, resolve_kind);
            assert_eq!(
                projected
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["read_file", "grep"],
                "ToolKind::AskUser must never leak across child projection ({projection:?}, {grant:?})"
            );
        }
    }
}
