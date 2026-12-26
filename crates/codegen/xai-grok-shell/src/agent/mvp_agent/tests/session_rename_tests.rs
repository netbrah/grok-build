//! `x.ai/session/rename` ext-handler coverage: resident `ManualTitleRenamed` enqueue, non-resident skip, and control-char stripping at the boundary.

use agent_client_protocol as acp;
use xai_grok_test_support::EnvGuard;

use super::{build_minimal_agent_for_tests, make_test_handle};
use crate::session::info::Info;
use crate::session::persistence::PersistenceMsg;
use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};

struct IsolatedHome {
    _dir: tempfile::TempDir,
    _env: EnvGuard,
}

fn isolate_grok_home() -> IsolatedHome {
    let dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::set("GROK_HOME", dir.path());
    IsolatedHome {
        _dir: dir,
        _env: env,
    }
}

async fn drive_rename(
    agent: &crate::agent::mvp_agent::MvpAgent,
    session_id: &str,
    title: &str,
    cwd: &str,
) -> Result<acp::ExtResponse, acp::Error> {
    use acp::Agent as _;
    let params = serde_json::json!({
        "sessionId": session_id,
        "title": title,
        "cwd": cwd,
    });
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    agent
        .ext_method(acp::ExtRequest::new(
            "x.ai/session/rename",
            std::sync::Arc::from(raw),
        ))
        .await
}

async fn seed_session(info: &Info) {
    let storage = JsonlStorageAdapter::new();
    storage
        .init_session(info, crate::session::persistence::default_model_id())
        .await
        .unwrap();
}

