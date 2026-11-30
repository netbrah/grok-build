//! h1 (np-fix-h1-project): project stored history on the first request build
//! after a mid-turn model switch. p1–p4 are apex `HANDOFF-apex-harness.md:416-421`;
//! p5 is `:459-462`. p3 is the idle-switch pin (exactly one projection).
//! p6 and p7 are addendum 10 gap A (`:1030-1033@9bdd34e`): the pending marker
//! stays armed on `ActorUnavailable` and `WriteFailed`.

use std::sync::Arc;

use xai_grok_sampling_types::{ApiBackend, ConversationItem, ConversationRequest};

use super::SessionActor;
use super::support::{
    actor_on_row, entry_with_search_flag, manager_with_entries, running_task_stub,
    test_model_switch,
};
use super::switch_projection::{
    self, clear_stubbed_chat_state_switch_outcome, forget_in_memory_pending_switch_projection,
    reset_switch_projection_calls_for_test, set_pending_switch_projection_dir_for_test,
    stub_next_chat_state_switch_outcome, switch_projection_calls_for_test,
};

const G1: &str = "gemini-3.5-flash";
const C1: &str = "claude-opus-4.6";
const GPT: &str = "gpt-5.4";

const P1_CIPHERTEXT: &str = "h1-p1-g1-ciphertext";
const P2_CIPHERTEXT: &str = "h1-p2-claude-encrypted-content";
const P4_CIPHERTEXT: &str = "h1-p4-g1-ciphertext";
const P5_CIPHERTEXT: &str = "h1-p5-ownerless-signature";
const P6_CIPHERTEXT: &str = "h1-p6-g1-ciphertext";
const P7_CIPHERTEXT: &str = "h1-p7-g1-ciphertext";

struct MarkerDirGuard;

impl Drop for MarkerDirGuard {
    fn drop(&mut self) {
        set_pending_switch_projection_dir_for_test(None);
    }
}

struct OutcomeStubGuard;

