//! `x.ai/session/updates`: returns a session's updates in a single response, with the dead branches left by rewinds filtered out.
//! Supports optional pagination (`offset`, `limit`) for large sessions.
//!
//! ## Usage
//!
//! ```json
//! // Full session (default)
//! { "sessionId": "...", "cwd": "/path" }
//! → { "updates": [...], "totalCount": 3000, "hasMore": false }
//!
//! // Paginated
//! { "sessionId": "...", "cwd": "/path", "offset": 0, "limit": 500 }
//! → { "updates": [...], "totalCount": 3000, "hasMore": true }
//!
//! // Tail (most recent N updates)
//! { "sessionId": "...", "cwd": "/path", "offset": -100 }
//! → { "updates": [...], "totalCount": 3000, "hasMore": false }
//!
//! // Tail by user-message turns
//! { "sessionId": "...", "cwd": "/path", "turnIndex": 2 }
//! → { "updates": [...], "totalCount": 3000, "hasMore": true, "promptStarts": [...] }
//! ```
//!
//! Negative `offset` counts from the end: `-100` means "last 100 updates".
//! `turnIndex` slices by user-message turn boundaries instead of raw count.
//!
//! Each element in the `updates` array is the full JSONL storage envelope (`timestamp`, `method`, `params`), not just the inner notification params.
//! Clients parse the `method` field to tell the update type (`"session/update"` for ACP, `"_x.ai/session/update"` for xAI extensions).
//! The notification payload is in `params`.
//!
//! Metadata columns and cross-host import live in [`crate::extensions::session_state`].

use agent_client_protocol as acp;

use super::ExtResult;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    session_id: String,
    cwd: String,
    /// Negative offset counts from the end (`-100` means the last 100).
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
    /// Deliver updates as chunked notifications instead of a JSON array.
    #[serde(default)]
    stream: bool,
    /// Updates per chunk notification (default 64). Only used with `stream`.
    #[serde(default)]
    chunk_size: Option<usize>,
    /// Tail by user-message-turn count instead of raw update count.
    #[serde(default)]
    turn_index: Option<usize>,
    /// Routing metadata, forwarded to chunk notifications so the gateway can route them to the requesting client.
    #[serde(default, rename = "_meta")]
    meta: Option<crate::extensions::routing::RequestMeta>,
}

const DEFAULT_CHUNK_SIZE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageBounds {
    start: usize,
    end: usize,
}

fn page_bounds(request: &Request, total_count: usize) -> PageBounds {
    let start = match request.offset {
        Some(off) if off < 0 => (total_count as i64 + off).max(0) as usize,
        Some(off) => (off as usize).min(total_count),
        None => 0,
    };
    let end = match request.limit {
        Some(lim) => start.saturating_add(lim).min(total_count),
        None => total_count,
    };
    PageBounds { start, end }
}

fn response_from_page<T: AsRef<str>>(
    page: &[T],
    total_count: usize,
    has_more: bool,
    prompt_starts: &[usize],
) -> ExtResult {
    let last_event_id = extract_last_event_id(page);

    let page_len = page.len();
    let data_len: usize = page.iter().map(|l| l.as_ref().len()).sum();
    let commas = page_len.saturating_sub(1);
    let mut buf = String::with_capacity(data_len + commas + 120);

    buf.push_str(r#"{"updates":["#);
    for (i, line) in page.iter().enumerate() {
        if i > 0 {
            buf.push(',');
        }
        buf.push_str(line.as_ref());
    }
    buf.push_str(r#"],"totalCount":"#);
    buf.push_str(&total_count.to_string());
    buf.push_str(r#","hasMore":"#);
    buf.push_str(if has_more { "true" } else { "false" });
    if let Some(ref eid) = last_event_id {
        buf.push_str(r#","lastEventId":"#);
        buf.push_str(&serde_json::to_string(eid).unwrap_or_default());
    }
    append_prompt_starts(&mut buf, prompt_starts);
    buf.push('}');

    serde_json::value::RawValue::from_string(buf)
        .map(|raw| acp::ExtResponse::new(std::sync::Arc::from(raw)))
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))
}

/// Extract `_meta.eventId` from the last line that has one (reverse scan).
fn extract_last_event_id<T: AsRef<str>>(lines: &[T]) -> Option<String> {
    use crate::session::storage::{RawLinePeek, RawParamsPeek};

    for line in lines.iter().rev() {
        let line = line.as_ref();
        if !line.contains("eventId") {
            continue;
        }
        let Ok(env) = serde_json::from_str::<RawLinePeek<'_>>(line) else {
            continue;
        };
        let Some(raw_params) = env.params.map(|p| p.get()) else {
            continue;
        };
        let Ok(pp) = serde_json::from_str::<RawParamsPeek<'_>>(raw_params) else {
            continue;
        };
        let Some(meta_raw) = pp.meta else { continue };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(meta_raw.get()) else {
            continue;
        };
        if let Some(eid) = meta.get("eventId").and_then(|v| v.as_str()) {
            return Some(eid.to_string());
        }
    }
    None
}