#[tokio::test]
#[serial_test::serial]
async fn rename_enqueues_manual_title_on_resident_persistence_tx() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-resident";
    let sid = acp::SessionId::new("rename-resident-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;

    let agent = build_minimal_agent_for_tests();
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    let resp = drive_rename(&agent, sid.0.as_ref(), "Manual via ext", cwd)
        .await
        .expect("rename must succeed");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let msg = persistence_rx
        .try_recv()
        .expect("resident rename must enqueue ManualTitleRenamed");
    assert!(
        matches!(msg, PersistenceMsg::ManualTitleRenamed(ref t) if t == "Manual via ext"),
        "expected ManualTitleRenamed after disk write, got {msg:?}"
    );
    assert!(
        persistence_rx.try_recv().is_err(),
        "rename must enqueue exactly one persistence message"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(summary.display_title(), "Manual via ext");
    assert!(summary.title_is_manual);
}

#[tokio::test]
#[serial_test::serial]
async fn rename_non_resident_updates_summary_without_panic() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-dormant";
    let sid = acp::SessionId::new("rename-dormant-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;

    let agent = build_minimal_agent_for_tests();
    let resp = drive_rename(&agent, sid.0.as_ref(), "Dormant title", cwd)
        .await
        .expect("non-resident rename must succeed");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(summary.display_title(), "Dormant title");
    assert!(summary.title_is_manual);
}

#[tokio::test]
#[serial_test::serial]
async fn rename_strips_ascii_controls_before_persist_and_enqueue() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-sanitize";
    let sid = acp::SessionId::new("rename-sanitize-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;

    let agent = build_minimal_agent_for_tests();
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    // OSC (`ESC ] … BEL`) + CSI (`ESC [ …`) + BEL: C0/C1 strip; leftover `]0;` / `[31m` payload is expected (payload is not CSI)
    let raw = "Hello\u{1b}[31m\u{1b}]0;evil\u{07}World\u{07}";
    let resp = drive_rename(&agent, sid.0.as_ref(), raw, cwd)
        .await
        .expect("sanitized rename must succeed");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let msg = persistence_rx
        .try_recv()
        .expect("resident rename must enqueue stripped title");
    assert!(
        matches!(msg, PersistenceMsg::ManualTitleRenamed(ref t) if t == "Hello[31m]0;evilWorld"),
        "ext boundary must strip OSC/CSI/BEL before ManualTitleRenamed, got {msg:?}"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(summary.display_title(), "Hello[31m]0;evilWorld");
}

#[tokio::test]
#[serial_test::serial]
async fn rename_rejects_title_over_max_scalars() {
    use crate::session::persistence::MAX_TITLE_SCALARS;

    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-too-long";
    let sid = acp::SessionId::new("rename-too-long-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;

    let agent = build_minimal_agent_for_tests();
    let seeded = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    let before_title = seeded.display_title().to_owned();
    let before_manual = seeded.title_is_manual;

    let too_long: String = "é".repeat(MAX_TITLE_SCALARS + 1);
    let err = drive_rename(&agent, sid.0.as_ref(), &too_long, cwd)
        .await
        .expect_err("101 scalars must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("title too long") && msg.contains(&MAX_TITLE_SCALARS.to_string()),
        "expected title-too-long error mentioning {MAX_TITLE_SCALARS}, got {msg}"
    );

    let after_reject = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(
        after_reject.display_title(),
        before_title,
        "rejected rename must not persist"
    );
    assert_eq!(after_reject.title_is_manual, before_manual);

    let exact: String = "é".repeat(MAX_TITLE_SCALARS);
    let resp = drive_rename(&agent, sid.0.as_ref(), &exact, cwd)
        .await
        .expect("exactly 100 scalars must be accepted");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(summary.display_title(), exact);
    assert_eq!(summary.display_title().chars().count(), MAX_TITLE_SCALARS);
}

#[tokio::test]
#[serial_test::serial]
async fn rename_counts_scalars_after_control_strip() {
    use crate::session::persistence::MAX_TITLE_SCALARS;

    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-strip-len";
    let sid = acp::SessionId::new("rename-strip-len-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;

    let agent = build_minimal_agent_for_tests();
    // 100 thumbs + one ESC: after strip this is exactly the cap.
    let raw = format!("\u{1b}{}", "👍".repeat(MAX_TITLE_SCALARS));
    let resp = drive_rename(&agent, sid.0.as_ref(), &raw, cwd)
        .await
        .expect("control-stripped 100 scalars must pass");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    let expected = "👍".repeat(MAX_TITLE_SCALARS);
    assert_eq!(summary.display_title(), expected);
    assert!(
        !summary.display_title().contains('\u{1b}'),
        "stripped title must not retain ESC"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn rename_rejects_overlong_after_control_strip() {
    use crate::session::persistence::MAX_TITLE_SCALARS;

    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-strip-reject";
    let sid = acp::SessionId::new("rename-strip-reject-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    let seeded = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    let before = seeded.display_title().to_owned();

    let agent = build_minimal_agent_for_tests();
    let raw = format!("\u{1b}{}", "👍".repeat(MAX_TITLE_SCALARS + 1));
    let err = drive_rename(&agent, sid.0.as_ref(), &raw, cwd)
        .await
        .expect_err("101 scalars after strip must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("title too long"),
        "expected title-too-long, got {msg}"
    );
    let after = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(after.display_title(), before);
}

#[tokio::test]
#[serial_test::serial]
async fn rename_rejects_title_over_max_bytes_before_strip() {
    use crate::session::persistence::{MAX_TITLE_BYTES, MAX_TITLE_SCALARS};

    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-max-bytes";
    let sid = acp::SessionId::new("rename-max-bytes-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    let seeded = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    let before = seeded.display_title().to_owned();

    let agent = build_minimal_agent_for_tests();
    // 65 C0 + 100 4-byte scalars = MAX_TITLE_BYTES + 1, but only 100 scalars after strip; the scalar cap would accept this
    // Isolates the byte gate: 64 C0 + 100 thumbs is the slack accept below
    let too_long = format!("{}{}", "\u{1b}".repeat(65), "👍".repeat(MAX_TITLE_SCALARS));
    assert_eq!(too_long.len(), MAX_TITLE_BYTES + 1);
    assert_eq!(
        too_long.chars().filter(|c| !c.is_ascii_control()).count(),
        MAX_TITLE_SCALARS,
        "post-strip scalar count must sit on the cap so only the byte gate rejects"
    );
    let err = drive_rename(&agent, sid.0.as_ref(), &too_long, cwd)
        .await
        .expect_err("byte ceiling must reject before strip");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("title too large"),
        "expected title-too-large byte-gate, got {msg}"
    );
    let after = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(after.display_title(), before);

    // Slack: 64 C0 bytes + 100 4-byte scalars still sit on the ceiling.
    let slack = format!("{}{}", "\u{1b}".repeat(64), "👍".repeat(MAX_TITLE_SCALARS));
    assert_eq!(slack.len(), MAX_TITLE_BYTES);
    let resp = drive_rename(&agent, sid.0.as_ref(), &slack, cwd)
        .await
        .expect("byte slack must still accept a 100-scalar title");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );
    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(summary.display_title(), "👍".repeat(MAX_TITLE_SCALARS));
}

#[tokio::test]
#[serial_test::serial]
async fn rename_fanout_stamps_title_is_manual_meta() {
    use crate::agent::config::Config as AgentConfig;
    use crate::extensions::notification::TITLE_IS_MANUAL_META_KEY;
    use xai_acp_lib::{AcpAgentGatewaySender as GatewaySender, AcpClientMessage};
    use xai_grok_login::{AuthManager, GrokComConfig};

    let _home = isolate_grok_home();
    let cwd = "/tmp/rename-fanout-meta";
    let sid = acp::SessionId::new("rename-fanout-meta-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;

    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), GrokComConfig::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let agent = crate::agent::mvp_agent::MvpAgent::new(
        gateway,
        &AgentConfig::default(),
        auth_manager,
        None,
        None,
    )
    .expect("valid test config");
    let mut handle = make_test_handle("test-model", false, None);
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    drive_rename(&agent, sid.0.as_ref(), "Fanout Title", cwd)
        .await
        .expect("rename must succeed");

    let mut saw_manual_meta = false;
    while let Ok(msg) = rx.try_recv() {
        let AcpClientMessage::ExtNotification(args) = msg else {
            continue;
        };
        if args.request.method.as_ref() != "x.ai/session_notification" {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
        if v.get("_meta")
            .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
            .and_then(|x| x.as_bool())
            == Some(true)
        {
            saw_manual_meta = true;
            assert_eq!(
                v.get("update")
                    .and_then(|u| u.get("session_summary"))
                    .and_then(|s| s.as_str()),
                Some("Fanout Title")
            );
        }
    }
    assert!(
        saw_manual_meta,
        "drive_rename must stamp _meta.x.ai/titleIsManual on SessionSummaryGenerated"
    );
}

async fn drive_reset(
    agent: &crate::agent::mvp_agent::MvpAgent,
    session_id: &str,
    cwd: &str,
    extra: serde_json::Value,
) -> Result<acp::ExtResponse, acp::Error> {
    use acp::Agent as _;
    let mut params = serde_json::json!({
        "sessionId": session_id,
        "title": "",
        "cwd": cwd,
        "resetToAuto": true,
    });
    if let Some(obj) = extra.as_object() {
        params.as_object_mut().unwrap().extend(obj.clone());
    }
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    agent
        .ext_method(acp::ExtRequest::new(
            "x.ai/session/rename",
            std::sync::Arc::from(raw),
        ))
        .await
}

#[tokio::test]
#[serial_test::serial]
async fn reset_enqueues_reset_title_to_auto_on_resident_persistence_tx() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/reset-resident";
    let sid = acp::SessionId::new("reset-resident-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .update_session_title(&info, "Manual".into())
        .await
        .unwrap();

    let agent = build_minimal_agent_for_tests();
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    let resp = drive_reset(&agent, sid.0.as_ref(), cwd, serde_json::json!({}))
        .await
        .expect("reset must succeed");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let msg = persistence_rx
        .try_recv()
        .expect("resident reset must enqueue ResetTitleToAuto");
    assert!(
        matches!(msg, PersistenceMsg::ResetTitleToAuto),
        "expected ResetTitleToAuto after disk write, got {msg:?}"
    );
    assert!(
        persistence_rx.try_recv().is_err(),
        "reset must enqueue exactly one persistence message"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert!(!summary.title_is_manual);
    assert!(summary.display_title().trim().is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn reset_non_resident_updates_summary_without_panic() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/reset-dormant";
    let sid = acp::SessionId::new("reset-dormant-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .update_session_title(&info, "Manual".into())
        .await
        .unwrap();

    let agent = build_minimal_agent_for_tests();
    let resp = drive_reset(&agent, sid.0.as_ref(), cwd, serde_json::json!({}))
        .await
        .expect("non-resident reset must succeed");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );

    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert!(!summary.title_is_manual);
    assert!(summary.display_title().trim().is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn reset_rejects_nonempty_title() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/reset-nonempty";
    let sid = acp::SessionId::new("reset-nonempty-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .update_session_title(&info, "Manual".into())
        .await
        .unwrap();

    let agent = build_minimal_agent_for_tests();
    let err = drive_reset(
        &agent,
        sid.0.as_ref(),
        cwd,
        serde_json::json!({ "title": "still a title" }),
    )
    .await
    .expect_err("non-empty title + resetToAuto must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("title must be empty when resetToAuto is set"),
        "got {msg}"
    );
    let after = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(after.display_title(), "Manual");
    assert!(after.title_is_manual);

    let resp = drive_reset(
        &agent,
        sid.0.as_ref(),
        cwd,
        serde_json::json!({ "title": "   " }),
    )
    .await
    .expect("whitespace-only title is empty after sanitize");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn reset_rejects_chat_kind() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/reset-chat";
    let sid = acp::SessionId::new("reset-chat-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .update_session_title(&info, "Manual".into())
        .await
        .unwrap();

    let agent = build_minimal_agent_for_tests();
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    let err = drive_reset(
        &agent,
        sid.0.as_ref(),
        cwd,
        serde_json::json!({ "kind": "chat" }),
    )
    .await
    .expect_err("chat resetToAuto must be refused");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("chat conversations have no auto-title to restore"),
        "got {msg}"
    );
    assert!(persistence_rx.try_recv().is_err());
    let after = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(after.display_title(), "Manual");
    assert!(after.title_is_manual);
}

#[tokio::test]
#[serial_test::serial]
async fn reset_fanout_stamps_title_is_manual_false() {
    use crate::agent::config::Config as AgentConfig;
    use crate::extensions::notification::TITLE_IS_MANUAL_META_KEY;
    use xai_acp_lib::{AcpAgentGatewaySender as GatewaySender, AcpClientMessage};
    use xai_grok_login::{AuthManager, GrokComConfig};

    let _home = isolate_grok_home();
    let cwd = "/tmp/reset-fanout";
    let sid = acp::SessionId::new("reset-fanout-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .update_session_title(&info, "Manual".into())
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), GrokComConfig::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let agent = crate::agent::mvp_agent::MvpAgent::new(
        gateway,
        &AgentConfig::default(),
        auth_manager,
        None,
        None,
    )
    .expect("valid test config");
    let mut handle = make_test_handle("test-model", false, None);
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    drive_reset(&agent, sid.0.as_ref(), cwd, serde_json::json!({}))
        .await
        .expect("reset must succeed");

    let mut saw_unpin_ext = false;
    let mut saw_unpin_siu = false;
    let mut saw_manual_true = false;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            AcpClientMessage::ExtNotification(args) => {
                if args.request.method.as_ref() != "x.ai/session_notification" {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
                if v.get("_meta")
                    .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
                    .and_then(|x| x.as_bool())
                    == Some(false)
                {
                    saw_unpin_ext = true;
                    assert_eq!(
                        v.get("update")
                            .and_then(|u| u.get("session_summary"))
                            .and_then(|s| s.as_str()),
                        Some("")
                    );
                }
                if v.get("_meta")
                    .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
                    .and_then(|x| x.as_bool())
                    == Some(true)
                {
                    saw_manual_true = true;
                }
            }
            AcpClientMessage::SessionNotification(args) => {
                let v = serde_json::to_value(&args.request).unwrap();
                if v.get("_meta")
                    .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
                    .and_then(|x| x.as_bool())
                    == Some(false)
                {
                    saw_unpin_siu = true;
                    let title = v
                        .pointer("/update/title")
                        .or_else(|| v.pointer("/update/sessionInfoUpdate/title"));
                    assert!(
                        title.is_none(),
                        "unpinned SessionInfoUpdate must omit title: {v}"
                    );
                }
                if v.get("_meta")
                    .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
                    .and_then(|x| x.as_bool())
                    == Some(true)
                {
                    saw_manual_true = true;
                }
            }
            _ => {}
        }
    }
    assert!(
        saw_unpin_ext,
        "reset must stamp _meta.x.ai/titleIsManual=false on SessionSummaryGenerated"
    );
    assert!(
        saw_unpin_siu,
        "resident reset must also send SessionInfoUpdate with titleIsManual=false"
    );
    assert!(!saw_manual_true, "unpin must not stamp titleIsManual true");
}

#[tokio::test]
#[serial_test::serial]
async fn reset_already_auto_is_idempotent_and_skips_persistence_msg() {
    use crate::agent::config::Config as AgentConfig;
    use crate::extensions::notification::TITLE_IS_MANUAL_META_KEY;
    use xai_acp_lib::{AcpAgentGatewaySender as GatewaySender, AcpClientMessage};
    use xai_grok_login::{AuthManager, GrokComConfig};

    let _home = isolate_grok_home();
    let cwd = "/tmp/reset-idempotent";
    let sid = acp::SessionId::new("reset-idempotent-sid");
    let info = Info {
        id: sid.clone(),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .set_generated_title_if_absent(&info, "Auto".into())
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), GrokComConfig::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let agent = crate::agent::mvp_agent::MvpAgent::new(
        gateway,
        &AgentConfig::default(),
        auth_manager,
        None,
        None,
    )
    .expect("valid test config");
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    agent.insert_resident(&sid, handle);

    let resp = drive_reset(&agent, sid.0.as_ref(), cwd, serde_json::json!({}))
        .await
        .expect("no-op reset must succeed");
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(
        wrapper.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "{wrapper}"
    );
    assert!(
        persistence_rx.try_recv().is_err(),
        "no-op reset must not enqueue ResetTitleToAuto"
    );
    let mut saw_unpin = false;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            AcpClientMessage::ExtNotification(args) => {
                if args.request.method.as_ref() != "x.ai/session_notification" {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
                if v.get("_meta")
                    .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
                    .and_then(|x| x.as_bool())
                    == Some(false)
                {
                    saw_unpin = true;
                }
            }
            AcpClientMessage::SessionNotification(args) => {
                let v = serde_json::to_value(&args.request).unwrap();
                if v.get("_meta")
                    .and_then(|m| m.get(TITLE_IS_MANUAL_META_KEY))
                    .and_then(|x| x.as_bool())
                    == Some(false)
                {
                    saw_unpin = true;
                }
            }
            _ => {}
        }
    }
    assert!(
        !saw_unpin,
        "already-auto unpin must not fan out titleIsManual=false"
    );
    let summary = JsonlStorageAdapter::new()
        .load_summary(&info)
        .await
        .unwrap();
    assert_eq!(summary.display_title(), "Auto");
    assert!(!summary.title_is_manual);
}

struct WritebackResident {
    agent: crate::agent::mvp_agent::MvpAgent,
    mock: crate::remote::pull::tests::MockBackendServer,
    sync: crate::remote::sync::RemoteSync,
    _guard: crate::remote::client::TestBackendBaseUrlGuard,
    _backend_url: EnvGuard,
    _auth_dir: tempfile::TempDir,
}

async fn writeback_resident(info: &Info) -> WritebackResident {
    use crate::agent::config::Config as AgentConfig;
    use crate::session::export::ExportedMetadata;
    use xai_acp_lib::AcpAgentGatewaySender as GatewaySender;

    let storage = JsonlStorageAdapter::new();
    let summary = storage.load_summary(info).await.unwrap();

    let mock = crate::remote::pull::tests::MockBackendServer::start().await;
    let guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
    let backend_url = EnvGuard::set("GROK_CODE_BACKEND_URL", mock.url());
    let auth_dir = tempfile::tempdir().unwrap();
    let auth_manager = crate::remote::writeback_test_auth_manager(auth_dir.path());
    let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = crate::agent::mvp_agent::MvpAgent::new(
        GatewaySender::new(gateway_tx),
        &AgentConfig::default(),
        auth_manager.clone(),
        None,
        None,
    )
    .expect("valid test config");
    agent
        .storage_mode
        .set(crate::config::StorageMode::Writeback);
    assert!(agent.is_writeback_storage());
    assert!(agent.current_auth().is_some_and(|a| !a.is_zdr_team()));

    let sync = crate::remote::sync::RemoteSync::new(
        info.id.to_string(),
        ExportedMetadata::from_summary(&summary),
        crate::remote::BackendClient::with_base_url(mock.url()).with_auth_manager(auth_manager),
    );

    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let actor_sync = sync.clone();
    let dir = crate::session::persistence::session_dir(info);
    tokio::spawn(async move {
        while let Some(msg) = persistence_rx.recv().await {
            match msg {
                PersistenceMsg::SyncAndPin { respond_to } => {
                    let _ = respond_to.send(crate::session::SessionTranscriptReader::open(&dir));
                }
                PersistenceMsg::ManualTitleRenamed(title) => actor_sync.set_manual_title(title),
                PersistenceMsg::ResetTitleToAuto => actor_sync.clear_title(),
                PersistenceMsg::ShareToBackend {
                    messages,
                    respond_to,
                } => {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    actor_sync.share(messages, tx);
                    let _ = respond_to.send(Some(rx));
                }
                _ => {}
            }
        }
    });
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    agent.insert_resident(&info.id, handle);

    WritebackResident {
        agent,
        mock,
        sync,
        _guard: guard,
        _backend_url: backend_url,
        _auth_dir: auth_dir,
    }
}

async fn assert_one_actor_post(fx: &WritebackResident, sid: &str, op: &str) {
    assert!(
        fx.mock
            .wait_until(std::time::Duration::from_secs(5), |m| m.save_count(sid)
                >= 1
                && m.upsert_count(sid) >= 1)
            .await,
        "{op}: the actor's save and upsert must land"
    );
    assert_eq!(fx.mock.save_count(sid), 1, "{op}");
    assert_eq!(fx.mock.upsert_count(sid), 1, "{op}");
    assert_eq!(fx.mock.read_calls(sid), 0, "{op}");
}

#[tokio::test]
#[serial_test::serial]
async fn writeback_resident_rename_posts_once_from_actor() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/writeback-rename";
    let info = Info {
        id: acp::SessionId::new("writeback-rename"),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    let fx = writeback_resident(&info).await;
    drive_rename(&fx.agent, info.id.0.as_ref(), "R1 manual", cwd)
        .await
        .expect("rename must succeed");
    assert_one_actor_post(&fx, info.id.0.as_ref(), "rename").await;
    drop(fx.sync);
}

#[tokio::test]
#[serial_test::serial]
async fn writeback_resident_unpin_posts_once_from_actor() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/writeback-unpin";
    let info = Info {
        id: acp::SessionId::new("writeback-unpin"),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    JsonlStorageAdapter::new()
        .update_session_title(&info, "Pinned".into())
        .await
        .unwrap();
    let fx = writeback_resident(&info).await;
    drive_reset(&fx.agent, info.id.0.as_ref(), cwd, serde_json::json!({}))
        .await
        .expect("unpin must succeed");
    assert_one_actor_post(&fx, info.id.0.as_ref(), "unpin").await;
    drop(fx.sync);
}

#[tokio::test]
#[serial_test::serial]
async fn writeback_resident_share_posts_once_from_actor() {
    use crate::session::storage::SessionUpdate;
    let _home = isolate_grok_home();
    let cwd = "/tmp/writeback-share";
    let info = Info {
        id: acp::SessionId::new("writeback-share"),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    let storage = JsonlStorageAdapter::new();
    storage
        .append_update(
            &info,
            &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                    acp::ContentBlock::Text(acp::TextContent::new("discarded")),
                )),
            ))),
        )
        .await
        .unwrap();
    storage
        .append_update(
            &info,
            &SessionUpdate::Xai(Box::new(
                crate::extensions::notification::SessionNotification {
                    session_id: info.id.clone(),
                    update: crate::extensions::notification::SessionUpdate::RewindMarker {
                        target_prompt_index: 0,
                        created_at: "2026-01-01T00:00:00Z".into(),
                    },
                    meta: None,
                },
            )),
        )
        .await
        .unwrap();
    storage
        .append_update(
            &info,
            &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                    acp::ContentBlock::Text(acp::TextContent::new("share me")),
                )),
            ))),
        )
        .await
        .unwrap();
    let fx = writeback_resident(&info).await;
    fx.agent.auth_manager.hot_swap(xai_grok_login::GrokAuth {
        auth_mode: xai_grok_login::AuthMode::Oidc,
        oidc_issuer: Some("https://auth.x.ai".to_string()),
        key: "writeback-test-token".into(),
        user_id: "user-1".into(),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..xai_grok_login::GrokAuth::default()
    });
    let _no_network = crate::extensions::share::no_network::engage();
    let params = serde_json::json!({ "session_id": info.id.0.as_ref() });
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    let response = {
        use acp::Agent as _;
        fx.agent
            .ext_method(acp::ExtRequest::new(
                "x.ai/share_session",
                std::sync::Arc::from(raw),
            ))
            .await
    };
    let response = response.expect("share must succeed");
    assert!(
        response.0.get().contains("perm-writeback-share"),
        "share returns the backend share URL: {}",
        response.0.get()
    );
    assert_one_actor_post(&fx, info.id.0.as_ref(), "share").await;
    let payload = serde_json::to_string(&fx.mock.raw_save_bodies(info.id.0.as_ref())).unwrap();
    assert!(payload.contains("share me"));
    assert!(!payload.contains("discarded"));
    drop(fx.sync);
}

