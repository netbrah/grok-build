use super::*;

// Search-mode change on resume (engineering-lead/search-mode-resume).
//
// Resume re-reads the tool-search mode from the catalog row
// (`acp_session_impl/spawn.rs` builds it from `model_tool_search`). Ruling
// (harness-lead, 2026-12-14): persist the mode AND the dialect the history was
// sent with, nested next to the agent selection under `search_route`, never as
// a top-level `tool_search_mode` key. A summary without the field, or with one
// this build cannot read, is unknown: no flip is detected, as today.

fn search_route_summary() -> Summary {
    Summary::new(
        &Info {
            id: acp::SessionId::new("search-mode-resume"),
            cwd: "/tmp".into(),
        },
        default_model_id(),
    )
    .unwrap()
}

fn round_trip(stored: serde_json::Value) -> serde_json::Value {
    let resumed: Summary = serde_json::from_value(stored).unwrap();
    serde_json::to_value(&resumed).unwrap()
}

#[test]
fn summary_round_trips_the_search_route_next_to_the_agent() {
    let mut stored = serde_json::to_value(search_route_summary()).unwrap();
    let route = serde_json::json!({"tool_search_mode": "client", "responses_dialect": "codex"});
    stored
        .as_object_mut()
        .unwrap()
        .insert("search_route".into(), route.clone());
    let rewritten = round_trip(stored);
    assert_eq!(
        rewritten.get("search_route"),
        Some(&route),
        "summary.json drops the search route, so resume cannot tell a client-search history from a server-search one: keys {:?}",
        rewritten
            .as_object()
            .map(|o| o.keys().cloned().collect::<Vec<_>>())
    );
    assert!(
        rewritten.get("tool_search_mode").is_none(),
        "the mode is nested under search_route, never a top-level key"
    );
}

#[test]
fn old_summary_without_a_search_route_reads_as_unknown() {
    let json = r#"{
            "info": { "id": "old-session", "cwd": "/tmp" },
            "session_summary": "",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "num_messages": 0,
            "num_chat_messages": 0,
            "current_model_id": "test-model",
            "agent_name": "default"
        }"#;
    let summary: Summary = serde_json::from_str(json).expect("an old summary still loads");
    let rewritten = serde_json::to_value(&summary).unwrap();
    assert!(
        rewritten.get("search_route").is_none(),
        "an old summary must read as unknown, not as a guessed mode: {rewritten}"
    );
    assert_eq!(
        rewritten.get("agent_name"),
        Some(&serde_json::json!("default"))
    );
}

#[test]
fn unreadable_search_route_reads_as_unknown_and_the_summary_still_loads() {
    let mut stored = serde_json::to_value(search_route_summary()).unwrap();
    stored.as_object_mut().unwrap().insert(
        "search_route".into(),
        serde_json::json!({"tool_search_mode": "a-mode-from-a-newer-build"}),
    );
    let rewritten = round_trip(stored);
    assert!(
        rewritten.get("search_route").is_none(),
        "an unreadable route is unknown: {rewritten}"
    );
}
