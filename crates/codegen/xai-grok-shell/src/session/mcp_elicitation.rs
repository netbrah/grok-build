use std::cell::Cell;
use std::rc::Rc;

use agent_client_protocol as acp;
use agent_client_protocol::Client as _;
use xai_acp_lib::AcpAgentGatewaySender as GatewaySender;
use xai_grok_mcp::elicitation::{
    ElicitationInbox, ElicitationJob, cancel_result, elicit_result_from_wire,
};
use xai_grok_mcp::wire::MCP_ELICIT;
use xai_grok_tools::mcp_elicitation::{McpElicitExtRequest, McpElicitExtResponse};

use crate::session::pending_interaction::{PendingInteractionTarget, PendingKind};

pub(crate) struct ElicitationCoordinatorGuard {
    inbox: ElicitationInbox,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ElicitationCoordinatorGuard {
    fn drop(&mut self) {
        self.inbox.close();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[must_use]
pub(crate) fn spawn_elicitation_coordinator(
    job_rx: ElicitationInbox,
    gateway: GatewaySender,
    pending_target: PendingInteractionTarget,
    non_interactive: Rc<Cell<bool>>,
) -> ElicitationCoordinatorGuard {
    let inbox = job_rx.clone();
    let task = tokio::task::spawn_local(async move {
        while let Some(job) = job_rx.recv().await {
            handle_one_job(job, &gateway, &pending_target, non_interactive.get()).await;
        }
    });
    ElicitationCoordinatorGuard {
        inbox,
        task: Some(task),
    }
}

async fn handle_one_job(
    job: ElicitationJob,
    gateway: &GatewaySender,
    pending_target: &PendingInteractionTarget,
    non_interactive: bool,
) {
    // `fields` was validated by `bridge_elicit` before the job was queued.
    let ElicitationJob {
        server_name,
        fields,
        mut response_tx,
    } = job;

    if non_interactive {
        tracing::info!(
            server = %server_name,
            "MCP elicitation in non-interactive session; cancelling"
        );
        let _ = response_tx.send(cancel_result());
        return;
    }

    let raw_id = format!("mcp-elicit-{}", uuid::Uuid::new_v4());
    let reservation = pending_target.prepare(&raw_id, PendingKind::McpElicitation);

    let ext_req = McpElicitExtRequest {
        session_id: reservation.session_id().0.to_string(),
        tool_call_id: reservation.key().to_owned(),
        server_name: server_name.clone(),
        message: fields.message,
        mode: fields.mode,
    };

    debug_assert!(
        !ext_req.session_id.is_empty(),
        "mcp elicit reverse-request must carry a non-empty sessionId"
    );

    let ext_request = match serde_json::value::to_raw_value(&ext_req) {
        Ok(raw) => acp::ExtRequest::new(MCP_ELICIT, raw.into()),
        Err(e) => {
            tracing::error!(
                server = %server_name,
                error = %e,
                "failed to serialize mcp elicit request; cancelling"
            );
            let _ = response_tx.send(cancel_result());
            return;
        }
    };

    let _pending_guard = reservation.arm(gateway.clone());

    // Race the user's answer against the MCP side abandoning the job:
    // when the server cancels `elicitation/create` (or the client is torn down), the bridge drops its receiver and `response_tx.closed()` fires
    // Returning drops `_pending_guard`, whose `InteractionResolved` broadcast dismisses the now-orphaned pager card
    let result = tokio::select! {
        response = gateway.ext_method(ext_request) => match response {
            Ok(raw) => match serde_json::from_str::<McpElicitExtResponse>(raw.0.get()) {
                Ok(typed) => elicit_result_from_wire(&typed),
                Err(e) => {
                    tracing::error!(
                        server = %server_name,
                        error = %e,
                        "malformed mcp elicit response; cancelling"
                    );
                    cancel_result()
                }
            },
            Err(e) => {
                tracing::warn!(
                    server = %server_name,
                    error = %e,
                    "mcp elicit ACP transport error; cancelling"
                );
                cancel_result()
            }
        },
        _ = response_tx.closed() => {
            tracing::info!(
                server = %server_name,
                "mcp elicit abandoned by server; dismissing HITL card"
            );
            return;
        }
    };

    let _ = response_tx.send(result);
}

#[cfg(test)]
mod tests {
    use super::*;
    use xai_grok_mcp::elicitation::wire_mode_and_fields;
    use xai_grok_mcp::rmcp::model::{
        ElicitRequestParams, ElicitationAction, ElicitationSchema, PrimitiveSchemaDefinition,
        StringSchema,
    };
    use xai_grok_tools::mcp_elicitation::McpElicitModeFields;

    #[test]
    fn wire_fields_form() {
        let schema = ElicitationSchema::builder()
            .required_property(
                "email",
                PrimitiveSchemaDefinition::String(StringSchema::email()),
            )
            .build()
            .unwrap();
        let params = ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: "Need email".into(),
            requested_schema: schema,
        };
        let fields = wire_mode_and_fields(&params).expect("form mode is supported");
        assert_eq!(fields.message, "Need email");
        assert!(matches!(
            fields.mode,
            McpElicitModeFields::Form {
                requested_schema: Some(_)
            }
        ));
    }

    #[test]
    fn wire_response_maps() {
        let accept = elicit_result_from_wire(&McpElicitExtResponse::Accept {
            content: Some(serde_json::json!({"a": 1})),
        });
        assert_eq!(accept.action, ElicitationAction::Accept);
        assert!(accept.content.is_some());

        assert_eq!(
            elicit_result_from_wire(&McpElicitExtResponse::Decline).action,
            ElicitationAction::Decline
        );
        assert_eq!(
            elicit_result_from_wire(&McpElicitExtResponse::Cancel).action,
            ElicitationAction::Cancel
        );
    }

    #[test]
    fn cancel_helper() {
        assert_eq!(cancel_result().action, ElicitationAction::Cancel);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_mcp_elicitation_correlates_to_parent_session_and_cleans_up_on_abandon() {
        tokio::task::LocalSet::new()
            .run_until(async {
                use std::collections::HashMap;
                use std::sync::{Arc, Mutex};
                use xai_grok_mcp::elicitation::{ElicitationJob, WireElicitFields};

                let parent_pending = Arc::new(Mutex::new(HashMap::new()));
                let parent_sid = acp::SessionId::new("parent-root");
                let target = PendingInteractionTarget::for_child(
                    parent_pending.clone(),
                    parent_sid.clone(),
                    "child-elicit-1".to_owned(),
                );
                let (gw_tx, mut gw_rx) = tokio::sync::mpsc::unbounded_channel();
                let inbox = ElicitationInbox::new();
                let _coord = spawn_elicitation_coordinator(
                    inbox.clone(),
                    GatewaySender::new(gw_tx),
                    target,
                    Rc::new(Cell::new(false)),
                );

                let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
                inbox
                    .push(ElicitationJob {
                        server_name: "demo".to_owned(),
                        fields: WireElicitFields {
                            message: "Provide token".to_owned(),
                            mode: McpElicitModeFields::Form {
                                requested_schema: None,
                            },
                        },
                        response_tx: resp_tx,
                    })
                    .expect("inbox open");

                let mut seen_pending_notif = None;
                let mut seen_ext_req = None;
                let mut held_ext_tx = None;
                while seen_pending_notif.is_none() || seen_ext_req.is_none() {
                    let msg = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        gw_rx.recv(),
                    )
                    .await
                    .expect("expected gateway message")
                    .expect("gateway open");
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtNotification(notif) => {
                            let parsed: crate::extensions::notification::SessionNotification =
                                serde_json::from_str(notif.params.get()).unwrap();
                            seen_pending_notif = Some(parsed);
                        }
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            assert_eq!(args.request.method.as_ref(), MCP_ELICIT);
                            let parsed: McpElicitExtRequest =
                                serde_json::from_str(args.request.params.get()).unwrap();
                            seen_ext_req = Some(parsed);
                            held_ext_tx = Some(args.response_tx);
                        }
                        _ => {}
                    }
                }

                let ext_req = seen_ext_req.unwrap();
                assert_eq!(ext_req.session_id, "parent-root");
                assert!(
                    ext_req
                        .tool_call_id
                        .starts_with("subagent:child-elicit-1:mcp_elicitation:mcp-elicit-"),
                    "unexpected correlated key: {}",
                    ext_req.tool_call_id
                );

                let notif = seen_pending_notif.unwrap();
                assert_eq!(notif.session_id, parent_sid);
                assert!(matches!(
                    notif.update,
                    crate::extensions::notification::SessionUpdate::PendingInteraction {
                        ref tool_call_id,
                        kind: PendingKind::McpElicitation,
                    } if tool_call_id == &ext_req.tool_call_id
                ));
                assert_eq!(
                    parent_pending
                        .lock()
                        .unwrap()
                        .get(&ext_req.tool_call_id)
                        .copied(),
                    Some(PendingKind::McpElicitation)
                );

                // Abandoning the MCP job (dropping resp_rx) dismisses the parent pending entry.
                drop(resp_rx);
                let resolved_msg = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    gw_rx.recv(),
                )
                .await
                .expect("expected InteractionResolved broadcast")
                .expect("gateway open");
                let xai_acp_lib::AcpClientMessage::ExtNotification(notif) = resolved_msg else {
                    panic!("expected ExtNotification, got {resolved_msg:?}");
                };
                let parsed: crate::extensions::notification::SessionNotification =
                    serde_json::from_str(notif.params.get()).unwrap();
                assert_eq!(parsed.session_id, parent_sid);
                assert!(matches!(
                    parsed.update,
                    crate::extensions::notification::SessionUpdate::InteractionResolved {
                        ref tool_call_id,
                    } if tool_call_id == &ext_req.tool_call_id
                ));
                assert!(parent_pending.lock().unwrap().is_empty());
                drop(held_ext_tx);
            })
            .await;
    }
}