struct WritebackDormant {
    agent: crate::agent::mvp_agent::MvpAgent,
    mock: crate::remote::pull::tests::MockBackendServer,
    _guard: crate::remote::client::TestBackendBaseUrlGuard,
    _backend_url: EnvGuard,
    _auth_dir: tempfile::TempDir,
}

async fn writeback_dormant(info: &Info, remote_metadata: serde_json::Value) -> WritebackDormant {
    use crate::agent::config::Config as AgentConfig;
    use xai_acp_lib::AcpAgentGatewaySender as GatewaySender;

    let mock = crate::remote::pull::tests::MockBackendServer::start().await;
    // Null remote metadata = no remote session at all (the backend answers 404)
    if !remote_metadata.is_null() {
        mock.seed(info.id.0.as_ref(), remote_metadata);
    }
    let guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
    let backend_url = EnvGuard::set("GROK_CODE_BACKEND_URL", mock.url());
    let auth_dir = tempfile::tempdir().unwrap();
    let auth_manager = crate::remote::writeback_test_auth_manager(auth_dir.path());
    let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = crate::agent::mvp_agent::MvpAgent::new(
        GatewaySender::new(gateway_tx),
        &AgentConfig::default(),
        auth_manager,
        None,
        None,
    )
    .expect("valid test config");
    agent
        .storage_mode
        .set(crate::config::StorageMode::Writeback);
    assert!(agent.resident_handle(&info.id).is_none());
    WritebackDormant {
        agent,
        mock,
        _guard: guard,
        _backend_url: backend_url,
        _auth_dir: auth_dir,
    }
}