impl Drop for OutcomeStubGuard {
    fn drop(&mut self) {
        clear_stubbed_chat_state_switch_outcome();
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

fn assert_ownerless_fixture(items: &[ConversationItem]) {
    let mut saw_reasoning = false;
    for item in items {
        match item {
            ConversationItem::Reasoning(_) => saw_reasoning = true,
            ConversationItem::Assistant(assistant) => {
                assert!(
                    assistant.model_id.is_none(),
                    "p5 fixture must not carry a Some(model_id) assistant"
                );
            }
            _ => {}
        }
    }
    assert!(
        saw_reasoning,
        "p5 fixture must contain the signed reasoning item"
    );
}

fn has_ciphertext(items: &[ConversationItem], needle: &str) -> bool {
    items.iter().any(|item| match item {
        ConversationItem::Reasoning(reasoning) => {
            reasoning.encrypted_content.as_deref() == Some(needle)
        }
        _ => false,
    })
}

fn messages_body(request: &ConversationRequest) -> String {
    serde_json::to_string(&xai_grok_sampling_types::build_messages_request(request))
        .expect("messages request serializes")
}

fn responses_body(request: &ConversationRequest) -> String {
    serde_json::to_string(&xai_grok_sampling_types::rs::CreateResponse::from(request))
        .expect("responses request serializes")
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

async fn arm_turn(actor: &SessionActor) {
    actor.state.lock().await.running_task = Some(running_task_stub("h1-turn"));
}

async fn seed(actor: &SessionActor, items: Vec<ConversationItem>) {
    actor.chat_state_handle.replace_conversation(items);
    let _ = actor.chat_state_handle.get_conversation().await;
}

async fn stored(actor: &SessionActor) -> Vec<ConversationItem> {
    actor.chat_state_handle.get_conversation().await
}

/// The next in-turn send, through the production function that both consumes a
/// pending projection and calls `build_request_with_binding`.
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
async fn h1_switch_projection_p1_mid_turn_g1_to_c1_send_drops_g1_ciphertext() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let (manager, _tmp) = manager_for(&[G1, C1]);
            let actor = actor_on_row(G1, manager).await;
            seed(&actor, history_owned(P1_CIPHERTEXT, G1)).await;
            assert!(
                has_ciphertext(&stored(&actor).await, P1_CIPHERTEXT),
                "precondition: g1 ciphertext is stored"
            );
            arm_turn(&actor).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert!(
                has_ciphertext(&stored(&actor).await, P1_CIPHERTEXT),
                "a mid-turn switch must not project at switch time"
            );
            assert_eq!(switch_projection_calls_for_test(), 0);
            let request = next_send(&actor).await;
            assert!(
                !has_ciphertext(&request.items, P1_CIPHERTEXT),
                "the next in-turn send must build from projected history"
            );
            assert!(
                !has_ciphertext(&stored(&actor).await, P1_CIPHERTEXT),
                "the projected store must drop the g1 ciphertext"
            );
            assert!(
                !messages_body(&request).contains(P1_CIPHERTEXT),
                "the messages wire must not carry the g1 ciphertext"
            );
            assert_eq!(switch_projection_calls_for_test(), 1);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h1_switch_projection_p2_mid_turn_c1_to_gpt_send_drops_claude_encrypted_content() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let (manager, _tmp) = manager_for(&[C1, GPT]);
            let actor = actor_on_row(C1, manager).await;
            seed(&actor, history_owned(P2_CIPHERTEXT, C1)).await;
            arm_turn(&actor).await;
            switch_to(&actor, GPT, ApiBackend::Responses).await;
            assert!(
                has_ciphertext(&stored(&actor).await, P2_CIPHERTEXT),
                "a mid-turn switch must not project at switch time"
            );
            let request = next_send(&actor).await;
            assert!(
                !has_ciphertext(&request.items, P2_CIPHERTEXT),
                "the next send's request items must drop Claude encrypted_content"
            );
            assert!(
                !responses_body(&request).contains(P2_CIPHERTEXT),
                "the responses wire must drop Claude encrypted_content"
            );
            assert!(
                !has_ciphertext(&stored(&actor).await, P2_CIPHERTEXT),
                "the projected store must drop Claude encrypted_content"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h1_switch_projection_p3_idle_switch_projects_once() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let (manager, _tmp) = manager_for(&[G1, C1]);
            let actor = actor_on_row(G1, manager).await;
            seed(&actor, history_owned(P1_CIPHERTEXT, G1)).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert_eq!(
                switch_projection_calls_for_test(),
                1,
                "an idle switch projects once at switch time"
            );
            assert!(
                !has_ciphertext(&stored(&actor).await, P1_CIPHERTEXT),
                "the idle switch projection strips the stored ciphertext"
            );
            let request = next_send(&actor).await;
            assert_eq!(
                switch_projection_calls_for_test(),
                1,
                "the next send must not project again"
            );
            assert!(!has_ciphertext(&request.items, P1_CIPHERTEXT));
            assert!(!has_ciphertext(&stored(&actor).await, P1_CIPHERTEXT));
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h1_switch_projection_p4_crash_after_mid_turn_switch_projects_on_resume_send() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let marker_dir = tempfile::tempdir().expect("marker dir");
            set_pending_switch_projection_dir_for_test(Some(marker_dir.path().to_path_buf()));
            let _guard = MarkerDirGuard;
            let marker = marker_dir
                .path()
                .join(switch_projection::PENDING_SWITCH_PROJECTION_FILE);

            let (manager_a, _tmp_a) = manager_for(&[G1, C1]);
            let actor_a = actor_on_row(G1, manager_a).await;
            seed(&actor_a, history_owned(P4_CIPHERTEXT, G1)).await;
            arm_turn(&actor_a).await;
            switch_to(&actor_a, C1, ApiBackend::Messages).await;
            assert!(
                has_ciphertext(&stored(&actor_a).await, P4_CIPHERTEXT),
                "the crash happens before the in-turn send projects"
            );
            assert_eq!(switch_projection_calls_for_test(), 0);
            assert!(
                marker.is_file(),
                "the pending marker must be on disk before the crash"
            );
            let saved = stored(&actor_a).await;
            // Process death drops the in-memory mirror. The file is what resume reads.
            forget_in_memory_pending_switch_projection(&actor_a);
            drop(actor_a);

            let (manager_b, _tmp_b) = manager_for(&[G1, C1]);
            let actor_b = actor_on_row(C1, manager_b).await;
            actor_b.chat_state_handle.replace_conversation(saved);
            let resumed_model = actor_b
                .chat_state_handle
                .get_sampling_config()
                .await
                .expect("resumed row")
                .model;
            assert_eq!(resumed_model, C1);
            switch_to(&actor_b, C1, ApiBackend::Messages).await;
            assert_eq!(
                switch_projection_calls_for_test(),
                0,
                "resume onto the persisted target must not project"
            );
            assert!(
                has_ciphertext(&stored(&actor_b).await, P4_CIPHERTEXT),
                "resume with prev == persisted target leaves the ciphertext stored"
            );
            assert!(
                marker.is_file(),
                "resume must leave the pending marker in place"
            );
            let request = next_send(&actor_b).await;
            assert_eq!(switch_projection_calls_for_test(), 1);
            assert!(!has_ciphertext(&request.items, P4_CIPHERTEXT));
            assert!(!has_ciphertext(&stored(&actor_b).await, P4_CIPHERTEXT));
            assert!(!messages_body(&request).contains(P4_CIPHERTEXT));
            assert!(!marker.is_file(), "one projection clears the marker");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h1_switch_projection_p5_ownerless_signed_reasoning_drops_on_mid_turn_send() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let items = history_ownerless(P5_CIPHERTEXT);
            assert_ownerless_fixture(&items);
            let (manager, _tmp) = manager_for(&[G1, C1]);
            let actor = actor_on_row(G1, manager).await;
            seed(&actor, items).await;
            assert_ownerless_fixture(&stored(&actor).await);
            arm_turn(&actor).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert!(
                has_ciphertext(&stored(&actor).await, P5_CIPHERTEXT),
                "a mid-turn switch must not project at switch time"
            );
            let request = next_send(&actor).await;
            assert!(
                !has_ciphertext(&request.items, P5_CIPHERTEXT),
                "the next in-turn send drops owner-None ciphertext"
            );
            assert!(
                !has_ciphertext(&stored(&actor).await, P5_CIPHERTEXT),
                "the projected store drops owner-None ciphertext"
            );
            assert!(
                !messages_body(&request).contains(P5_CIPHERTEXT),
                "the messages wire drops the owner-None signature"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pending_marker_survives_actor_unavailable() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _clear_stub = OutcomeStubGuard;
            reset_switch_projection_calls_for_test();
            let (manager, _tmp) = manager_for(&[G1, C1]);
            let actor = actor_on_row(G1, manager).await;
            seed(&actor, history_owned(P6_CIPHERTEXT, G1)).await;
            arm_turn(&actor).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert!(
                has_ciphertext(&stored(&actor).await, P6_CIPHERTEXT),
                "a mid-turn switch must not project at switch time"
            );
            assert!(actor.pending_switch_projection.get());
            stub_next_chat_state_switch_outcome(xai_chat_state::StripOutcome::ActorUnavailable);
            let leaked = next_send(&actor).await;
            assert!(
                has_ciphertext(&leaked.items, P6_CIPHERTEXT),
                "ActorUnavailable projects nothing"
            );
            assert!(
                has_ciphertext(&stored(&actor).await, P6_CIPHERTEXT),
                "ActorUnavailable leaves the store unprojected"
            );
            assert!(
                actor.pending_switch_projection.get(),
                "ActorUnavailable must leave the pending marker armed"
            );
            assert_eq!(switch_projection_calls_for_test(), 1);
            let request = next_send(&actor).await;
            assert!(
                !has_ciphertext(&request.items, P6_CIPHERTEXT),
                "the next build projects after ActorUnavailable"
            );
            assert!(!has_ciphertext(&stored(&actor).await, P6_CIPHERTEXT));
            assert!(!messages_body(&request).contains(P6_CIPHERTEXT));
            assert!(!actor.pending_switch_projection.get());
            assert_eq!(switch_projection_calls_for_test(), 2);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pending_marker_survives_write_failed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _clear_stub = OutcomeStubGuard;
            reset_switch_projection_calls_for_test();
            let marker_dir = tempfile::tempdir().expect("marker dir");
            set_pending_switch_projection_dir_for_test(Some(marker_dir.path().to_path_buf()));
            let _guard = MarkerDirGuard;
            let marker = marker_dir
                .path()
                .join(switch_projection::PENDING_SWITCH_PROJECTION_FILE);

            let (manager_a, _tmp_a) = manager_for(&[G1, C1]);
            let actor_a = actor_on_row(G1, manager_a).await;
            seed(&actor_a, history_owned(P7_CIPHERTEXT, G1)).await;
            arm_turn(&actor_a).await;
            switch_to(&actor_a, C1, ApiBackend::Messages).await;
            assert!(
                marker.is_file(),
                "the pending marker must be on disk before the failed projection"
            );
            let saved = stored(&actor_a).await;
            assert!(has_ciphertext(&saved, P7_CIPHERTEXT));
            stub_next_chat_state_switch_outcome(xai_chat_state::StripOutcome::WriteFailed {
                stripped: 1,
            });
            let failed = next_send(&actor_a).await;
            assert!(
                has_ciphertext(&failed.items, P7_CIPHERTEXT),
                "WriteFailed does not project this build"
            );
            assert!(
                marker.is_file(),
                "WriteFailed must leave the pending marker on disk"
            );
            assert!(
                actor_a.pending_switch_projection.get(),
                "WriteFailed must leave the in-memory marker armed"
            );
            forget_in_memory_pending_switch_projection(&actor_a);
            drop(actor_a);
            reset_switch_projection_calls_for_test();

            let (manager_b, _tmp_b) = manager_for(&[G1, C1]);
            let actor_b = actor_on_row(C1, manager_b).await;
            actor_b.chat_state_handle.replace_conversation(saved);
            let resumed_model = actor_b
                .chat_state_handle
                .get_sampling_config()
                .await
                .expect("resumed row")
                .model;
            assert_eq!(resumed_model, C1);
            switch_to(&actor_b, C1, ApiBackend::Messages).await;
            assert_eq!(
                switch_projection_calls_for_test(),
                0,
                "resume onto the persisted target must not project"
            );
            assert!(
                marker.is_file(),
                "resume must leave the marker WriteFailed kept"
            );
            assert!(has_ciphertext(&stored(&actor_b).await, P7_CIPHERTEXT));
            let request = next_send(&actor_b).await;
            assert_eq!(switch_projection_calls_for_test(), 1);
            assert!(
                !has_ciphertext(&request.items, P7_CIPHERTEXT),
                "the resume send projects after WriteFailed"
            );
            assert!(!has_ciphertext(&stored(&actor_b).await, P7_CIPHERTEXT));
            assert!(!messages_body(&request).contains(P7_CIPHERTEXT));
            assert!(!marker.is_file(), "the settled projection clears the marker");
        })
        .await;
}

#[path = "h1_sidecall_projection_tests.rs"]
mod sidecall_projection;
