//! Session export for sharing via the remote session-sharing backend.
//!
//! Uses `updates.jsonl` (ACP SessionNotifications) as the source of truth, not `chat_history.jsonl` which is only for LLM API calls.

use crate::session::info::Info;
use crate::session::persistence::Summary;
use crate::session::storage::{JsonlStorageAdapter, PersistedData, SessionUpdate, StorageAdapter};
use agent_client_protocol as acp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
struct AcpJsonRpcNotification<'a> {
    method: &'static str,
    params: &'a acp::SessionNotification,
}

#[derive(Debug, Serialize)]
struct XaiJsonRpcNotification<'a> {
    method: &'static str,
    params: &'a crate::extensions::notification::SessionNotification,
}

const ACP_SESSION_UPDATE_METHOD: &str = "session/update";
const XAI_SESSION_UPDATE_METHOD: &str = "_x.ai/session/update";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedMessage {
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

impl ExportedMessage {
    pub fn from_notification(notification: &acp::SessionNotification) -> Self {
        let wrapper = AcpJsonRpcNotification {
            method: ACP_SESSION_UPDATE_METHOD,
            params: notification,
        };
        let content = serde_json::to_string(&wrapper).unwrap_or_else(|_| "{}".to_string());

        let timestamp = notification
            .meta
            .as_ref()
            .and_then(|m| m.get("timestamp"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        Self { content, timestamp }
    }

    pub(crate) fn from_xai_notification(
        notification: &crate::extensions::notification::SessionNotification,
    ) -> Self {
        let wrapper = XaiJsonRpcNotification {
            method: XAI_SESSION_UPDATE_METHOD,
            params: notification,
        };
        let content = serde_json::to_string(&wrapper).unwrap_or_else(|_| "{}".to_string());

        let timestamp = notification
            .meta
            .as_ref()
            .and_then(|m| m.get("timestamp"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        Self { content, timestamp }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_messages: Option<usize>,
    /// Parent session ID if this session was forked from another session
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Restart-stable logical agent. A new activation still mints `attempt_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,

    // --- Subagent-specific fields (all optional for backward compatibility) ---
    /// Session kind: "parent", "subagent", or "subagent_fork".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
    /// Subagent type (e.g., "general-purpose", "explore", "plan").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_persona: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_role: Option<String>,
    /// Effective context source ("new" or "resumed").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_context_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_depth: Option<u32>,
    /// Whether `title` was set by a manual rename; omitted when `None`.
    /// `ClearTitle` writes `Some(false)` so a merge-style backend drops a prior pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_is_manual: Option<bool>,
    /// Persisted session form latch (`kp-u4`, Ruling 8.1); omitted when `None`.
    #[serde(
        rename = "nativeFormLatch",
        alias = "native_form_latch",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub native_form_latch: Option<crate::session::persistence::NativeFormLatch>,
    /// Latch replace-safety P1 passthrough: the raw remote `nativeFormLatch` that did not parse, emitted under the
    /// same key. Only ever Some while `native_form_latch` is None (from_summary; apply_native_form_latch clears it),
    /// so the two never both serialize. Never read back: parsing a body fills `native_form_latch` only.
    #[serde(
        rename = "nativeFormLatch",
        skip_deserializing,
        skip_serializing_if = "Option::is_none"
    )]
    pub native_form_latch_raw: Option<serde_json::Value>,
}

impl ExportedMetadata {
    pub(crate) fn from_summary(summary: &Summary) -> Self {
        Self {
            title: summary.display_title_opt(),
            cwd: summary.info.cwd.clone(),
            model_id: Some(summary.current_model_id.0.to_string()),
            created_at: Some(summary.created_at.to_rfc3339()),
            updated_at: Some(summary.updated_at.to_rfc3339()),
            total_messages: Some(summary.num_messages),
            parent_session_id: summary.parent_session_id.clone(),
            agent_id: summary.agent_id.clone(),
            session_kind: None,
            subagent_type: None,
            subagent_persona: None,
            subagent_role: None,
            fork_context_source: None,
            subagent_depth: None,
            title_is_manual: summary.manual_title_opt().is_some().then_some(true),
            native_form_latch: summary.native_form_latch,
            native_form_latch_raw: summary
                .native_form_latch
                .is_none()
                .then(|| summary.native_form_latch_raw.clone())
                .flatten(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedSession {
    pub session_id: String,
    pub messages: Vec<ExportedMessage>,
    pub metadata: ExportedMetadata,
}

impl ExportedSession {
    pub(crate) fn from_persisted_data(info: &Info, data: &PersistedData) -> Self {
        let messages = Self::convert_updates(&data.updates);
        let metadata = ExportedMetadata::from_summary(&data.summary);

        Self {
            session_id: info.id.to_string(),
            messages,
            metadata,
        }
    }

    pub(crate) async fn from_local_session(info: &Info) -> std::io::Result<Self> {
        let storage = JsonlStorageAdapter::new();
        let data = storage.load_session(info).await?;
        Ok(Self::from_persisted_data(info, &data))
    }

    fn convert_updates(updates: &[SessionUpdate]) -> Vec<ExportedMessage> {
        updates
            .iter()
            .map(|update| match update {
                SessionUpdate::Acp(notification) => {
                    ExportedMessage::from_notification(notification)
                }
                SessionUpdate::Xai(notification) => {
                    ExportedMessage::from_xai_notification(notification)
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod from_summary_tests {
    use super::*;
    use crate::session::info::Info;
    use crate::session::persistence::Summary;

    /// N2: `native_form_latch` and `native_form_latch_raw` both serialize as `nativeFormLatch`; `from_summary` must never set both
    /// (a duplicate key in the body is undefined on the backend), whichever way the summary holds them.
    #[test]
    fn from_summary_never_sets_both_latch_fields_and_serializes_one_key() {
        use crate::session::persistence::NativeFormLatch;
        let info = Info {
            id: acp::SessionId::new("export-latch-single"),
            cwd: "/tmp".into(),
        };
        let parsed = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(3),
        };
        let raw = serde_json::json!({ "unexpected": "shape" });
        for (latch, raw_latch, expect_parsed, expect_raw) in [
            (None, None, false, false),
            (Some(parsed), None, true, false),
            (None, Some(raw.clone()), false, true),
            // Both held on the summary: the parsed latch wins and the raw one is dropped.
            (Some(parsed), Some(raw.clone()), true, false),
        ] {
            let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
            summary.native_form_latch = latch;
            summary.native_form_latch_raw = raw_latch;
            let meta = ExportedMetadata::from_summary(&summary);
            assert_eq!(meta.native_form_latch.is_some(), expect_parsed);
            assert_eq!(meta.native_form_latch_raw.is_some(), expect_raw);
            assert!(
                meta.native_form_latch.is_none() || meta.native_form_latch_raw.is_none(),
                "never both set"
            );
            let text = serde_json::to_string(&meta).unwrap();
            assert_eq!(
                text.matches("\"nativeFormLatch\"").count(),
                usize::from(expect_parsed || expect_raw),
                "exactly one nativeFormLatch key when a latch is present: {text}"
            );
        }
    }

    #[test]
    fn from_summary_title_uses_display_title_not_stale_session_summary() {
        let info = Info {
            id: acp::SessionId::new("export-title"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.session_summary = "stale auto title".into();
        summary.generated_title = Some("Manual rename".into());
        summary.title_is_manual = true;

        let meta = ExportedMetadata::from_summary(&summary);
        assert_eq!(
            meta.title.as_deref(),
            Some("Manual rename"),
            "export title must follow display_title() (generated_title), not session_summary"
        );
    }

    #[test]
    fn from_summary_auto_generated_title_wins_over_session_summary() {
        let info = Info {
            id: acp::SessionId::new("export-auto"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.session_summary = "first prompt fallback".into();
        summary.generated_title = Some("Auto".into());
        summary.title_is_manual = false;
        assert_eq!(
            ExportedMetadata::from_summary(&summary).title.as_deref(),
            Some("Auto")
        );
    }

    #[test]
    fn from_summary_falls_back_to_session_summary_when_generated_absent() {
        let info = Info {
            id: acp::SessionId::new("export-fallback"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.session_summary = "fallback".into();
        summary.generated_title = None;
        assert_eq!(
            ExportedMetadata::from_summary(&summary).title.as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn from_summary_blank_titles_export_none() {
        let info = Info {
            id: acp::SessionId::new("export-blank"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.session_summary = "  ".into();
        summary.generated_title = Some("".into());
        assert_eq!(ExportedMetadata::from_summary(&summary).title, None);
    }

    #[test]
    fn from_summary_title_is_manual_true_when_manual() {
        let info = Info {
            id: acp::SessionId::new("export-manual-flag"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.generated_title = Some("Pinned".into());
        summary.title_is_manual = true;
        assert_eq!(
            ExportedMetadata::from_summary(&summary).title_is_manual,
            Some(true)
        );
    }

    #[test]
    fn from_summary_omits_stale_manual_flag_over_blank_generated_title() {
        let info = Info {
            id: acp::SessionId::new("export-stale-flag"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.session_summary = "auto first-prompt summary".into();
        summary.generated_title = Some("   ".into());
        summary.title_is_manual = true;
        let meta = ExportedMetadata::from_summary(&summary);
        assert!(
            summary.manual_title_opt().is_none(),
            "local contract: stale flag is not a manual title"
        );
        assert_eq!(
            meta.title_is_manual, None,
            "stale flag must not be exported"
        );
        assert_eq!(
            meta.title.as_deref(),
            Some("auto first-prompt summary"),
            "display fallback still exports as title text"
        );
    }

    #[test]
    fn title_is_manual_omitted_when_false_or_none() {
        let info = Info {
            id: acp::SessionId::new("export-flag-omit"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.generated_title = Some("Auto".into());
        summary.title_is_manual = false;
        let meta = ExportedMetadata::from_summary(&summary);
        assert_eq!(meta.title_is_manual, None);
        let json = serde_json::to_value(&meta).unwrap();
        assert!(
            json.get("title_is_manual").is_none(),
            "false/None must omit the field for wire stability: {json}"
        );

        let mut none_flag = meta.clone();
        none_flag.title_is_manual = None;
        let json_none = serde_json::to_value(&none_flag).unwrap();
        assert!(json_none.get("title_is_manual").is_none());

        let mut explicit_false = meta;
        explicit_false.title_is_manual = Some(false);
        let json_false = serde_json::to_value(&explicit_false).unwrap();
        assert_eq!(
            json_false.get("title_is_manual"),
            Some(&serde_json::json!(false))
        );
    }

    #[test]
    fn title_is_manual_round_trips_when_true() {
        let meta = ExportedMetadata {
            title: Some("Pinned".into()),
            cwd: "/tmp".into(),
            model_id: None,
            created_at: None,
            updated_at: None,
            total_messages: None,
            parent_session_id: None,
            agent_id: None,
            session_kind: None,
            subagent_type: None,
            subagent_persona: None,
            subagent_role: None,
            fork_context_source: None,
            subagent_depth: None,
            title_is_manual: Some(true),
            native_form_latch_raw: None,
            native_form_latch: None,
        };
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json.get("title_is_manual"), Some(&serde_json::json!(true)));
        let back: ExportedMetadata = serde_json::from_value(json).unwrap();
        assert_eq!(back.title_is_manual, Some(true));
        assert_eq!(back.title.as_deref(), Some("Pinned"));
    }

    #[test]
    fn native_form_latch_omitted_when_none_and_serialized_camel_case_when_some() {
        use crate::session::persistence::NativeFormLatch;

        let info = Info {
            id: acp::SessionId::new("export-latch"),
            cwd: "/tmp".into(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.native_form_latch = None;

        let meta_none = ExportedMetadata::from_summary(&summary);
        assert_eq!(meta_none.native_form_latch, None);
        let json_none = serde_json::to_value(&meta_none).unwrap();
        assert!(
            json_none.get("nativeFormLatch").is_none(),
            "None native_form_latch must be omitted: {json_none}"
        );
        assert!(json_none.get("native_form_latch").is_none());

        let latch = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(4),
        };
        summary.native_form_latch = Some(latch);
        let meta_some = ExportedMetadata::from_summary(&summary);
        assert_eq!(meta_some.native_form_latch, Some(latch));
        let json_some = serde_json::to_value(&meta_some).unwrap();
        assert_eq!(
            json_some.get("nativeFormLatch"),
            Some(&serde_json::json!({
                "d2_sent_since_cut": true,
                "thinking_cut_after_item": 4
            }))
        );
        assert!(json_some.get("native_form_latch").is_none());

        let round_tripped: ExportedMetadata = serde_json::from_value(json_some).unwrap();
        assert_eq!(round_tripped.native_form_latch, Some(latch));

        let alias_json = serde_json::json!({
            "cwd": "/tmp",
            "native_form_latch": { "d2_sent_since_cut": false }
        });
        let from_alias: ExportedMetadata = serde_json::from_value(alias_json).unwrap();
        assert_eq!(
            from_alias.native_form_latch,
            Some(NativeFormLatch {
                d2_sent_since_cut: false,
                thinking_cut_after_item: None,
            })
        );
    }
}
