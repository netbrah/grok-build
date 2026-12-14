//! R-pr80-fence: the CLI --session-id preflight refuses a tombstoned id.

use super::ensure_session_id_available;

#[serial_test::serial(GROK_HOME)]
#[test]
fn ensure_session_id_available_refuses_a_deleted_id() {
    let fx = crate::test_util::GrokHomeFixture::new();
    let sid = "0193b0c0-0000-7000-8000-00000000d003";
    ensure_session_id_available(sid, &fx.cwd_str()).expect("a fresh id is available");
    let home = std::path::PathBuf::from(std::env::var("GROK_HOME").unwrap());
    let marker = xai_grok_shell::session::tombstone::marker_path_in(&home, sid);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"").unwrap();
    let res = ensure_session_id_available(sid, &fx.cwd_str());
    println!("PR80_FENCE pager res={res:?}");
    let err = res.expect_err("a deleted id is refused");
    assert!(err.to_string().contains("was deleted"), "{err}");
}
