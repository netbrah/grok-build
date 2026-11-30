//! h1 (np-fix-h1-project): project stored history on the first request build
//! after a mid-turn model switch. p1–p4 are apex `HANDOFF-apex-harness.md:416-421`;
//! p5 is `:459-462`. p3 is the idle-switch pin (exactly one projection).
//! p6 and p7 are addendum 10 gap A (`:1030-1033@9bdd34e`): the pending marker
//! stays armed on `ActorUnavailable` and `WriteFailed`. p7 uses the outcome stub;
//! p7r is the real `WriteFailed` retry and p8 the idle-path clear (addendum 13,
//! B1 and B2, `:1390-1457@ced15b7`; addendum 23 `:1934-1987@d92d1ab`). p7s is N4
//! (addendum 17 `:1660-1711@739755c`): a failed `ModelBoundStrip` write while armed.

use std::sync::Arc;

use xai_grok_sampling_types::{ApiBackend, ConversationItem, ConversationRequest};

use super::SessionActor;
use super::support::{
    actor_on_row, actor_on_row_with_chat_persistence, entry_with_search_flag, manager_with_entries,
    running_task_stub, test_model_switch,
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
const P7R_CIPHERTEXT: &str = "h1-p7r-g1-ciphertext";
const P8_CIPHERTEXT: &str = "h1-p8-g1-ciphertext";
const P7S_CIPHERTEXT: &str = "h1-p7s-g1-ciphertext";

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
                !has_ciphertext(&failed.items, P7_CIPHERTEXT),
                "WriteFailed projected memory before the disk failed, as production does"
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

/// p7r's disk: strip rewrites ack or fail per `fail_strip`, and the last acked
/// rewrite is what a resume would read. `None` means the disk still holds the
/// seeded, unprojected history.
#[derive(Default)]
struct StripDisk {
    fail_strip: bool,
    strip_attempts: usize,
    acked: Option<Vec<ConversationItem>>,
}

struct FlakyStripPersistence {
    disk: Arc<std::sync::Mutex<StripDisk>>,
}

impl xai_chat_state::ChatPersistence for FlakyStripPersistence {
    fn persist_message(&mut self, _item: &ConversationItem) {}
    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<
        Result<xai_chat_state::StrictAppendAck, xai_chat_state::StrictAppendError>,
    > {
        xai_chat_state::ChatPersistence::persist_working_directory_switch_and_ack(
            &mut xai_chat_state::NullChatPersistence,
            item,
        )
    }
    fn replace_history(&mut self, _items: &[ConversationItem]) {}
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        let mut disk = self.disk.lock().unwrap();
        disk.strip_attempts += 1;
        let ack = if disk.fail_strip {
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "p7r disk full",
            ))
        } else {
            disk.acked = Some(items.to_vec());
            Ok(())
        };
        let _ = reply.send(ack);
        receiver
    }
    fn flush(&mut self) {}
}

/// p7r, addendum 13 B1: a real `WriteFailed`. The projector rewrites memory
/// before the disk ack fails, so the next projection is `NoMatch` while the disk
/// still holds the unprojected history. The marker stays armed until a write is
/// acked.
#[tokio::test(flavor = "current_thread")]
async fn pending_marker_survives_real_write_failed_until_disk_ack() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let marker_dir = tempfile::tempdir().expect("marker dir");
            set_pending_switch_projection_dir_for_test(Some(marker_dir.path().to_path_buf()));
            let _guard = MarkerDirGuard;
            let marker = marker_dir
                .path()
                .join(switch_projection::PENDING_SWITCH_PROJECTION_FILE);
            let disk = Arc::new(std::sync::Mutex::new(StripDisk {
                fail_strip: true,
                ..Default::default()
            }));
            let (manager, _tmp) = manager_for(&[G1, C1]);
            let actor = actor_on_row_with_chat_persistence(
                G1,
                manager,
                Box::new(FlakyStripPersistence { disk: disk.clone() }),
            )
            .await;
            seed(&actor, history_owned(P7R_CIPHERTEXT, G1)).await;
            arm_turn(&actor).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert!(
                marker.is_file(),
                "the mid-turn switch arms the marker on disk"
            );

            let send1 = next_send(&actor).await;
            assert!(
                !has_ciphertext(&send1.items, P7R_CIPHERTEXT),
                "send 1 projects memory before the disk write fails"
            );
            assert!(!has_ciphertext(&stored(&actor).await, P7R_CIPHERTEXT));
            assert!(
                disk.lock().unwrap().acked.is_none(),
                "send 1's strip write failed"
            );
            assert!(marker.is_file(), "a real WriteFailed keeps the marker");
            assert!(actor.switch_projection_unacked.get());

            // apex add24 n2: a compaction install goes through `replace_history`,
            // which has no ack. It must not count as one: flag and marker stay.
            let current = stored(&actor).await;
            actor
                .chat_state_handle
                .replace_conversation_for_compaction(current);
            let _ = stored(&actor).await;
            assert!(
                actor.switch_projection_unacked.get(),
                "an unacked compaction install keeps the unacked flag"
            );
            assert!(
                marker.is_file(),
                "an unacked compaction install keeps the marker"
            );
            assert!(disk.lock().unwrap().acked.is_none());

            let send2 = next_send(&actor).await;
            assert!(!has_ciphertext(&send2.items, P7R_CIPHERTEXT));
            assert!(
                disk.lock().unwrap().acked.is_none(),
                "the disk still holds the unprojected history"
            );
            assert!(
                marker.is_file(),
                "send 2 after an unacked projection must keep the marker: NoMatch is not a disk ack"
            );
            assert!(actor.pending_switch_projection.get());

            disk.lock().unwrap().fail_strip = false;
            let send3 = next_send(&actor).await;
            assert!(!has_ciphertext(&send3.items, P7R_CIPHERTEXT));
            assert!(
                !marker.is_file(),
                "the disk-acked rewrite clears the marker"
            );
            assert!(!actor.pending_switch_projection.get());
            let resumed = disk
                .lock()
                .unwrap()
                .acked
                .clone()
                .expect("send 3 acked a rewrite");
            assert!(
                !has_ciphertext(&resumed, P7R_CIPHERTEXT),
                "a resume reads projected bytes"
            );
            assert_eq!(
                disk.lock().unwrap().strip_attempts,
                3,
                "one strip write per send until one is acked"
            );

            let send4 = next_send(&actor).await;
            assert!(!has_ciphertext(&send4.items, P7R_CIPHERTEXT));
            assert_eq!(
                disk.lock().unwrap().strip_attempts,
                3,
                "a settled projection writes nothing more"
            );
        })
        .await;
}

