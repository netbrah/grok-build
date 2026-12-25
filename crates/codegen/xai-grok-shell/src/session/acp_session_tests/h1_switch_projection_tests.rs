//! Switch projections are request-local. A marker from an older release may
//! be removed, but it cannot grant permission to rewrite the branch.

use super::SessionActor;
use super::support::{
    actor_on_row, entry_with_search_flag, manager_with_entries, running_task_stub,
    test_model_switch,
};
use super::switch_projection::{
    PENDING_SWITCH_PROJECTION_FILE, set_pending_switch_projection_dir_for_test,
};
use std::sync::Arc;
use xai_grok_sampling_types::{ApiBackend, ConversationItem, ConversationRequest};

const G1: &str = "gemini-3.5-flash";
const C1: &str = "claude-opus-4.6";
const GPT: &str = "gpt-5.4";

struct MarkerDirGuard;

impl Drop for MarkerDirGuard {
    fn drop(&mut self) {
        set_pending_switch_projection_dir_for_test(None);
    }
}

fn row_config(model_id: &str, api_backend: ApiBackend) -> xai_grok_sampler::SamplerConfig {
    xai_grok_sampler::SamplerConfig {
        model: model_id.to_owned(),
        api_backend,
        ..Default::default()
    }
}

fn signed_reasoning(id: &str, ciphertext: &str) -> ConversationItem {
    ConversationItem::Reasoning(
        xai_grok_sampling_types::rs::ReasoningItem {
            id: Some(id.to_owned()),
            summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                xai_grok_sampling_types::rs::SummaryTextContent {
                    text: "kept summary".to_owned(),
                },
            )],
            content: None,
            encrypted_content: Some(ciphertext.to_owned()),
            status: None,
        }
        .into(),
    )
}

fn history_owned(ciphertext: &str, owner: &str) -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("question"),
        signed_reasoning("rs_h1_owned", ciphertext),
        ConversationItem::assistant_with_model("answer", owner),
    ]
}

/// Owner stays `None`: `forward_owner_model` skips assistants whose `model_id`
/// is `None`, and a later `Some(target)` would make this item T0.
fn history_ownerless(ciphertext: &str) -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("question"),
        signed_reasoning("rs_h1_ownerless", ciphertext),
        ConversationItem::assistant("answer"),
    ]
}

fn has_ciphertext(items: &[ConversationItem], needle: &str) -> bool {
    items.iter().any(|item| match item {
        ConversationItem::Reasoning(reasoning) => {
            reasoning.encrypted_content.as_deref() == Some(needle)
        }
        _ => false,
    })
}

fn manager_for(
    ids: &[&str],
) -> (
    crate::agent::remote_config::ModelsManager,
    tempfile::TempDir,
) {
    let (manager, tmp) = manager_with_entries();
    for id in ids {
        manager.insert_test_entry(*id, entry_with_search_flag(id, false));
    }
    (manager, tmp)
}

async fn switch_to(actor: &Arc<SessionActor>, model: &str, backend: ApiBackend) {
    actor
        .handle_set_session_model(test_model_switch(row_config(model, backend)))
        .await
        .expect("model switch");
}

async fn seed(actor: &SessionActor, items: Vec<ConversationItem>) {
    actor.chat_state_handle.replace_conversation(items);
    let _ = actor.chat_state_handle.get_conversation().await;
}

async fn stored(actor: &SessionActor) -> Vec<ConversationItem> {
    actor.chat_state_handle.get_conversation().await
}

async fn next_send(actor: &SessionActor) -> ConversationRequest {
    let candidates = xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
        .with_history_entry(xai_chat_state::NativeHistoryEntry::send_only(
            xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive,
        ))
        .expect("fresh candidates carry no history entry");
    actor
        .build_turn_request_with_binding(candidates, None, false, None, "c".into(), "r".into())
        .await
        .expect("the production turn build answers")
        .0
}

