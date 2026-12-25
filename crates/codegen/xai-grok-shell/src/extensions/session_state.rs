//! `x.ai/session/state` reads a session's metadata columns.
//! `x.ai/session/import` writes them, with the transcript, to recreate a session on another host.

use crate::session::SessionTranscriptReader;
use std::io;
use std::path::Path;

use agent_client_protocol as acp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::ExtResult;
use crate::session::persistence::Summary;
use crate::session::storage as st;

/// The summary column, required to load a session.
const SUMMARY_COLUMN: &str = "summary";

/// Stable RPC names mapped to columns in one accepted snapshot.
const COLUMNS: &[(&str, &str)] = &[
    ("plan", st::PLAN_FILE),
    ("planMode", st::PLAN_MODE_FILE),
    ("signals", st::SIGNALS_FILE),
    ("usage", st::USAGE_FILE),
    ("goal", st::GOAL_STATE_FILE),
    ("announcement", st::ANNOUNCEMENT_STATE_FILE),
    (SUMMARY_COLUMN, st::SUMMARY_FILE),
];

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateRequest {
    session_id: String,
    cwd: String,
}

/// A session id is a UUID (see acp_agent's new_session); requiring that keeps it safe to join into a filesystem path.
fn validate_session_uuid(session_id: &str) -> Result<(), acp::Error> {
    uuid::Uuid::try_parse(session_id)
        .map(|_| ())
        .map_err(|_| acp::Error::invalid_params().data("sessionId must be a UUID"))
}

/// `x.ai/session/state`: return metadata columns keyed by logical name.
/// Errors when the session isn't found on this host; a single record's absence is an error, unlike the empty collection `x.ai/session/updates` returns.
pub(crate) async fn handle_state(args: &acp::ExtRequest) -> ExtResult {
    let request: StateRequest = super::parse_params(args)?;
    validate_session_uuid(&request.session_id)?;

    let Some(snapshot) = open_snapshot(&request.session_id, &request.cwd).await? else {
        return Err(acp::Error::invalid_params().data("session not found"));
    };
    let mut state = serde_json::Map::new();
    for &(column, rel) in COLUMNS {
        let Some(bytes) = snapshot.bytes(rel) else {
            continue;
        };
        let value = serde_json::from_slice::<Value>(bytes)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        state.insert(column.to_owned(), value);
    }
    super::to_raw_response(&state)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportRequest {
    session_id: String,
    cwd: String,
    #[serde(default)]
    state: std::collections::HashMap<String, Value>,
    /// One JSON object per `updates.jsonl` line, not pre-serialized strings.
    #[serde(default)]
    updates: Vec<Value>,
}

/// `x.ai/session/import`: recreate a session on this host from mirrored columns and transcript.
/// A session that already exists locally is left unchanged.
pub(crate) async fn handle_import(args: &acp::ExtRequest) -> ExtResult {
    let mut request: ImportRequest = super::parse_params(args)?;
    validate_session_uuid(&request.session_id)?;
    st::journal_v2::validate_id(&request.session_id)
        .map_err(|_| acp::Error::invalid_params().data("sessionId must be a lowercase UUID"))?;
    crate::session::tombstone::refuse_reuse(&request.session_id)?;

    let info = crate::session::info::Info {
        id: acp::SessionId::new(request.session_id.clone()),
        cwd: request.cwd.clone(),
    };
    let dir = crate::session::persistence::session_dir(&info);

    let has_local_session = open_snapshot(&request.session_id, &request.cwd)
        .await?
        .is_some();
    if !has_local_session {
        let Some(summary_value) = request.state.get_mut(SUMMARY_COLUMN) else {
            return Err(
                acp::Error::invalid_params().data("session/import requires a summary column")
            );
        };
        let Some(summary) = summary_value.as_object_mut() else {
            return Err(
                acp::Error::invalid_params().data("session/import summary must be an object")
            );
        };
        sanitize_summary_for_host(summary, &request.session_id, &request.cwd);
        // Reject a summary that would not load rather than persist one that makes the session unloadable and blocks re-import
        let typed = Summary::deserialize(&*summary_value).map_err(|_| {
            acp::Error::invalid_params().data("summary column is not a valid summary")
        })?;
        *summary_value = serde_json::to_value(typed)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        #[cfg(test)]
        let home = crate::session::persistence::effective_grok_home();
        #[cfg(not(test))]
        let home = crate::util::grok_home::grok_home();
        tokio::task::spawn_blocking(move || {
            crate::util::grok_home::ensure_sessions_cwd_dir_in(&home, &request.cwd)?;
            write_import(&dir, &request.state, &request.updates, &request.session_id)
        })
        .await
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))?
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
    }
    super::to_raw_response(&json!({ "imported": !has_local_session }))
}