/// p8, addendum 13 B2: an idle switch whose projection does not settle keeps
/// a marker left by an earlier mid-turn switch (the idle clear in
/// `model_switch.rs`).
#[tokio::test(flavor = "current_thread")]
async fn idle_switch_failed_projection_keeps_leftover_marker() {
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
            let (manager, _tmp) = manager_for(&[G1, C1, GPT]);
            let actor = actor_on_row(G1, manager).await;
            seed(&actor, history_owned(P8_CIPHERTEXT, G1)).await;
            arm_turn(&actor).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert!(marker.is_file(), "the mid-turn switch leaves a marker");
            assert_eq!(switch_projection_calls_for_test(), 0);

            actor.state.lock().await.running_task = None;
            stub_next_chat_state_switch_outcome(xai_chat_state::StripOutcome::ActorUnavailable);
            switch_to(&actor, GPT, ApiBackend::Responses).await;
            assert_eq!(
                switch_projection_calls_for_test(),
                1,
                "the idle switch projects once"
            );
            assert!(
                has_ciphertext(&stored(&actor).await, P8_CIPHERTEXT),
                "ActorUnavailable projected nothing"
            );
            assert!(
                marker.is_file(),
                "an unsettled idle projection must keep the leftover marker"
            );
            assert!(actor.pending_switch_projection.get());

            let request = next_send(&actor).await;
            assert_eq!(
                switch_projection_calls_for_test(),
                2,
                "the next send projects the kept marker"
            );
            assert!(!has_ciphertext(&request.items, P8_CIPHERTEXT));
            assert!(!responses_body(&request).contains(P8_CIPHERTEXT));
            assert!(
                !marker.is_file(),
                "the settled send projection clears the marker"
            );
        })
        .await;
}

/// p7s, addendum 17 N4 / addendum 23: an order-400 `ModelBoundStrip` whose disk write fails
/// while the switch marker is armed. The strip already emptied memory of
/// reasoning, so the next projection is `NoMatch`; the marker must stay until a
/// rewrite is acked.
#[tokio::test(flavor = "current_thread")]
async fn pending_marker_survives_model_bound_strip_write_failed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            reset_switch_projection_calls_for_test();
            let marker_dir = tempfile::tempdir().expect("marker dir");
            set_pending_switch_projection_dir_for_test(Some(marker_dir.path().to_path_buf()));
            let _guard = MarkerDirGuard;
            let marker = marker_dir
                .path()
                .join(switch_projection::PENDING_SWITCH_PROJECTION_FILE);
            let disk = Arc::new(std::sync::Mutex::new(StripDisk {
                fail_strip: true,
                ..Default::default()
            }));
            let (manager, _tmp) = manager_for(&[G1, C1]);
            let actor = actor_on_row_with_chat_persistence(
                G1,
                manager,
                Box::new(FlakyStripPersistence { disk: disk.clone() }),
            )
            .await;
            seed(&actor, history_owned(P7S_CIPHERTEXT, G1)).await;
            arm_turn(&actor).await;
            switch_to(&actor, C1, ApiBackend::Messages).await;
            assert!(
                marker.is_file(),
                "the mid-turn switch arms the marker on disk"
            );

            let rid = xai_grok_sampler::RequestId::from("req-h1-p7s");
            actor.handle_model_bound_stripped(rid.clone(), 1).await;
            actor.apply_pending_model_bound_strip(&rid).await;
            assert!(
                !has_ciphertext(&stored(&actor).await, P7S_CIPHERTEXT),
                "the model-bound strip emptied memory of the ciphertext"
            );
            assert_eq!(disk.lock().unwrap().strip_attempts, 1);
            assert!(
                disk.lock().unwrap().acked.is_none(),
                "the strip write failed"
            );

            let send1 = next_send(&actor).await;
            assert!(!has_ciphertext(&send1.items, P7S_CIPHERTEXT));
            assert!(
                disk.lock().unwrap().acked.is_none(),
                "the disk still holds the unstripped, unprojected history"
            );
            assert!(
                marker.is_file(),
                "a NoMatch over an unacked strip must keep the marker"
            );
            assert!(actor.pending_switch_projection.get());

            disk.lock().unwrap().fail_strip = false;
            let send2 = next_send(&actor).await;
            assert!(!has_ciphertext(&send2.items, P7S_CIPHERTEXT));
            assert!(
                !marker.is_file(),
                "the disk-acked rewrite clears the marker"
            );
            let resumed = disk
                .lock()
                .unwrap()
                .acked
                .clone()
                .expect("send 2 acked a rewrite");
            assert!(
                !has_ciphertext(&resumed, P7S_CIPHERTEXT),
                "a resume reads stripped bytes"
            );
        })
        .await;
}

#[path = "h1_sidecall_projection_tests.rs"]
mod sidecall_projection;
