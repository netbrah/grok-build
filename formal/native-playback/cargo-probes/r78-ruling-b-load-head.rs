// formal r78 ruling-B probe: appended to crates/codegen/xai-grok-shell/src/agent/mvp_agent/tests.rs at 78146120c, run, reverted. Not product code.

#[cfg(test)]
mod formal_probe_b {
    use super::*;
    fn swap_long_strings(v: &mut serde_json::Value, with: &str) -> usize {
        match v {
            serde_json::Value::String(s) if s.len() > 200 => { *s = with.to_string(); 1 }
            serde_json::Value::Array(a) => a.iter_mut().map(|x| swap_long_strings(x, with)).sum(),
            serde_json::Value::Object(o) => o.values_mut().map(|x| swap_long_strings(x, with)).sum(),
            _ => 0,
        }
    }
    async fn probe(no_replay: Option<bool>) { probe_with(no_replay, false).await }
    async fn probe_with(no_replay: Option<bool>, mem_block: bool) {
        let agent = build_minimal_agent_for_tests();
        let cwd = tempfile::tempdir().unwrap();
        let sid = new_root_session(&agent, cwd.path()).await;
        let info = SessionInfo { id: sid.clone(), cwd: cwd.path().to_string_lossy().into_owned() };
        let dir = crate::session::persistence::session_dir(&info);
        let sentinel_s = if mem_block { "FORMAL-SUBAGENT-SENTINEL Current Date: 2001-02-03\n\n<memory>\nUse memory.\n</memory>\n" } else { "FORMAL-SUBAGENT-SENTINEL Current Date: 2001-02-03 (a stored child prompt)" };
        let sentinel = sentinel_s;
        let fresh = std::fs::read_to_string(dir.join("system_prompt.txt")).unwrap_or_default();
        {
            let h = agent.resident_handle(&sid).expect("resident");
            let conv0 = h.chat_state_handle.get_conversation().await;
            eprintln!("FORMALPROBE nr={no_replay:?} pre_len={} pre_first_is_system={} fresh_len={} fresh_has_memory={}",
                conv0.len(), matches!(conv0.first(), Some(xai_grok_sampling_types::ConversationItem::System(_))), fresh.len(), fresh.contains("\n<memory>\n"));
            let r = h.chat_state_handle.replace_system_head_guarded(sentinel).await;
            eprintln!("FORMALPROBE nr={no_replay:?} replace_head={r:?}");
        }
        drain_persistence(&agent, &sid).await;
        agent.remove_session(&sid);
        let chat = dir.join("chat_history.jsonl");
        let listing: Vec<String> = std::fs::read_dir(&dir).map(|it| it.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        let mut ctext = String::new();
        for _ in 0..40 {
            ctext = std::fs::read_to_string(&chat).unwrap_or_default();
            if ctext.contains("FORMAL-SUBAGENT-SENTINEL") { break; }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        eprintln!("FORMALPROBE nr={no_replay:?} dir={listing:?} chat_lines={} chat_has_sentinel={}", ctext.lines().count(), ctext.contains("FORMAL-SUBAGENT-SENTINEL"));
        std::fs::write(dir.join("system_prompt.txt"), sentinel).unwrap();
        let mut req = acp::LoadSessionRequest::new(sid.clone(), cwd.path().to_path_buf());
        if let Some(b) = no_replay {
            req = req.meta(serde_json::json!({ "noReplay": b }).as_object().cloned());
        }
        agent.load_session_inner(req).await.expect("load");
        let conv = agent.resident_handle(&sid).expect("resident").chat_state_handle.get_conversation().await;
        let head_now = match conv.first() {
            Some(xai_grok_sampling_types::ConversationItem::System(s)) => s.content.to_string(),
            other => format!("NOT-SYSTEM {:?}", other.map(|_| "item")),
        };
        drain_persistence(&agent, &sid).await;
        let file_head = std::fs::read_to_string(&chat).unwrap_or_default().lines().next().unwrap_or("").to_string();
        let txt = std::fs::read_to_string(dir.join("system_prompt.txt")).unwrap_or_default();
        eprintln!(
            "FORMALPROBE nr={no_replay:?} memblk={mem_block} mem_head_kept={} mem_head_len={} file_head_kept={} txt_kept={} mem_eq_fresh={}",
            head_now.contains("FORMAL-SUBAGENT-SENTINEL"), head_now.len(),
            file_head.contains("FORMAL-SUBAGENT-SENTINEL"), txt.contains("FORMAL-SUBAGENT-SENTINEL"), head_now == fresh,
        );
    }
    #[test]
    fn formal_probe_b_load_memblock() { run_local_for_bridge_test(|| async { probe_with(Some(true), true).await }); }
    #[test]
    fn formal_probe_b_load_memblock_replay() { run_local_for_bridge_test(|| async { probe_with(None, true).await }); }
    #[test]
    fn formal_probe_b_load_default() { run_local_for_bridge_test(|| async { probe(None).await }); }
    #[test]
    fn formal_probe_b_load_noreplay() { run_local_for_bridge_test(|| async { probe(Some(true)).await }); }
    #[test]
    fn formal_probe_b_load_replay() { run_local_for_bridge_test(|| async { probe(Some(false)).await }); }
}