/// Rewrite a mirrored summary's host-specific fields to describe this host.
fn sanitize_summary_for_host(summary: &mut serde_json::Map<String, Value>, id: &str, cwd: &str) {
    if let Some(info_obj) = summary.get_mut("info").and_then(Value::as_object_mut) {
        info_obj.insert("id".to_string(), Value::String(id.to_string()));
        info_obj.insert("cwd".to_string(), Value::String(cwd.to_string()));
    }
    summary.insert(
        "chat_format_version".to_string(),
        json!(crate::session::persistence::CHAT_FORMAT_VERSION),
    );
    summary.insert("git_remotes".to_string(), json!([]));
    for field in [
        "prompt_display_cwd",
        "source_workspace_dir",
        "git_root_dir",
        "head_commit",
        "head_branch",
        "worktree_label",
        "request_id",
    ] {
        summary.remove(field);
    }
    set_or_remove(
        summary,
        "grok_home",
        crate::session::persistence::grok_home_string(),
    );
    set_or_remove(
        summary,
        "sandbox_profile",
        xai_grok_sandbox::configured_profile_name().map(String::from),
    );
}

fn set_or_remove(obj: &mut serde_json::Map<String, Value>, key: &str, value: Option<String>) {
    match value {
        Some(v) => {
            obj.insert(key.to_string(), Value::String(v));
        }
        None => {
            obj.remove(key);
        }
    }
}

/// Assemble the allowlisted columns in memory. The journal owner publishes
/// them together so a failed attempt cannot look like a finished import.
fn write_import(
    dir: &Path,
    state: &std::collections::HashMap<String, Value>,
    updates: &[Value],
    session_id: &str,
) -> io::Result<()> {
    let mut columns = Vec::new();
    if !updates.is_empty() {
        let mut bytes = Vec::new();
        for update in updates {
            serde_json::to_writer(&mut bytes, update)?;
            bytes.push(b'\n');
        }
        columns.push((st::UPDATES_FILE.to_owned(), bytes));
    }
    for &(column, rel) in COLUMNS {
        let Some(value) = state.get(column) else {
            continue;
        };
        let bytes = if rel == st::USAGE_FILE {
            let mut usage = crate::session::usage_file::SessionUsageFile::deserialize(value)?;
            usage.session_id = session_id.to_owned();
            serde_json::to_vec(&usage)?
        } else {
            serde_json::to_vec(value)?
        };
        columns.push((rel.to_owned(), bytes));
    }
    st::journal_v2::import(dir, columns)
}

