use super::*;

/// Search-mode change on resume (engineering-lead/search-mode-resume, red).
///
/// Resume re-reads the tool-search mode from the catalog row
/// (`acp_session_impl/spawn.rs` builds it from `model_tool_search`), and nothing in
/// `summary.json` records the mode the stored history was produced under. A fix
/// that compares the two at resume needs that mode to survive a summary round trip.
#[test]
fn summary_round_trips_the_tool_search_mode_the_history_was_sent_with() {
    let summary = Summary::new(
        &Info {
            id: acp::SessionId::new("search-mode-resume"),
            cwd: "/tmp".into(),
        },
        default_model_id(),
    )
    .unwrap();
    let mut stored = serde_json::to_value(&summary).unwrap();
    stored
        .as_object_mut()
        .unwrap()
        .insert("tool_search_mode".into(), serde_json::json!("client"));
    let resumed: Summary = serde_json::from_value(stored).unwrap();
    let rewritten = serde_json::to_value(&resumed).unwrap();
    assert_eq!(
        rewritten.get("tool_search_mode"),
        Some(&serde_json::json!("client")),
        "summary.json drops the tool-search mode, so resume cannot tell a client-search history from a server-search one: keys {:?}",
        rewritten
            .as_object()
            .map(|o| o.keys().cloned().collect::<Vec<_>>())
    );
}