/// Send updates as chunked `_x.ai/session/updates/chunk` notifications.
/// Injects routing metadata when `target_client_id` is set.
fn send_streamed_chunks<T: AsRef<str>>(
    gateway: &xai_acp_lib::AcpAgentGatewaySender,
    session_id: &str,
    lines: &[T],
    chunk_size: usize,
    target_client_id: &crate::extensions::routing::TargetClientId,
) {
    use crate::extensions::routing::inject_routing_meta;

    let total_chunks = lines.len().div_ceil(chunk_size);

    for (chunk_idx, chunk) in lines.chunks(chunk_size).enumerate() {
        let done = chunk_idx + 1 == total_chunks;

        let updates: Vec<&serde_json::value::RawValue> = chunk
            .iter()
            .filter_map(|l| serde_json::from_str::<&serde_json::value::RawValue>(l.as_ref()).ok())
            .collect();

        let mut params = serde_json::json!({
            "sessionId": session_id,
            "index": chunk_idx,
            "updates": updates,
            "done": done,
        });

        inject_routing_meta(&mut params, target_client_id);

        if let Ok(raw) = serde_json::value::to_raw_value(&params) {
            gateway.forward_fire_and_forget(acp::ExtNotification::new(
                "x.ai/session/updates/chunk",
                std::sync::Arc::from(raw),
            ));
        }
    }
}

/// Tail, bulk and streamed reads all select from one immutable snapshot.
pub async fn handle(
    args: &acp::ExtRequest,
    gateway: &xai_acp_lib::AcpAgentGatewaySender,
) -> ExtResult {
    let _timer = crate::instrumentation_timer!("session.ext.bulk_updates");

    let request: Request = serde_json::from_str(args.params.get())
        .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;

    let target_client_id = request
        .meta
        .as_ref()
        .map(|m| m.client_id.clone())
        .unwrap_or_default();

    let snapshot = super::session_state::open_snapshot(&request.session_id, &request.cwd).await?;
    let Some(snapshot) = snapshot else {
        if request.stream {
            return streamed_metadata_response(0, None, 0, &[]);
        }
        return empty_response(0);
    };
    let (live_lines, prompt_starts) = snapshot
        .lines_with_prompt_starts()
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
    let total_count = live_lines.len();

    // turn_index with rewinds: resolve start from prompt boundaries
    let (bounds, has_more) = if let Some(tail_n) = request
        .turn_index
        .filter(|&n| n > 0)
        .filter(|_| request.offset.is_none())
    {
        let start = if tail_n >= prompt_starts.len() {
            0
        } else {
            prompt_starts
                .len()
                .checked_sub(tail_n)
                .and_then(|i| prompt_starts.get(i).copied())
                .unwrap_or(0)
        };
        let end = match request.limit {
            Some(lim) => start.saturating_add(lim).min(total_count),
            None => total_count,
        };
        (PageBounds { start, end }, start > 0)
    } else {
        let b = page_bounds(&request, total_count);
        (b, b.end < total_count)
    };
    let Some(page) = live_lines.get(bounds.start..bounds.end) else {
        return Err(acp::Error::internal_error().data("page bounds out of range"));
    };

    if request.stream {
        let chunk_size = request.chunk_size.unwrap_or(DEFAULT_CHUNK_SIZE).max(1);
        let last_event_id = extract_last_event_id(page);
        let chunk_count = page.len().div_ceil(chunk_size);
        send_streamed_chunks(
            gateway,
            &request.session_id,
            page,
            chunk_size,
            &target_client_id,
        );
        return streamed_metadata_response(
            total_count,
            last_event_id.as_deref(),
            chunk_count,
            &prompt_starts,
        );
    }

    response_from_page(page, total_count, has_more, &prompt_starts)
}