/// Both state and updates use the same cwd hint and id fallback. Only an
/// absent publication permits fallback. A damaged publication is an error.
pub(super) async fn open_snapshot(
    id: &str,
    cwd: &str,
) -> Result<Option<SessionTranscriptReader>, acp::Error> {
    st::journal_v2::validate_lookup_id(id)
        .map_err(|_| acp::Error::invalid_params().data("invalid sessionId"))?;
    let info = crate::session::info::Info {
        id: acp::SessionId::new(id.to_owned()),
        cwd: cwd.to_owned(),
    };
    let dir = crate::session::persistence::session_dir(&info);
    tokio::task::spawn_blocking(move || -> io::Result<Option<_>> {
        match SessionTranscriptReader::open(&dir) {
            Ok(reader) => return Ok(Some(reader)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let root = dir
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("missing session root"))?;
        let Some(found) =
            crate::session::persistence::find_persisted_session_dir_by_id_in_root_result(
                &info.id.to_string(),
                root,
            )?
        else {
            return Ok(None);
        };
        SessionTranscriptReader::open(&found).map(Some)
    })
    .await
    .map_err(|e| acp::Error::internal_error().data(e.to_string()))?
    .map_err(|e| acp::Error::internal_error().data(e.to_string()))
}

#[cfg(test)]
pub(super) fn test_summary(id: &str, cwd: &str) -> Value {
    serde_json::to_value(crate::session::storage::search_content::test_summary(
        id, cwd, "test",
    ))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_summary_for_host_rewrites_host_fields() {
        let mut summary = json!({
            "info": { "id": "s1", "cwd": "/remote/host/work" },
            "chat_format_version": 0,
            "prompt_display_cwd": "/remote/host/work",
            "source_workspace_dir": "/remote/host",
            "git_root_dir": "/remote/host/repo",
            "git_remotes": ["origin"],
            "head_commit": "deadbeef",
            "head_branch": "feature",
            "worktree_label": "wt",
            "request_id": "req-1",
        })
        .as_object()
        .unwrap()
        .clone();

        sanitize_summary_for_host(&mut summary, "s-new", "/local/work");

        let info = summary.get("info").and_then(Value::as_object);
        assert_eq!(info.and_then(|i| i.get("id")), Some(&json!("s-new")));
        assert_eq!(info.and_then(|i| i.get("cwd")), Some(&json!("/local/work")));
        assert_eq!(
            summary.get("chat_format_version"),
            Some(&json!(crate::session::persistence::CHAT_FORMAT_VERSION))
        );
        assert_eq!(summary.get("git_remotes"), Some(&json!([])));
        for gone in [
            "prompt_display_cwd",
            "source_workspace_dir",
            "git_root_dir",
            "head_commit",
            "head_branch",
            "worktree_label",
            "request_id",
        ] {
            assert!(!summary.contains_key(gone), "{gone} should be dropped");
        }
    }

    #[test]
    fn write_import_writes_columns_updates_and_drops_stale_chat() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = &tmp.path().join("sessions-v2").join("cwd").join("s1");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("chat_history.jsonl"), b"stale cache").unwrap();
        // A column left by a failed prior import that the new payload omits.
        std::fs::write(dir.join("signals.json"), b"{\"stale\":true}").unwrap();

        let mut state = std::collections::HashMap::new();
        state.insert("summary".to_string(), test_summary("s1", "/work"));
        state.insert("plan".to_string(), json!({ "items": [] }));
        state.insert("goal".to_string(), json!({ "active": false }));
        let updates = vec![
            json!({ "method": "session/update", "params": { "sessionId":"s1","update":{
                "sessionUpdate":"user_message_chunk","content":{"type":"text","text":"question"}
            }} }),
            json!({ "method": "session/update", "params": { "sessionId":"s1","update":{
                "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answer"}
            }} }),
        ];

        write_import(dir, &state, &updates, "s1").unwrap();

        #[cfg(unix)]
        assert_eq!(
            crate::test_support::unix_mode(dir),
            0o700,
            "imported session dir must be owner-only"
        );
        let reader = SessionTranscriptReader::open(dir).unwrap();
        assert_eq!(reader.summary().unwrap().info.id.to_string(), "s1");
        assert_eq!(reader.bytes(st::PLAN_FILE).unwrap(), br#"{"items":[]}"#);
        assert_eq!(
            reader.bytes(st::GOAL_STATE_FILE).unwrap(),
            br#"{"active":false}"#
        );
        assert_eq!(
            std::str::from_utf8(reader.bytes(st::UPDATES_FILE).unwrap())
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert_eq!(reader.chat_history().unwrap().len(), 2);
        assert!(
            reader.bytes(st::SIGNALS_FILE).is_none(),
            "stale sidecar from a failed attempt must not leak into the publication"
        );
    }

    #[tokio::test]
    async fn import_rpc_publishes_once_and_state_ignores_decoy_summary() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let id = uuid::Uuid::new_v4().to_string();
        let cwd = "/work";
        let request = |method: &'static str, params: Value| {
            let raw = serde_json::value::to_raw_value(&params).unwrap();
            acp::ExtRequest::new(method, std::sync::Arc::from(raw))
        };
        let import = request(
            "x.ai/session/import",
            json!({
                "sessionId":id, "cwd":cwd, "state":{"summary":test_summary("other-id", "/remote"), "signals":{"first":true}}
            }),
        );
        let first = handle_import(&import).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(first.0.get()).unwrap(),
            json!({"imported":true})
        );
        let reader = open_snapshot(&id, cwd).await.unwrap().unwrap();
        assert!(reader.accepted_cut().is_some());
        let info = reader.summary().unwrap().info;
        let dir = crate::session::persistence::session_dir(&info);
        std::fs::write(dir.join(st::SUMMARY_FILE), b"stale summary").unwrap();
        let second = handle_import(&import).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(second.0.get()).unwrap(),
            json!({"imported":false})
        );
        let state = request("x.ai/session/state", json!({"sessionId":id, "cwd":cwd}));
        let response = handle_state(&state).await.unwrap();
        let state: Value = serde_json::from_str(response.0.get()).unwrap();
        assert_eq!(state.pointer("/summary/info/id"), Some(&json!(id)));
        assert_eq!(state.pointer("/summary/info/cwd"), Some(&json!(cwd)));
        assert_eq!(state.pointer("/signals/first"), Some(&json!(true)));
        assert!(reader.is_current().unwrap());
    }

    #[tokio::test]
    async fn uppercase_legacy_uuid_can_be_read_but_cannot_name_a_new_writer() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let id = "ABCDEF01-2345-6789-ABCD-EF0123456789";
        let cwd = "/legacy";
        let dir = home
            .path()
            .join("sessions")
            .join(xai_grok_config::encode_cwd_dirname(cwd))
            .join(id);
        std::fs::create_dir_all(&dir).unwrap();
        crate::session::storage::search_content::write_test_summary(&dir, id, cwd);
        let raw = serde_json::value::to_raw_value(&json!({
            "sessionId":id, "cwd":cwd, "state":{"summary":test_summary(id, cwd)}
        }))
        .unwrap();
        let request = acp::ExtRequest::new("x.ai/session/state", std::sync::Arc::from(raw.clone()));
        let response = handle_state(&request).await.unwrap();
        let state: Value = serde_json::from_str(response.0.get()).unwrap();
        assert_eq!(state.pointer("/summary/info/id"), Some(&json!(id)));

        let request = acp::ExtRequest::new("x.ai/session/import", std::sync::Arc::from(raw));
        assert!(handle_import(&request).await.is_err());
        assert!(!home.path().join("sessions-v2").exists());
    }

    #[tokio::test]
    async fn deleted_id_and_invalid_summary_do_not_publish_an_import() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let id = uuid::Uuid::new_v4().to_string();
        let cwd = "/work";
        let request = |summary: Value| {
            let raw = serde_json::value::to_raw_value(&json!({
                "sessionId":id, "cwd":cwd, "state":{"summary":summary}
            }))
            .unwrap();
            acp::ExtRequest::new("x.ai/session/import", std::sync::Arc::from(raw))
        };
        assert!(handle_import(&request(json!({}))).await.is_err());
        crate::session::tombstone::mark_deleted(&id).unwrap();
        assert!(
            handle_import(&request(test_summary(&id, cwd)))
                .await
                .is_err()
        );
        assert!(open_snapshot(&id, cwd).await.unwrap().is_none());
    }

    #[test]
    fn write_import_restamps_usage_session_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = &tmp
            .path()
            .join("sessions-v2")
            .join("cwd")
            .join("imported-id");
        let mut state = std::collections::HashMap::new();
        state.insert("summary".to_string(), test_summary("imported-id", "/work"));
        state.insert(
            "usage".to_string(),
            json!({
                "sessionId": "source-id",
                "session": { "inputTokens": 10, "turnCount": 1 },
                "turns": [{ "turnNumber": 1, "inputTokens": 10 }]
            }),
        );
        write_import(dir, &state, &[], "imported-id").unwrap();
        let usage: crate::session::usage_file::SessionUsageFile = serde_json::from_slice(
            SessionTranscriptReader::open(dir)
                .unwrap()
                .bytes(st::USAGE_FILE)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(usage.session_id, "imported-id");
        assert_eq!(usage.session.input_tokens, 10);
    }
}
