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
    ceiling: Option<xai_grok_workspace::permission::types::PermissionCapabilities>,
) -> ElicitationCoordinatorGuard {
    let inbox = job_rx.clone();
    let task = tokio::task::spawn_local(async move {
        while let Some(job) = job_rx.recv().await {
            if ceiling.is_some_and(|caps| !caps.allow_prompt) {
                let _ = job
                    .response_tx
                    .send(xai_grok_mcp::elicitation::decline_result());
                continue;
            }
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

    if response_tx.is_closed() {
        return;
    }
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

    let prompt_payload_json = serde_json::to_vec(&ext_req).unwrap_or_else(|_| b"{}".to_vec());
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

    let pending_guard = reservation
        .park_and_arm(gateway.clone(), &raw_id, None, &prompt_payload_json)
        .await;

    // Race the user's answer against the MCP side abandoning the job:
    // when the server cancels `elicitation/create` (or the client is torn down), the bridge drops its receiver and `response_tx.closed()` fires
    // Returning drops `pending_guard`, whose `InteractionResolved` broadcast dismisses the now-orphaned pager card
    let (result, resolved_bytes) = tokio::select! {
        response = gateway.ext_method(ext_request) => match response {
            Ok(raw) => {
                let bytes = raw.0.get().as_bytes().to_vec();
                match serde_json::from_str::<McpElicitExtResponse>(raw.0.get()) {
                    Ok(typed) => (elicit_result_from_wire(&typed), Some(bytes)),
                    Err(e) => {
                        tracing::error!(
                            server = %server_name,
                            error = %e,
                            "malformed mcp elicit response; cancelling"
                        );
                        // R20: Do not settle Succeeded on malformed replies.
                        (cancel_result(), None)
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    server = %server_name,
                    error = %e,
                    "mcp elicit ACP transport error; cancelling"
                );
                (cancel_result(), None)
            }
        },
        _ = response_tx.closed() => {
            tracing::info!(
                server = %server_name,
                "mcp elicit abandoned by server; dismissing HITL card"
            );
            pending_guard.cancel("mcp elicit abandoned by server").await;
            return;
        }
    };
    if let Some(bytes) = resolved_bytes {
        pending_guard
            .resolve(
                format!("elicit-{}", uuid::Uuid::now_v7().simple()),
                Some(&bytes),
            )
            .await;
    } else {
        pending_guard.cancel("mcp elicit transport error").await;
    }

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
    async fn dont_ask_child_declines_elicitation_without_prompting_interactive_parent() {
        use xai_grok_mcp::elicitation::WireElicitFields;
        use xai_grok_workspace::permission::types::PermissionCapabilities;

        tokio::task::LocalSet::new()
            .run_until(async {
                let (gw_tx, mut gw_rx) = tokio::sync::mpsc::unbounded_channel();
                let target = PendingInteractionTarget::for_child(
                    Default::default(),
                    acp::SessionId::new("parent-root"),
                    "child".to_owned(),
                );
                let inbox = ElicitationInbox::new();
                let _coordinator = spawn_elicitation_coordinator(
                    inbox.clone(),
                    GatewaySender::new(gw_tx),
                    target,
                    Rc::new(Cell::new(false)),
                    Some(PermissionCapabilities::dont_ask()),
                );
                let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                inbox
                    .push(ElicitationJob {
                        server_name: "demo".into(),
                        fields: WireElicitFields {
                            message: "Provide input".into(),
                            mode: McpElicitModeFields::Form { requested_schema: None },
                        },
                        response_tx,
                    })
                    .unwrap();
                tokio::select! {
                    response = response_rx => assert_eq!(response.unwrap().action, ElicitationAction::Decline),
                    _ = gw_rx.recv() => panic!("child prompted its parent"),
                }
                assert!(gw_rx.try_recv().is_err());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn abandoning_a_child_mcp_elicitation_keeps_the_sibling_pending_on_the_parent() {
        use crate::extensions::notification::{SessionNotification, SessionUpdate};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use xai_acp_lib::AcpClientMessage;
        use xai_grok_mcp::elicitation::WireElicitFields;

        let test = tokio::task::LocalSet::new();
        test.run_until(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            async {
                let parent_pending = Arc::new(Mutex::new(HashMap::new()));
                let parent_sid = acp::SessionId::new("parent-root");
                let (gw_tx, mut gw_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut requests = Vec::new();
                for child in ["first", "second"] {
                    let target = PendingInteractionTarget::for_child(
                        parent_pending.clone(),
                        parent_sid.clone(),
                        child.to_owned(),
                    );
                    let inbox = ElicitationInbox::new();
                    let coordinator = spawn_elicitation_coordinator(
                        inbox.clone(),
                        GatewaySender::new(gw_tx.clone()),
                        target,
                        Rc::new(Cell::new(false)),
                        None,
                    );
                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    inbox
                        .push(ElicitationJob {
                            server_name: "demo".to_owned(),
                            fields: WireElicitFields {
                                message: "Provide input".to_owned(),
                                mode: McpElicitModeFields::Form {
                                    requested_schema: None,
                                },
                            },
                            response_tx,
                        })
                        .unwrap();

                    let AcpClientMessage::ExtNotification(notif) = gw_rx.recv().await.unwrap()
                    else {
                        panic!("expected a pending interaction");
                    };
                    let pending: SessionNotification =
                        serde_json::from_str(notif.params.get()).unwrap();
                    assert_eq!(pending.session_id, parent_sid);
                    let AcpClientMessage::ExtMethod(args) = gw_rx.recv().await.unwrap() else {
                        panic!("expected an elicitation");
                    };
                    assert_eq!(args.request.method.as_ref(), MCP_ELICIT);
                    let request: McpElicitExtRequest =
                        serde_json::from_str(args.request.params.get()).unwrap();
                    assert_eq!(request.session_id, "parent-root");
                    let key = request.tool_call_id;
                    assert!(
                        key.starts_with(&format!("subagent:{child}:mcp_elicitation:mcp-elicit-"))
                    );
                    assert!(matches!(pending.update, SessionUpdate::PendingInteraction {
                    tool_call_id, kind: PendingKind::McpElicitation,
                } if tool_call_id == key));
                    requests.push((coordinator, key, response_rx, args.response_tx));
                }
                assert_eq!(parent_pending.lock().unwrap().len(), 2);
                let (_second, second_key, second_rx, second_reply) = requests.pop().unwrap();
                let (_first, first_key, first_rx, _first_reply) = requests.pop().unwrap();
                drop(first_rx);
                let AcpClientMessage::ExtNotification(notif) = gw_rx.recv().await.unwrap() else {
                    panic!("expected a resolved interaction");
                };
                let resolved: SessionNotification =
                    serde_json::from_str(notif.params.get()).unwrap();
                assert_eq!(resolved.session_id, parent_sid);
                assert!(
                    matches!(resolved.update, SessionUpdate::InteractionResolved {
                tool_call_id,
            } if tool_call_id == first_key)
                );
                assert_eq!(
                    *parent_pending.lock().unwrap(),
                    HashMap::from([(second_key, PendingKind::McpElicitation)]),
                );
                let answer = serde_json::value::to_raw_value(&McpElicitExtResponse::Accept {
                    content: None,
                })
                .unwrap();
                second_reply
                    .send(Ok(acp::ExtResponse::new(Arc::from(answer))))
                    .unwrap();
                assert_eq!(second_rx.await.unwrap().action, ElicitationAction::Accept);
                assert!(parent_pending.lock().unwrap().is_empty());
            },
        ))
        .await
        .expect("both child coordinators must finish their prompts");
    }
}
