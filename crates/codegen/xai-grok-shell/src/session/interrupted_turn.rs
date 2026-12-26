//! Records, at session load, a turn the previous process never finished so it does not look like a silent stop.

use std::path::Path;

use crate::session::SessionTranscriptReader;
use crate::session::persistence::Summary;
use crate::session::storage::{SessionUpdate, SessionUpdateEnvelope, UPDATES_FILE};

/// `stop_reason` for a turn lost with its process; distinct from `error` and `cancelled` so trace consumers can tell them apart.
pub const INTERRUPTED_STOP_REASON: &str = "interrupted";

/// Transcript line and `turn_result.error` text.
pub const INTERRUPTED_MESSAGE: &str = "Grok stopped before this turn finished (the agent process exited or was restarted). Committed tool results were kept.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTurn {
    /// Trace turn number the previous process uploaded `metadata.json` under.
    pub trace_turn: u64,
    /// Prompt id of that turn; the `request_id` in its `metadata.json`.
    pub prompt_id: String,
    /// `ts` of the unclosed `turn_started`, when readable.
    pub started_at: Option<String>,
}

impl InterruptedTurn {
    pub(crate) fn model_reminder(&self) -> String {
        "The previous turn was interrupted (the system exited or was restarted). Work before this message may have been lost."
            .to_string()
    }

    /// Closes the turn on the replay rail so clients paint an end marker. Meta matches the actor's own emits so it stays cursor-addressable.
    pub(crate) fn turn_completed_update(
        &self,
        session_id: &agent_client_protocol::SessionId,
    ) -> crate::session::storage::SessionUpdate {
        let update = crate::session::turn_completion::build_turn_completed(
            self.prompt_id.clone(),
            serde_json::json!(INTERRUPTED_STOP_REASON),
            serde_json::json!(INTERRUPTED_MESSAGE),
            None,
            None,
            None,
        );
        let notification = crate::extensions::notification::SessionNotification {
            session_id: session_id.clone(),
            update,
            meta: Some(serde_json::json!({
                "eventId": crate::util::event_id::generate_event_id(&session_id.0),
                "agentTimestampMs": chrono::Utc::now().timestamp_millis(),
            })),
        };
        crate::session::storage::SessionUpdate::Xai(Box::new(notification))
    }

    /// `turn_result.json` for the trace turn whose `metadata.json` the dead process already uploaded.
    pub(crate) fn turn_result(&self) -> crate::upload::trace::TurnResultMetadata {
        crate::upload::trace::TurnResultMetadata {
            schema_version: crate::upload::trace::GCS_SCHEMA_VERSION,
            request_id: self.prompt_id.clone(),
            completed: false,
            stop_reason: Some(INTERRUPTED_STOP_REASON.to_string()),
            total_tokens: None,
            input_tokens: None,
            cached_input_tokens: None,
            output_tokens: None,
            error: Some(INTERRUPTED_MESSAGE.to_string()),
            finished_at: chrono::Utc::now().to_rfc3339(),
            signals: None,
            turn_delta: None,
            resolved_model: None,
            subagents_spawned: Vec::new(),
            start_prompt_mode: None,
            end_prompt_mode: None,
        }
    }
}

/// The durable terminal written through the owner suppresses future recovery.
/// A legacy event log is read only when the selected updates predate prompt ids.
pub(crate) fn detect_interrupted_turn(
    session_dir: &Path,
    summary: &Summary,
) -> Option<InterruptedTurn> {
    let reader = SessionTranscriptReader::open(session_dir).ok()?;
    let current = reader.summary().ok()?;
    if current.info.id != summary.info.id || current.request_id != summary.request_id {
        return None;
    }
    let prompt_id = current.request_id?;
    let trace_turn = current.next_trace_turn.checked_sub(1)?;
    let started_at = unfinished_prompt(
        reader.bytes(UPDATES_FILE).unwrap_or_default(),
        reader.bytes("events.jsonl"),
        &prompt_id,
    )?;
    Some(InterruptedTurn {
        trace_turn,
        prompt_id,
        started_at,
    })
}

fn unfinished_prompt(
    updates: &[u8],
    events: Option<&[u8]>,
    prompt_id: &str,
) -> Option<Option<String>> {
    let mut started = None;
    for line in std::str::from_utf8(updates).ok()?.lines().rev() {
        if !line.contains("turn_completed") && !line.contains("promptId") {
            continue;
        }
        match SessionUpdateEnvelope::from_str(line) {
            Ok(SessionUpdate::Xai(notification)) => {
                if let crate::extensions::notification::SessionUpdate::TurnCompleted {
                    prompt_id: closed,
                    ..
                } = &notification.update
                    && closed == prompt_id
                {
                    return None;
                }
            }
            Ok(SessionUpdate::Acp(notification)) => {
                let Some(meta) = notification.meta.as_ref() else {
                    continue;
                };
                let Some(id) = meta.get("promptId").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                if id != prompt_id {
                    continue;
                }
                let timestamp = meta
                    .get("turnStartMs")
                    .or_else(|| meta.get("agentTimestampMs"))
                    .and_then(serde_json::Value::as_i64)
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|time| time.to_rfc3339());
                started = Some(timestamp);
            }
            Err(_) => continue,
        }
    }
    started.or_else(|| open_turn_started_at(std::str::from_utf8(events?).ok()?))
}

/// `Some(ts)` when the last turn event in `tail` is a `turn_started`; `None` when it is a `turn_ended` or there is none.
fn open_turn_started_at(tail: &str) -> Option<Option<String>> {
    let mut open: Option<Option<String>> = None;
    for line in tail.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match event.get("type").and_then(serde_json::Value::as_str) {
            Some("turn_started") => {
                open = Some(
                    event
                        .get("ts")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                );
            }
            Some("turn_ended") => open = None,
            _ => {}
        }
    }
    open
}

#[test]
fn an_accepted_terminal_supersedes_an_unclosed_legacy_event() {
    let start = br#"{"type":"turn_started","ts":"legacy"}"#;
    let prompt = r#"{"method":"session/update","params":{"sessionId":"s","_meta":{"promptId":"p","turnStartMs":1000},"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"test"}}}}"#;
    assert!(unfinished_prompt(prompt.as_bytes(), None, "p").is_some());
    let turn = InterruptedTurn {
        trace_turn: 1,
        prompt_id: "p".to_owned(),
        started_at: None,
    };
    let update = turn.turn_completed_update(&agent_client_protocol::SessionId::new("s"));
    let envelope = SessionUpdateEnvelope::from_update(&update).unwrap();
    let closed = format!("{prompt}\n{}", serde_json::to_string(&envelope).unwrap());
    assert!(unfinished_prompt(closed.as_bytes(), Some(start), "p").is_none());
    assert_eq!(
        unfinished_prompt(&[], Some(start), "p"),
        Some(Some("legacy".to_owned()))
    );
}