#[tokio::test(flavor = "current_thread")]
async fn staged_switch_preserves_the_active_send_and_canonical_history_in_both_directions() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for (from, to, wire) in [
                (G1, C1, ApiBackend::Messages),
                (C1, GPT, ApiBackend::Responses),
                (GPT, G1, ApiBackend::GenerateContent),
            ] {
                let (manager, _tmp) = manager_for(&[from, to]);
                let actor = actor_on_row(from, manager).await;
                seed(&actor, history_owned("opaque", from)).await;
                let before = serde_json::to_vec(&stored(&actor).await).unwrap();
                actor.state.lock().await.running_task = Some(running_task_stub("turn"));
                let turn = actor
                    .capture_turn_context(actor.turn_report.epoch())
                    .await
                    .unwrap();
                switch_to(&actor, to, wire.clone()).await;

                let send = next_send(&actor).await;
                assert_eq!(send.model.as_deref(), Some(from));
                assert_eq!(
                    actor
                        .chat_state_handle
                        .capture_turn_snapshot()
                        .await
                        .unwrap()
                        .head,
                    turn.snapshot.head
                );
                assert_eq!(before, serde_json::to_vec(&stored(&actor).await).unwrap());
                actor
                    .state
                    .lock()
                    .await
                    .running_task
                    .take()
                    .unwrap()
                    .abort();
                actor.switches.turn.take();
                actor.publish_ready_switch().await.unwrap().unwrap();
                let snapshot = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                assert_eq!(snapshot.binding.config.model, to);
                assert_eq!(snapshot.binding.config.api_backend, wire);
                assert_eq!(before, serde_json::to_vec(&stored(&actor).await).unwrap());
                assert!(has_ciphertext(&stored(&actor).await, "opaque"));
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn consumed_legacy_marker_does_not_rewrite_owned_or_ownerless_history() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let directory = tempfile::tempdir().unwrap();
            set_pending_switch_projection_dir_for_test(Some(directory.path().to_path_buf()));
            let _dir = MarkerDirGuard;
            let marker = directory.path().join(PENDING_SWITCH_PROJECTION_FILE);
            for items in [history_ownerless("opaque"), history_owned("opaque", G1)] {
                let (manager, _tmp) = manager_for(&[GPT]);
                let actor = actor_on_row(GPT, manager).await;
                seed(&actor, items).await;
                let before = serde_json::to_vec(&stored(&actor).await).unwrap();
                std::fs::write(&marker, b"1").unwrap();
                let _ = next_send(&actor).await;
                assert!(!marker.exists());
                assert_eq!(before, serde_json::to_vec(&stored(&actor).await).unwrap());
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn same_model_origin_change_and_aba_reject_old_publications() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (manager, _tmp) = manager_for(&[GPT]);
            let actor = actor_on_row(GPT, manager).await;
            let start = actor
                .chat_state_handle
                .capture_turn_snapshot()
                .await
                .unwrap();
            for origin in [
                "https://new.example/v1",
                start.binding.config.base_url.as_str(),
            ] {
                let mut sampler = row_config(GPT, ApiBackend::Responses);
                sampler.base_url = origin.to_owned();
                actor
                    .handle_set_session_model(test_model_switch(sampler))
                    .await
                    .unwrap();
            }
            let installed = actor
                .chat_state_handle
                .capture_turn_snapshot()
                .await
                .unwrap();
            assert_eq!(installed.head.switch_gen, start.head.switch_gen + 2);
            assert_eq!(
                installed.binding.config.base_url,
                start.binding.config.base_url
            );
            let old_binding = start.binding.clone();
            let result = actor
                .chat_state_handle
                .publish_turn_binding(start, installed.head.switch_gen + 1, old_binding, None)
                .await;
            assert_eq!(result, Some(xai_chat_state::SwitchInstall::Stale));
            assert_eq!(
                actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap()
                    .head,
                installed.head
            );
        })
        .await;
}

#[path = "h1_sidecall_projection_tests.rs"]
mod sidecall_projection;