async fn writeback_seed(cwd: &str, id: &str, pinned: bool) -> Info {
    let info = Info {
        id: acp::SessionId::new(id),
        cwd: cwd.to_owned(),
    };
    seed_session(&info).await;
    if pinned {
        JsonlStorageAdapter::new()
            .update_session_title(&info, "Pinned".into())
            .await
            .unwrap();
    }
    info
}

async fn writeback_drive_share(
    fx: &WritebackDormant,
    info: &Info,
) -> Result<acp::ExtResponse, acp::Error> {
    use crate::session::storage::SessionUpdate;
    JsonlStorageAdapter::new()
        .append_update(
            info,
            &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                    acp::ContentBlock::Text(acp::TextContent::new("share me")),
                )),
            ))),
        )
        .await
        .unwrap();
    fx.agent.auth_manager.hot_swap(xai_grok_login::GrokAuth {
        auth_mode: xai_grok_login::AuthMode::Oidc,
        oidc_issuer: Some("https://auth.x.ai".to_string()),
        key: "writeback-test-token".into(),
        user_id: "user-1".into(),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..xai_grok_login::GrokAuth::default()
    });
    let _no_network = crate::extensions::share::no_network::engage();
    let params = serde_json::json!({ "session_id": info.id.0.as_ref() });
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    use acp::Agent as _;
    fx.agent
        .ext_method(acp::ExtRequest::new(
            "x.ai/share_session",
            std::sync::Arc::from(raw),
        ))
        .await
}

