//! R-pr80-fence: the CLI --session-id preflight refuses a tombstoned id.

use super::ensure_session_id_available_in;

#[test]
fn ensure_session_id_available_refuses_a_deleted_id() {
    let home = tempfile::tempdir().unwrap();
    let sid = "0193b0c0-0000-7000-8000-00000000d003";
    let check = || ensure_session_id_available_in(home.path(), sid, "/work");
    check().expect("a fresh id is available");
    let marker = xai_grok_shell::session::tombstone::marker_path_in(home.path(), sid);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"").unwrap();
    let err = check().expect_err("a deleted id is refused");
    assert!(err.to_string().contains("was deleted"), "{err}");
}

#[test]
fn preflight_ignores_a_cache_but_honors_a_legacy_session_in_the_same_cwd() {
    let home = tempfile::tempdir().unwrap();
    let sid = "0193b0c0-0000-7000-8000-00000000d004";
    let cwd = "/work";
    let dir = xai_grok_config::sessions_cwd_dir_in(home.path(), cwd).join(sid);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("summary.json"), b"{}").unwrap();
    ensure_session_id_available_in(home.path(), sid, cwd).unwrap();
    let legacy = xai_grok_config::legacy_sessions_cwd_dir_in(home.path(), cwd).join(sid);
    std::fs::create_dir_all(&legacy).unwrap();
    crate::test_util::write_replay_summary(&legacy);
    let err = ensure_session_id_available_in(home.path(), sid, cwd).unwrap_err();
    assert!(err.to_string().contains("already in use"), "{err}");
    ensure_session_id_available_in(home.path(), sid, "/other").unwrap();
}