fn append_prompt_starts(buf: &mut String, prompt_starts: &[usize]) {
    buf.push_str(r#","promptStarts":["#);
    for (i, idx) in prompt_starts.iter().enumerate() {
        if i > 0 {
            buf.push(',');
        }
        buf.push_str(&idx.to_string());
    }
    buf.push(']');
}

fn streamed_metadata_response(
    total_count: usize,
    last_event_id: Option<&str>,
    chunk_count: usize,
    prompt_starts: &[usize],
) -> ExtResult {
    let mut json = format!(r#"{{"totalCount":{total_count},"chunkCount":{chunk_count}"#,);
    if let Some(eid) = last_event_id {
        json.push_str(r#","lastEventId":"#);
        json.push_str(&serde_json::to_string(eid).unwrap_or_default());
    }
    append_prompt_starts(&mut json, prompt_starts);
    json.push('}');
    serde_json::value::RawValue::from_string(json)
        .map(|raw| acp::ExtResponse::new(std::sync::Arc::from(raw)))
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))
}

fn empty_response(total_count: usize) -> ExtResult {
    let json =
        format!(r#"{{"updates":[],"totalCount":{total_count},"hasMore":false,"promptStarts":[]}}"#);
    let raw = serde_json::value::RawValue::from_string(json)
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
    Ok(acp::ExtResponse::new(std::sync::Arc::from(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publish(dir: &std::path::Path, id: &str, cwd: &str, lines: String) {
        let summary = super::super::session_state::test_summary(id, cwd);
        crate::session::storage::journal_v2::import(
            dir,
            vec![
                ("summary.json".into(), serde_json::to_vec(&summary).unwrap()),
                ("updates.jsonl".into(), lines.into_bytes()),
            ],
        )
        .unwrap();
    }

    fn numbered_updates(id: &str, count: usize) -> String {
        let mut lines = String::new();
        for seq in 1..=count {
            let update = serde_json::json!({
                "timestamp":seq, "method":"session/update",
                "params": {"seq":seq, "sessionId":id, "update": {
                    "sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"reply"}
                }}
            });
            lines.push_str(&update.to_string());
            lines.push('\n');
        }
        lines
    }

    fn parse_response(response: acp::ExtResponse) -> serde_json::Value {
        serde_json::from_str(response.0.get()).unwrap()
    }

    fn dummy_gateway() -> xai_acp_lib::AcpAgentGatewaySender {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        xai_acp_lib::AcpAgentGatewaySender::new(tx)
    }

    fn make_request(
        session_id: &str,
        cwd: &str,
        offset: Option<i64>,
        limit: Option<usize>,
    ) -> acp::ExtRequest {
        let mut map = serde_json::Map::new();
        map.insert(
            "sessionId".to_string(),
            serde_json::Value::String(session_id.to_string()),
        );
        map.insert(
            "cwd".to_string(),
            serde_json::Value::String(cwd.to_string()),
        );
        if let Some(offset) = offset {
            map.insert("offset".to_string(), serde_json::json!(offset));
        }
        if let Some(limit) = limit {
            map.insert("limit".to_string(), serde_json::json!(limit));
        }

        let raw = serde_json::value::to_raw_value(&serde_json::Value::Object(map)).unwrap();
        acp::ExtRequest::new("x.ai/session/updates", std::sync::Arc::from(raw))
    }

    #[tokio::test]
    async fn handle_tail_request_matches_expected_tail_window() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "tail-equivalence";
        let session_info = crate::session::info::Info {
            id: acp::SessionId::new(session_id),
            cwd: cwd.clone(),
        };
        let session_dir = crate::session::persistence::session_dir(&session_info);
        publish(
            &session_dir,
            session_id,
            &cwd,
            numbered_updates(session_id, 6),
        );

        let gw = dummy_gateway();
        let response = handle(&make_request(session_id, &cwd, Some(-3), Some(2)), &gw)
            .await
            .unwrap();
        let json = parse_response(response);

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(6)));
        assert_eq!(json.get("hasMore"), Some(&serde_json::json!(true)));
        let Some(updates) = json.get("updates").and_then(|v| v.as_array()) else {
            panic!("expected updates array: {json}");
        };
        assert_eq!(updates.len(), 2);
        assert_eq!(
            json.pointer("/updates/0/params/seq"),
            Some(&serde_json::json!(4))
        );
        assert_eq!(
            json.pointer("/updates/1/params/seq"),
            Some(&serde_json::json!(5))
        );
    }

    #[tokio::test]
    async fn handle_tail_request_with_rewind_returns_only_live_timeline() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "tail-rewind-filter";
        let session_info = crate::session::info::Info {
            id: acp::SessionId::new(session_id),
            cwd: cwd.clone(),
        };
        let session_dir = crate::session::persistence::session_dir(&session_info);
        publish(&session_dir,session_id,&cwd,
            [
                r#"{"timestamp":1,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"first"}}}}"#,
                r#"{"timestamp":2,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"resp1"}}}}"#,
                r#"{"timestamp":3,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"dead-branch"}}}}"#,
                r#"{"timestamp":4,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"dead-resp"}}}}"#,
                r#"{"timestamp":5,"method":"_x.ai/session/update","params":{"sessionId":"s","update":{"sessionUpdate":"rewind_marker","target_prompt_index":1}}}"#,
                r#"{"timestamp":6,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"replacement"}}}}"#,
                r#"{"timestamp":7,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replacement-resp"}}}}"#,
            ]
            .join("\n")
                + "\n",
        );

        let gw = dummy_gateway();
        let response = handle(&make_request(session_id, &cwd, Some(-3), None), &gw)
            .await
            .unwrap();
        let json = parse_response(response);
        let Some(updates) = json.get("updates").and_then(|v| v.as_array()) else {
            panic!("expected updates array: {json}");
        };
        let rendered = serde_json::to_string(updates).unwrap();

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(4)));
        assert_eq!(updates.len(), 3);
        assert!(!rendered.contains("dead-branch"));
        assert!(!rendered.contains("dead-resp"));
        assert!(rendered.contains("replacement"));
        assert!(rendered.contains("replacement-resp"));
    }

    /// A subagent whose cwd differs from the caller's must resolve by id, not by the caller's parent cwd.
    #[tokio::test]
    async fn handle_falls_back_to_id_lookup_for_divergent_cwd() {
        // The transcript lives under the subagent's own cwd
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let child_cwd_tmp = tempfile::TempDir::new().unwrap();
        let child_cwd = child_cwd_tmp.path().to_string_lossy().to_string();
        // The caller only knows the parent cwd
        let parent_cwd_tmp = tempfile::TempDir::new().unwrap();
        let parent_cwd = parent_cwd_tmp.path().to_string_lossy().to_string();

        let session_id = "divergent-cwd-fallback-019f19fe07ea";
        let child_info = crate::session::info::Info {
            id: acp::SessionId::new(session_id),
            cwd: child_cwd.clone(),
        };
        let child_dir = crate::session::persistence::session_dir(&child_info);
        publish(
            &child_dir,
            session_id,
            &child_cwd,
            numbered_updates(session_id, 2),
        );

        // Sanity: the parent-cwd path must not exist (else the test is moot).
        let parent_info = crate::session::info::Info {
            id: acp::SessionId::new(session_id),
            cwd: parent_cwd.clone(),
        };
        assert!(!crate::session::persistence::session_dir(&parent_info).exists());

        let gw = dummy_gateway();
        let response = handle(&make_request(session_id, &parent_cwd, None, None), &gw)
            .await
            .unwrap();
        let json = parse_response(response);

        assert_eq!(
            json.get("totalCount"),
            Some(&serde_json::json!(2)),
            "id fallback should resolve the divergent-cwd transcript"
        );
        assert_eq!(
            json.get("updates")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(2)
        );
    }

    fn capturing_gateway() -> (
        xai_acp_lib::AcpAgentGatewaySender,
        tokio::sync::mpsc::UnboundedReceiver<xai_acp_lib::AcpClientMessage>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (xai_acp_lib::AcpAgentGatewaySender::new(tx), rx)
    }

    fn make_stream_request(
        session_id: &str,
        cwd: &str,
        stream: bool,
        chunk_size: Option<usize>,
        offset: Option<i64>,
    ) -> acp::ExtRequest {
        let mut map = serde_json::Map::new();
        map.insert("sessionId".into(), serde_json::json!(session_id));
        map.insert("cwd".into(), serde_json::json!(cwd));
        map.insert("stream".into(), serde_json::json!(stream));
        if let Some(cs) = chunk_size {
            map.insert("chunkSize".into(), serde_json::json!(cs));
        }
        if let Some(off) = offset {
            map.insert("offset".into(), serde_json::json!(off));
        }
        let raw = serde_json::value::to_raw_value(&serde_json::Value::Object(map)).unwrap();
        acp::ExtRequest::new("x.ai/session/updates", std::sync::Arc::from(raw))
    }

    fn extract_chunk_params(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<xai_acp_lib::AcpClientMessage>,
    ) -> Vec<serde_json::Value> {
        let mut chunks = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let xai_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
                let params: serde_json::Value =
                    serde_json::from_str(args.request.params.get()).unwrap();
                chunks.push(params);
                let _ = args.response_tx.send(Ok(()));
            }
        }
        chunks
    }

    #[tokio::test]
    async fn stream_sends_correct_chunks() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "stream-chunks";
        let session_dir = crate::session::persistence::session_dir(&crate::session::info::Info {
            id: acp::SessionId::new(session_id),
            cwd: cwd.clone(),
        });
        publish(
            &session_dir,
            session_id,
            &cwd,
            numbered_updates(session_id, 5),
        );

        let (gw, mut rx) = capturing_gateway();
        let response = handle(
            &make_stream_request(session_id, &cwd, true, Some(2), None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(5)));
        assert_eq!(json.get("chunkCount"), Some(&serde_json::json!(3)));
        assert!(json.get("updates").is_none());

        let chunks = extract_chunk_params(&mut rx);
        assert_eq!(chunks.len(), 3);
        let [c0, c1, c2] = chunks.as_slice() else {
            panic!("expected three chunks: {chunks:?}");
        };
        assert_eq!(c0.get("index"), Some(&serde_json::json!(0)));
        assert_eq!(
            c0.get("updates")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(2)
        );
        assert_eq!(c0.get("done"), Some(&serde_json::json!(false)));
        assert_eq!(c1.get("index"), Some(&serde_json::json!(1)));
        assert_eq!(
            c1.get("updates")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(2)
        );
        assert_eq!(c1.get("done"), Some(&serde_json::json!(false)));
        assert_eq!(c2.get("index"), Some(&serde_json::json!(2)));
        assert_eq!(
            c2.get("updates")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(1)
        );
        assert_eq!(c2.get("done"), Some(&serde_json::json!(true)));
    }

    #[tokio::test]
    async fn stream_empty_session_returns_metadata_shape() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "stream-empty";

        let (gw, mut rx) = capturing_gateway();
        let response = handle(
            &make_stream_request(session_id, &cwd, true, None, None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(0)));
        assert_eq!(json.get("chunkCount"), Some(&serde_json::json!(0)));
        assert!(json.get("updates").is_none());

        let chunks = extract_chunk_params(&mut rx);
        assert_eq!(chunks.len(), 0);
    }

    fn make_turn_index_request(
        session_id: &str,
        cwd: &str,
        turn_index: usize,
        offset: Option<i64>,
        limit: Option<usize>,
    ) -> acp::ExtRequest {
        let mut map = serde_json::Map::new();
        map.insert("sessionId".into(), serde_json::json!(session_id));
        map.insert("cwd".into(), serde_json::json!(cwd));
        map.insert("turnIndex".into(), serde_json::json!(turn_index));
        if let Some(off) = offset {
            map.insert("offset".into(), serde_json::json!(off));
        }
        if let Some(lim) = limit {
            map.insert("limit".into(), serde_json::json!(lim));
        }
        let raw = serde_json::value::to_raw_value(&serde_json::Value::Object(map)).unwrap();
        acp::ExtRequest::new("x.ai/session/updates", std::sync::Arc::from(raw))
    }

    fn user_chunk(text: &str) -> String {
        format!(
            r#"{{"timestamp":0,"method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"user_message_chunk","content":{{"type":"text","text":"{text}"}}}}}}}}"#
        )
    }

    fn agent_chunk(text: &str) -> String {
        format!(
            r#"{{"timestamp":0,"method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{text}"}}}}}}}}"#
        )
    }

    fn xai_rewind(target: usize) -> String {
        format!(
            r#"{{"timestamp":0,"method":"_x.ai/session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"rewind_marker","target_prompt_index":{target}}}}}}}"#
        )
    }

    fn write_session(session_id: &str, cwd: &str, lines: &[String]) {
        let session_info = crate::session::info::Info {
            id: acp::SessionId::new(session_id),
            cwd: cwd.to_string(),
        };
        let session_dir = crate::session::persistence::session_dir(&session_info);
        publish(&session_dir, session_id, cwd, lines.join("\n") + "\n");
    }

    #[tokio::test]
    async fn stream_and_tail_match_after_branch_move_and_writer_takeover() {
        use crate::session::storage::{
            SessionUpdateEnvelope, StorageAdapter, jsonl::JsonlStorageAdapter,
        };
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let info = crate::session::info::Info {
            id: acp::SessionId::new("s"),
            cwd: "/work".into(),
        };
        let adapter = JsonlStorageAdapter::with_root(home.path().to_owned());
        adapter
            .init_session(&info, crate::session::persistence::default_model_id())
            .await
            .unwrap();
        for line in [user_chunk("dead"), agent_chunk("discarded")] {
            let update = SessionUpdateEnvelope::from_str(&line).unwrap();
            adapter.append_update(&info, &update).await.unwrap();
        }
        let previous = adapter.sync_and_pin(&info).await.unwrap();
        adapter.close_writer(&info).await.unwrap();
        adapter.open_writer(&info).await.unwrap();
        let expected = xai_chat_state::CompactionSnapshot::of(&previous.chat_history().unwrap());
        adapter
            .checked_replace(&info, expected, Vec::new(), Some(0))
            .await
            .unwrap();
        for line in [
            user_chunk("live"),
            agent_chunk("answer"),
            r#"{"method":"_x.ai/session/update","params":{"sessionId":"s","_meta":{"eventId":"last-live"},"update":{"sessionUpdate":"memory_flush_started"}}}"#.to_string(),
        ] {
            let update = SessionUpdateEnvelope::from_str(&line).unwrap();
            adapter.append_update(&info, &update).await.unwrap();
        }
        let current = adapter.sync_and_pin(&info).await.unwrap();
        assert_ne!(previous.active_segment(), current.active_segment());
        let (gw, mut rx) = capturing_gateway();
        let tail = parse_response(
            handle(&make_request("s", &info.cwd, Some(-2), None), &gw)
                .await
                .unwrap(),
        );
        let streamed = parse_response(
            handle(
                &make_stream_request("s", &info.cwd, true, Some(1), Some(-2)),
                &gw,
            )
            .await
            .unwrap(),
        );
        for response in [&tail, &streamed] {
            assert_eq!(response.get("totalCount"), Some(&serde_json::json!(3)));
            assert_eq!(
                response.get("lastEventId"),
                Some(&serde_json::json!("last-live"))
            );
            assert_eq!(response.get("promptStarts"), Some(&serde_json::json!([0])));
        }
        let chunks = extract_chunk_params(&mut rx);
        assert_eq!(chunks.len(), 2);
        let updates: Vec<_> = chunks
            .iter()
            .flat_map(|chunk| chunk.get("updates").unwrap().as_array().unwrap().iter())
            .collect();
        let [answer, flush] = updates.as_slice() else {
            panic!("expected two updates");
        };
        assert_eq!(
            answer.get("method"),
            Some(&serde_json::json!("session/update"))
        );
        assert_eq!(
            flush.get("method"),
            Some(&serde_json::json!("_x.ai/session/update"))
        );
        assert_eq!(tail.get("updates"), Some(&serde_json::json!(updates)));
        assert!(!tail.to_string().contains("discarded"));
    }

    #[tokio::test]
    async fn turn_index_returns_last_n_turns() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "tail-prompts-basic";

        // 3 turns, each one user chunk then one agent chunk
        let lines = vec![
            user_chunk("p1"),
            agent_chunk("r1"),
            user_chunk("p2"),
            agent_chunk("r2"),
            user_chunk("p3"),
            agent_chunk("r3"),
        ];
        write_session(session_id, &cwd, &lines);

        let gw = dummy_gateway();
        let response = handle(
            &make_turn_index_request(session_id, &cwd, 2, None, None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(6)));
        assert_eq!(json.get("hasMore"), Some(&serde_json::json!(true)));
        let Some(updates) = json.get("updates").and_then(|v| v.as_array()) else {
            panic!("expected updates array: {json}");
        };
        // The last 2 turns hold 4 updates (p2, r2, p3, r3)
        assert_eq!(updates.len(), 4);
        let rendered = serde_json::to_string(updates).unwrap();
        assert!(rendered.contains("p2"));
        assert!(rendered.contains("r3"));
        assert!(!rendered.contains("p1"));
        // promptStarts indexes into the full updates array
        let Some(ps) = json.get("promptStarts").and_then(|v| v.as_array()) else {
            panic!("expected promptStarts array: {json}");
        };
        assert_eq!(ps, &[0, 2, 4]);
    }

    #[tokio::test]
    async fn prompt_starts_match_rewind_on_adjacent_markers_and_host_chunks() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let session_id = "marked";
        let cwd = "/work";
        let marked = |meta: serde_json::Value| {
            let mut line: serde_json::Value = serde_json::from_str(&user_chunk("text")).unwrap();
            line.pointer_mut("/params/update")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("_meta".into(), meta);
            line.to_string()
        };
        write_session(
            session_id,
            cwd,
            &[
                marked(serde_json::json!({"promptIndex":0})),
                marked(serde_json::json!({"promptIndex":0})),
                marked(serde_json::json!({"promptIndex":1})),
                user_chunk("interjection"),
                marked(serde_json::json!({"promptIndex":2,"hostTurn":true})),
                agent_chunk("reply"),
            ],
        );
        let request = make_turn_index_request(session_id, cwd, 1, None, None);
        let response = parse_response(handle(&request, &dummy_gateway()).await.unwrap());
        assert_eq!(
            response.get("promptStarts"),
            Some(&serde_json::json!([0, 2]))
        );
        assert_eq!(
            response
                .get("updates")
                .and_then(|v| v.as_array())
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn turn_index_exceeding_turns_returns_all() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "tail-prompts-exceed";

        let lines = vec![
            user_chunk("p1"),
            agent_chunk("r1"),
            user_chunk("p2"),
            agent_chunk("r2"),
        ];
        write_session(session_id, &cwd, &lines);

        let gw = dummy_gateway();
        let response = handle(
            &make_turn_index_request(session_id, &cwd, 100, None, None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(4)));
        assert_eq!(json.get("hasMore"), Some(&serde_json::json!(false)));
        assert_eq!(
            json.get("updates")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(4)
        );
    }

    #[tokio::test]
    async fn turn_index_with_rewinds() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "tail-prompts-rewind";

        // Turn 1, Turn 2 (dead), rewind, Turn 2 (replacement), Turn 3
        let lines = vec![
            user_chunk("p1"),
            agent_chunk("r1"),
            user_chunk("dead"),
            agent_chunk("dead-r"),
            xai_rewind(1),
            user_chunk("p2-new"),
            agent_chunk("r2-new"),
            user_chunk("p3"),
            agent_chunk("r3"),
        ];
        write_session(session_id, &cwd, &lines);

        let gw = dummy_gateway();
        let response = handle(
            &make_turn_index_request(session_id, &cwd, 2, None, None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        // The live lines are p1, r1, p2-new, r2-new, p3, r3
        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(6)));
        assert_eq!(json.get("hasMore"), Some(&serde_json::json!(true)));
        let Some(updates) = json.get("updates").and_then(|v| v.as_array()) else {
            panic!("expected updates array: {json}");
        };
        // Last 2 turns: p2-new, r2-new, p3, r3
        assert_eq!(updates.len(), 4);
        let rendered = serde_json::to_string(updates).unwrap();
        assert!(!rendered.contains("dead"));
        assert!(rendered.contains("p2-new"));
        assert!(rendered.contains("p3"));
        // promptStarts is computed over the live lines
        let Some(ps) = json.get("promptStarts").and_then(|v| v.as_array()) else {
            panic!("expected promptStarts array: {json}");
        };
        assert_eq!(ps, &[0, 2, 4]);
    }

    #[tokio::test]
    async fn turn_index_ignored_when_offset_set() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "tail-prompts-offset-priority";

        let lines = vec![
            user_chunk("p1"),
            agent_chunk("r1"),
            user_chunk("p2"),
            agent_chunk("r2"),
            user_chunk("p3"),
            agent_chunk("r3"),
        ];
        write_session(session_id, &cwd, &lines);

        let gw = dummy_gateway();
        // With offset set, turnIndex is ignored and offset takes priority
        let response = handle(
            &make_turn_index_request(session_id, &cwd, 1, Some(-2), None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        assert_eq!(json.get("totalCount"), Some(&serde_json::json!(6)));
        // offset -2 selects the last 2 updates
        let Some(updates) = json.get("updates").and_then(|v| v.as_array()) else {
            panic!("expected updates array: {json}");
        };
        assert_eq!(updates.len(), 2);
    }

    #[tokio::test]
    async fn prompt_starts_included_in_regular_response() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "prompt-starts-regular";

        let lines = vec![
            user_chunk("p1"),
            agent_chunk("r1"),
            user_chunk("p2"),
            agent_chunk("r2"),
        ];
        write_session(session_id, &cwd, &lines);

        let gw = dummy_gateway();
        // Regular request (no turnIndex, no offset)
        let response = handle(&make_request(session_id, &cwd, None, None), &gw)
            .await
            .unwrap();
        let json = parse_response(response);

        let Some(ps) = json.get("promptStarts").and_then(|v| v.as_array()) else {
            panic!("expected promptStarts array: {json}");
        };
        assert_eq!(ps, &[0, 2]);
    }

    #[tokio::test]
    async fn prompt_starts_in_streamed_metadata() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
        let cwd_tmp = tempfile::TempDir::new().unwrap();
        let cwd = cwd_tmp.path().to_string_lossy().to_string();
        let session_id = "prompt-starts-stream";

        let lines = vec![
            user_chunk("p1"),
            agent_chunk("r1"),
            user_chunk("p2"),
            agent_chunk("r2"),
        ];
        write_session(session_id, &cwd, &lines);

        let (gw, mut rx) = capturing_gateway();
        let response = handle(
            &make_stream_request(session_id, &cwd, true, Some(64), None),
            &gw,
        )
        .await
        .unwrap();
        let json = parse_response(response);

        let Some(ps) = json.get("promptStarts").and_then(|v| v.as_array()) else {
            panic!("expected promptStarts array: {json}");
        };
        assert_eq!(ps, &[0, 2]);
        // Drain the chunks
        let _ = extract_chunk_params(&mut rx);
    }
}