fn writeback_resident_without_sync(fx: &WritebackDormant, info: &Info, closed: bool) {
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    if closed {
        drop(persistence_rx);
    } else {
        let dir = crate::session::persistence::session_dir(info);
        tokio::spawn(async move {
            while let Some(msg) = persistence_rx.recv().await {
                match msg {
                    PersistenceMsg::SyncAndPin { respond_to } => {
                        let _ =
                            respond_to.send(crate::session::SessionTranscriptReader::open(&dir));
                    }
                    PersistenceMsg::ShareToBackend { respond_to, .. } => {
                        let _ = respond_to.send(None);
                    }
                    _ => {}
                }
            }
        });
    }
    let mut handle = make_test_handle("test-model", false, None);
    handle.persistence_tx = persistence_tx;
    handle.info = info.clone();
    fx.agent.insert_resident(&info.id, handle);
}

#[tokio::test]
#[serial_test::serial]
async fn writeback_rename_and_unpin_without_a_running_actor() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/writeback-dormant";
    for (sid, closed) in [("dormant", false), ("closed", true)] {
        let info = writeback_seed(cwd, sid, false).await;
        let fx = writeback_dormant(&info, serde_json::json!({"cwd": cwd})).await;
        fx.mock.fail_get(sid);
        if closed {
            writeback_resident_without_sync(&fx, &info, true);
        }
        drive_rename(&fx.agent, sid, "manual", cwd).await.unwrap();
        drive_reset(&fx.agent, sid, cwd, serde_json::json!({}))
            .await
            .unwrap();
        let requests = fx.mock.raw_save_bodies(sid);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["metadata"]["title"], "manual");
        assert_eq!(requests[0]["metadata"]["title_is_manual"], true);
        assert_eq!(requests[1]["metadata"]["title"], "");
        assert_eq!(requests[1]["metadata"]["title_is_manual"], false);
        assert_eq!(fx.mock.read_calls(sid), 0);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn sharing_without_a_resident_sync_posts_the_export_directly() {
    let _home = isolate_grok_home();
    let cwd = "/tmp/writeback-dormant";
    for sid in ["dormant", "closed", "without-sync", "new", "local"] {
        let info = writeback_seed(cwd, sid, true).await;
        let metadata = if sid == "new" {
            serde_json::Value::Null
        } else {
            serde_json::json!({"cwd":cwd})
        };
        let fx = writeback_dormant(&info, metadata).await;
        fx.mock.fail_get(sid);
        match sid {
            "local" => fx.agent.storage_mode.set(crate::config::StorageMode::Local),
            "closed" | "without-sync" => {
                writeback_resident_without_sync(&fx, &info, sid == "closed")
            }
            _ => {}
        }
        let response = writeback_drive_share(&fx, &info)
            .await
            .expect("share must succeed");
        assert!(response.0.get().contains(&format!("perm-{sid}")));
        assert_eq!(fx.mock.save_count(sid), 1);
        assert_eq!(fx.mock.upsert_count(sid), 1);
        assert_eq!(fx.mock.read_calls(sid), 0);
    }
}
