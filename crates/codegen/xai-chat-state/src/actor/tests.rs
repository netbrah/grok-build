//! Tests for ChatStateActor.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::time::Duration;

use tokio::sync::mpsc;
use xai_grok_sampling_types::{
    ConversationItem, SamplingConfig, SyntheticReason,
    conversation::projection::{Boundary, TargetRoute},
};

use crate::CompactionSnapshot;
use crate::StrictAppendAck;
use crate::actor::ChatStateActor;
use crate::events::ChatStateEvent;
use crate::persistence::{MockChatPersistence, MockPersistenceReceiver, PersistenceRecord};

/// Helper to build a `SamplingConfig` for tests.
fn test_config() -> SamplingConfig {
    test_config_with_window(128_000)
}

fn test_config_with_window(context_window: u64) -> SamplingConfig {
    SamplingConfig {
        base_url: "https://api.example.com".to_string(),
        model: "test-model".to_string(),
        context_window: NonZeroU64::new(context_window)
            .expect("test context_window must be non-zero"),
        ..Default::default()
    }
}

/// Test harness that spawns an actor and keeps the event + persistence channels.
struct TestHarness {
    handle: crate::handle::ChatStateHandle,
    event_rx: mpsc::UnboundedReceiver<ChatStateEvent>,
    persistence_rx: MockPersistenceReceiver,
    _cancellation_token: tokio_util::sync::CancellationToken,
}

impl TestHarness {
    fn new() -> Self {
        Self::with_config(vec![], test_config())
    }

    fn with_conversation(items: Vec<ConversationItem>) -> Self {
        Self::with_config(items, test_config())
    }

    fn with_context_window(window: u64) -> Self {
        Self::with_config(vec![], test_config_with_window(window))
    }

    fn with_config(items: Vec<ConversationItem>, config: SamplingConfig) -> Self {
        let (mock, persistence_rx) = MockChatPersistence::new();
        Self::with_persistence(items, config, mock, persistence_rx)
    }

    fn with_manual_persistence_ack(items: Vec<ConversationItem>) -> Self {
        let (mock, persistence_rx) = MockChatPersistence::new_with_manual_persistence_ack();
        Self::with_persistence(items, test_config(), mock, persistence_rx)
    }

    fn with_persistence(
        items: Vec<ConversationItem>,
        config: SamplingConfig,
        mock: MockChatPersistence,
        persistence_rx: MockPersistenceReceiver,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let token = tokio_util::sync::CancellationToken::new();
        let handle = ChatStateActor::spawn(items, config, Box::new(mock), event_tx, token.clone());
        Self {
            handle,
            event_rx,
            persistence_rx,
            _cancellation_token: token,
        }
    }

    /// Drain the next event from the event channel (with timeout).
    async fn next_event(&mut self) -> ChatStateEvent {
        tokio::time::timeout(Duration::from_secs(1), self.event_rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("event channel closed")
    }

    /// Drain all pending events.
    fn drain_events(&mut self) -> Vec<ChatStateEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// Drain all pending persistence records.
    fn drain_persistence(&mut self) -> Vec<PersistenceRecord> {
        self.persistence_rx.drain()
    }
}

// ============================================================================
// Mutation tests
// ============================================================================

#[tokio::test]
async fn push_user_message_appends_and_persists() {
    let mut h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("hello"));

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);

    let records = h.drain_persistence();
    assert_eq!(records.len(), 1);
    assert!(matches!(
        records.first(),
        Some(PersistenceRecord::Message(_))
    ));
}

#[tokio::test]
async fn push_user_messages_batch_appends_and_persists_in_order() {
    let mut h = TestHarness::new();
    h.handle
        .try_push_user_messages_batch(vec![
            ConversationItem::interjection("first"),
            ConversationItem::interjection("second"),
        ])
        .unwrap();

    let conversation = h.handle.get_conversation().await;
    assert_eq!(
        conversation
            .iter()
            .map(ConversationItem::text_content)
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        h.drain_persistence()
            .into_iter()
            .filter_map(|record| match record {
                PersistenceRecord::Message(item) => Some(item.text_content()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

#[test]
fn user_messages_batch_uses_one_command() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let handle = crate::handle::ChatStateHandle::new(cmd_tx);

    handle
        .try_push_user_messages_batch(vec![
            ConversationItem::interjection("first"),
            ConversationItem::interjection("second"),
        ])
        .unwrap();

    let command = cmd_rx.try_recv().expect("one batch command");
    let crate::commands::ChatStateCommand::PushUserMessagesBatch { items } = command else {
        panic!("expected user-message batch command");
    };
    assert_eq!(
        items
            .iter()
            .map(ConversationItem::text_content)
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(cmd_rx.try_recv().is_err(), "batch must use one send");
}

#[test]
fn closed_mailbox_rejects_entire_batch() {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    drop(cmd_rx);
    let handle = crate::handle::ChatStateHandle::new(cmd_tx);

    assert_eq!(
        handle.try_push_user_messages_batch(vec![
            ConversationItem::interjection("first"),
            ConversationItem::interjection("second"),
        ]),
        Err(crate::ChatStateMailboxClosed)
    );
}

#[tokio::test]
async fn push_user_message_and_ack_waits_for_actor_acceptance() {
    let mut h = TestHarness::new();
    let ack = h
        .handle
        .push_user_message_and_ack(ConversationItem::user("hello"))
        .await;

    assert!(ack.is_some());

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);

    let records = h.drain_persistence();
    assert_eq!(records.len(), 1);
    assert!(matches!(
        records.first(),
        Some(PersistenceRecord::Message(_))
    ));
}

#[tokio::test]
async fn strict_switch_append_preserves_prefix_and_deduplicates_generation() {
    let prefix = vec![
        ConversationItem::system("sys"),
        ConversationItem::assistant("assistant"),
        ConversationItem::tool_result("dangling", "must remain"),
    ];
    let prefix_json: Vec<Vec<u8>> = prefix
        .iter()
        .map(|item| serde_json::to_vec(item).unwrap())
        .collect();
    let mut h = TestHarness::with_conversation(prefix);
    let reminder = ConversationItem::working_directory_switch("moved", 3);

    assert!(matches!(
        h.handle
            .append_working_directory_switch_and_ack(
                "moved".into(),
                std::num::NonZeroU64::new(3).unwrap(),
            )
            .await
            .unwrap(),
        StrictAppendAck::Appended
    ));
    let conversation = h.handle.get_conversation().await;
    assert_eq!(conversation.len(), 4);
    for (actual, expected) in conversation.iter().zip(&prefix_json) {
        assert_eq!(serde_json::to_vec(actual).unwrap(), *expected);
    }
    assert_eq!(
        serde_json::to_vec({
            let Some(item) = conversation.get(3) else {
                panic!("expected item 3: {conversation:?}");
            };
            item
        })
        .unwrap(),
        serde_json::to_vec(&reminder).unwrap()
    );
    assert!(matches!(
        h.drain_persistence().as_slice(),
        [PersistenceRecord::AcknowledgedMessage(_)]
    ));

    assert!(matches!(
        h.handle
            .append_working_directory_switch_and_ack(
                "different text".into(),
                std::num::NonZeroU64::new(3).unwrap(),
            )
            .await
            .unwrap(),
        StrictAppendAck::AlreadyPresent(_)
    ));
    assert_eq!(h.handle.get_conversation().await.len(), 4);
    assert!(matches!(
        h.drain_persistence().as_slice(),
        [PersistenceRecord::AcknowledgedMessage(_)]
    ));

    assert!(matches!(
        h.handle
            .append_working_directory_switch_and_ack(
                "next move".into(),
                std::num::NonZeroU64::new(4).unwrap(),
            )
            .await
            .unwrap(),
        StrictAppendAck::Appended
    ));
    assert_eq!(h.handle.get_conversation().await.len(), 5);
}

#[tokio::test]
async fn strict_switch_append_ack_waits_for_persistence() {
    let mut h = TestHarness::with_manual_persistence_ack(vec![]);
    let handle = h.handle.clone();
    let task = tokio::spawn(async move {
        handle
            .append_working_directory_switch_and_ack(
                "moved".into(),
                std::num::NonZeroU64::new(1).unwrap(),
            )
            .await
    });
    let persistence_ack = h
        .persistence_rx
        .next_persistence_ack()
        .await
        .expect("acknowledged append requested");
    assert!(matches!(
        h.drain_persistence().as_slice(),
        [PersistenceRecord::AcknowledgedMessage(_)]
    ));
    assert!(!task.is_finished(), "actor ack must wait for persistence");
    persistence_ack.send(Ok(StrictAppendAck::Appended)).unwrap();
    assert!(matches!(
        task.await.unwrap().unwrap(),
        StrictAppendAck::Appended
    ));
}

#[tokio::test]
async fn committed_storage_result_converges_actor_memory() {
    let mut h = TestHarness::with_manual_persistence_ack(vec![]);
    let handle = h.handle.clone();
    let task = tokio::spawn(async move {
        handle
            .append_working_directory_switch_and_ack(
                "moved".into(),
                std::num::NonZeroU64::new(2).unwrap(),
            )
            .await
    });
    let persistence_ack = h.persistence_rx.next_persistence_ack().await.unwrap();
    persistence_ack
        .send(Err(crate::StrictAppendError::Committed {
            acknowledgement: StrictAppendAck::Appended,
            source: std::io::Error::other("summary failed"),
        }))
        .unwrap();
    let result = task.await.unwrap();
    assert!(matches!(
        result,
        Err(crate::StrictAppendError::Committed {
            acknowledgement: StrictAppendAck::Appended,
            ..
        })
    ));
    let conversation = h.handle.get_conversation().await;
    assert_eq!(conversation.len(), 1);
    assert_eq!(
        conversation
            .first()
            .and_then(|i| i.working_directory_switch_generation()),
        Some(2)
    );
}

#[tokio::test]
async fn already_present_replaces_stale_switch_in_actor_memory() {
    let generation = NonZeroU64::new(3).unwrap();
    let mut h =
        TestHarness::with_manual_persistence_ack(vec![ConversationItem::working_directory_switch(
            "stale",
            generation.get(),
        )]);
    let handle = h.handle.clone();
    let task = tokio::spawn(async move {
        handle
            .append_working_directory_switch_and_ack("candidate".into(), generation)
            .await
    });
    h.persistence_rx
        .next_persistence_ack()
        .await
        .unwrap()
        .send(Ok(StrictAppendAck::AlreadyPresent(
            ConversationItem::working_directory_switch("authoritative", generation.get()),
        )))
        .unwrap();

    assert!(matches!(
        task.await.unwrap().unwrap(),
        StrictAppendAck::AlreadyPresent(item) if item.text_content() == "authoritative"
    ));
    let conversation = h.handle.get_conversation().await;
    assert_eq!(conversation.len(), 1);
    assert_eq!(
        conversation.first().map(|i| i.text_content()).as_deref(),
        Some("authoritative")
    );
}

#[tokio::test]
async fn committed_already_present_replaces_retry_candidate_in_actor_memory() {
    let generation = NonZeroU64::new(4).unwrap();
    let mut h =
        TestHarness::with_manual_persistence_ack(vec![ConversationItem::working_directory_switch(
            "retry candidate",
            generation.get(),
        )]);
    let handle = h.handle.clone();
    let task = tokio::spawn(async move {
        handle
            .append_working_directory_switch_and_ack("another retry".into(), generation)
            .await
    });
    h.persistence_rx
        .next_persistence_ack()
        .await
        .unwrap()
        .send(Err(crate::StrictAppendError::Committed {
            acknowledgement: StrictAppendAck::AlreadyPresent(
                ConversationItem::working_directory_switch("authoritative", generation.get()),
            ),
            source: std::io::Error::other("summary failed"),
        }))
        .unwrap();

    assert!(matches!(
        task.await.unwrap(),
        Err(crate::StrictAppendError::Committed {
            acknowledgement: StrictAppendAck::AlreadyPresent(item),
            ..
        }) if item.text_content() == "authoritative"
    ));
    let conversation = h.handle.get_conversation().await;
    assert_eq!(conversation.len(), 1);
    assert_eq!(
        conversation.first().map(|i| i.text_content()).as_deref(),
        Some("authoritative")
    );
}

#[tokio::test]
async fn dropped_storage_reply_is_indeterminate_and_leaves_memory_unchanged() {
    let mut h = TestHarness::with_manual_persistence_ack(vec![]);
    let handle = h.handle.clone();
    let task = tokio::spawn(async move {
        handle
            .append_working_directory_switch_and_ack(
                "moved".into(),
                std::num::NonZeroU64::new(2).unwrap(),
            )
            .await
    });
    drop(h.persistence_rx.next_persistence_ack().await.unwrap());
    assert!(matches!(
        task.await.unwrap(),
        Err(crate::StrictAppendError::Indeterminate(_))
    ));
    assert!(h.handle.get_conversation().await.is_empty());
}

#[tokio::test]
async fn uncommitted_storage_error_leaves_actor_memory_unchanged() {
    let mut h = TestHarness::with_manual_persistence_ack(vec![]);
    let handle = h.handle.clone();
    let task = tokio::spawn(async move {
        handle
            .append_working_directory_switch_and_ack(
                "moved".into(),
                std::num::NonZeroU64::new(2).unwrap(),
            )
            .await
    });
    let persistence_ack = h.persistence_rx.next_persistence_ack().await.unwrap();
    persistence_ack
        .send(Err(crate::StrictAppendError::NotCommitted(
            std::io::Error::other("append failed"),
        )))
        .unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(h.handle.get_conversation().await.is_empty());
}

#[tokio::test]
async fn push_assistant_response_appends_and_persists() {
    let mut h = TestHarness::new();
    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);

    let records = h.drain_persistence();
    assert_eq!(records.len(), 1);
}

#[tokio::test]
async fn push_tool_result_appends_and_persists() {
    let mut h = TestHarness::new();
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "result"));

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);

    let records = h.drain_persistence();
    assert_eq!(records.len(), 1);
}

#[tokio::test]
async fn record_token_usage_emits_event() {
    let mut h = TestHarness::new();
    h.handle.record_token_usage(1000);
    let event = h.next_event().await;
    assert!(matches!(
        event,
        ChatStateEvent::TokensUpdated { total_tokens: 1000 }
    ));

    let tokens = h.handle.get_total_tokens().await;
    assert_eq!(tokens, 1000);
}

#[tokio::test]
async fn record_last_turn_usage_round_trip() {
    use xai_grok_sampling_types::TokenUsage;

    let h = TestHarness::new();

    // Initial state: nothing stashed.
    assert!(h.handle.get_last_turn_usage().await.is_none());

    let usage = TokenUsage {
        prompt_tokens: 1234,
        completion_tokens: 56,
        total_tokens: 1290,
        reasoning_tokens: 0,
        cached_prompt_tokens: 800,
        cache_creation_prompt_tokens: 0,
        cache_creation_5m_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
    };
    h.handle.record_last_turn_usage(usage.clone());

    let got = h.handle.get_last_turn_usage().await.expect("usage stashed");
    assert_eq!(got.prompt_tokens, 1234);
    assert_eq!(got.completion_tokens, 56);
    assert_eq!(got.cached_prompt_tokens, 800);

    // Subsequent record overwrites.
    let next = TokenUsage {
        prompt_tokens: 9999,
        completion_tokens: 1,
        total_tokens: 10000,
        reasoning_tokens: 0,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        cache_creation_5m_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
    };
    h.handle.record_last_turn_usage(next);
    let got2 = h
        .handle
        .get_last_turn_usage()
        .await
        .expect("overwritten usage");
    assert_eq!(got2.prompt_tokens, 9999);
    assert_eq!(got2.cached_prompt_tokens, 0);
}

#[tokio::test]
async fn prompt_usage_ledger_via_handle_resets_and_clears() {
    use xai_grok_sampling_types::TokenUsage;

    let call = TokenUsage {
        prompt_tokens: 10,
        completion_tokens: 2,
        total_tokens: 12,
        reasoning_tokens: 0,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        cache_creation_5m_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
    };

    let h = TestHarness::new();
    h.handle
        .record_model_call_usage(Some("m".into()), call.clone(), None, None);
    h.handle
        .record_model_call_usage(None, call.clone(), None, None);
    assert_eq!(
        h.handle
            .try_get_prompt_usage()
            .await
            .unwrap()
            .expect("prompt ledger")
            .totals
            .model_calls,
        2
    );
    h.handle.increment_prompt_index();
    assert!(
        h.handle
            .try_get_prompt_usage()
            .await
            .ok()
            .flatten()
            .is_none()
    );
    assert_eq!(
        h.handle
            .try_get_session_usage()
            .await
            .expect("actor alive")
            .totals
            .model_calls,
        2
    );

    h.handle
        .record_model_call_usage(Some("m".into()), call.clone(), None, None);
    let snap = h.handle.snapshot().await.unwrap();
    h.handle.restore_snapshot(snap);
    assert!(
        h.handle
            .try_get_prompt_usage()
            .await
            .ok()
            .flatten()
            .is_none()
    );

    h.handle
        .record_model_call_usage(Some("m".into()), call, None, None);
    h.handle.truncate_to_prompt_index(0).await;
    assert!(
        h.handle
            .try_get_prompt_usage()
            .await
            .ok()
            .flatten()
            .is_none()
    );
}

#[tokio::test]
async fn estimated_tokens_tracks_tool_result_delta() {
    let h = TestHarness::new();
    h.handle.record_token_usage(100_000);

    // Push a tool result with 4000 chars → ~1000 estimated tokens
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "x".repeat(4000)));

    let estimated = h.handle.get_estimated_total_tokens().await;
    assert_eq!(estimated, 101_000); // 100K model-reported + 1K delta

    // model-reported total_tokens is unchanged
    let actual = h.handle.get_total_tokens().await;
    assert_eq!(actual, 100_000);
}

#[tokio::test]
async fn estimated_tokens_resets_on_model_response() {
    let h = TestHarness::new();
    h.handle.record_token_usage(100_000);
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "x".repeat(4000)));

    assert_eq!(h.handle.get_estimated_total_tokens().await, 101_000);

    // Model responds with a new total — delta resets
    h.handle.record_token_usage(105_000);
    assert_eq!(h.handle.get_estimated_total_tokens().await, 105_000);
    assert_eq!(h.handle.get_total_tokens().await, 105_000);
}

#[tokio::test]
async fn estimated_tokens_tracks_synthetic_user_message_delta() {
    let h = TestHarness::new();
    h.handle.record_token_usage(100_000);

    // Simulate a 4MB background-task completion notification pushed as a
    // synthetic User item between turns.
    h.handle.push_user_message(ConversationItem::user(
        "Background task completed:\n".to_string() + &"x".repeat(4_000_000),
    ));

    let estimated = h.handle.get_estimated_total_tokens().await;
    // 100K model-reported + ~1M tokens for the 4MB reminder.
    assert!(
        (1_099_000..=1_101_000).contains(&estimated),
        "expected ~1.1M tokens estimated, got {estimated}",
    );

    // model-reported `total_tokens` is unchanged — only the delta moved.
    assert_eq!(h.handle.get_total_tokens().await, 100_000);
}

/// Regression: a normal user prompt pushed at turn start must increment the delta.
/// The bump is voided when the model responds and usage already includes the prompt.
#[tokio::test]
async fn estimated_tokens_tracks_real_user_message_and_resets_on_response() {
    let h = TestHarness::new();
    h.handle.record_token_usage(100_000);

    // Real user turn — 4000 chars / 4 = ~1000 tokens.
    h.handle
        .push_user_message(ConversationItem::user("u".repeat(4000)));

    let pre = h.handle.get_estimated_total_tokens().await;
    assert!(
        (101_000..=101_010).contains(&pre),
        "expected ~101K after user push, got {pre}",
    );

    // Model responds; the API's `usage.total_tokens` already includes
    // the new user message. Delta must reset to zero.
    h.handle.record_token_usage(103_000);
    assert_eq!(h.handle.get_estimated_total_tokens().await, 103_000);
    assert_eq!(h.handle.get_total_tokens().await, 103_000);
}

/// Regression: pushing the assistant response back must NOT bump the delta.
/// The model already counted it in `usage.completion_tokens`; bumping again double-counts.
#[tokio::test]
async fn assistant_response_push_does_not_bump_estimated_delta() {
    let h = TestHarness::new();
    h.handle.record_token_usage(100_000);
    h.handle
        .push_assistant_response(ConversationItem::assistant("a".repeat(4000)));

    let estimated = h.handle.get_estimated_total_tokens().await;
    assert_eq!(
        estimated, 100_000,
        "assistant push must not increment the delta (already in `usage.total_tokens`)"
    );
}

#[tokio::test]
async fn provider_counted_model_output_persists_without_bumping_estimate() {
    let h = TestHarness::new();
    h.handle.record_token_usage(100_000);
    h.handle.push_model_output(ConversationItem::Reasoning(
        xai_grok_sampling_types::synthesized_reasoning_item("r".repeat(4_000)).into(),
    ));

    assert!(matches!(
        h.handle.get_conversation().await.as_slice(),
        [ConversationItem::Reasoning(_)]
    ));
    assert_eq!(h.handle.get_estimated_total_tokens().await, 100_000);
}

#[tokio::test]
async fn estimated_tokens_resets_on_truncate() {
    let mut h = TestHarness::new();
    h.handle.record_token_usage(100_000);
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle.increment_prompt_index();
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "x".repeat(4000)));

    assert_eq!(h.handle.get_estimated_total_tokens().await, 101_000);

    // Rewind removes the tool result — delta must reset
    h.drain_events();
    h.handle.truncate_to_prompt_index(0).await;
    let post_rewind = h.handle.get_estimated_total_tokens().await;
    assert!(
        post_rewind < 100_000,
        "post-rewind tokens should reflect truncated conversation, not stale model count"
    );
}

#[tokio::test]
async fn increment_prompt_index_emits_event() {
    let mut h = TestHarness::new();
    h.handle.increment_prompt_index();
    let event = h.next_event().await;
    assert!(matches!(
        event,
        ChatStateEvent::PromptIndexChanged { new_index: 1 }
    ));

    let idx = h.handle.get_prompt_index().await;
    assert_eq!(idx, 1);
}

#[tokio::test]
async fn replace_conversation_persists_and_emits_reset() {
    let mut h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("a"));
    h.handle.push_user_message(ConversationItem::user("b"));

    // Drain the two Message records
    let _ = h.handle.get_conversation().await; // sync point
    h.drain_persistence();

    let new_items = vec![ConversationItem::system("compacted")];
    h.handle.replace_conversation(new_items);

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);

    let records = h.drain_persistence();
    assert_eq!(records.len(), 1);
    assert!(matches!(
        records.first(),
        Some(PersistenceRecord::ReplaceHistory(_))
    ));
}

#[tokio::test]
async fn strip_conversation_images_replaces_only_listed_urls_and_persists() {
    let mut user = match ConversationItem::user("look at this") {
        ConversationItem::User(u) => u,
        _ => unreachable!(),
    };
    user.add_image("data:image/png;base64,AAAA");
    let mut later = match ConversationItem::user("and this one") {
        ConversationItem::User(u) => u,
        _ => unreachable!(),
    };
    later.add_image("data:image/png;base64,BBBB");
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::User(user),
        ConversationItem::User(later),
    ]);

    let outcome = h
        .handle
        .strip_conversation_images(vec!["data:image/png;base64,AAAA".into()])
        .await;
    assert_eq!(
        outcome,
        crate::StripOutcome::Applied { stripped: 1 },
        "ack must carry the disk-applied count"
    );

    let conv = h.handle.get_conversation().await; // sync point
    assert_eq!(
        conv.len(),
        2,
        "in-place strip must not add or remove conversation items"
    );
    let Some(ConversationItem::User(u)) = conv.first() else {
        panic!("expected user item");
    };
    assert!(
        u.content
            .iter()
            .all(|p| !matches!(p, xai_grok_sampling_types::ContentPart::Image { .. })),
        "listed image part must be replaced"
    );
    let Some(ConversationItem::User(survivor)) = conv.get(1) else {
        panic!("expected user item");
    };
    assert!(
        survivor
            .content
            .iter()
            .any(|p| matches!(p, xai_grok_sampling_types::ContentPart::Image { .. })),
        "unlisted image must survive the scoped strip"
    );

    let records = h.drain_persistence();
    // The recoverability contract: strip rewrites go through the single
    // backup-gated flavor, never the plain, unguarded ReplaceHistory.
    assert!(
        records
            .iter()
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistoryForStrip(_))),
        "strip must persist via the backup-gated flavor, got {records:?}"
    );
    assert!(
        !records
            .iter()
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistory(_))),
        "strip must not use the unguarded replace, got {records:?}"
    );
}

#[tokio::test]
async fn strip_conversation_images_does_not_reseed_provider_tokens() {
    let mut user = match ConversationItem::user("look at this") {
        ConversationItem::User(u) => u,
        _ => unreachable!(),
    };
    user.add_image("data:image/png;base64,AAAA");
    let mut h = TestHarness::with_conversation(vec![ConversationItem::User(user)]);
    h.handle.record_token_usage(100_000);
    let _ = h.handle.get_total_tokens().await;
    h.drain_events();

    let outcome = h
        .handle
        .strip_conversation_images(vec!["data:image/png;base64,AAAA".into()])
        .await;
    assert_eq!(
        outcome,
        crate::StripOutcome::Applied { stripped: 1 },
        "ack must carry the disk-applied count"
    );

    assert_eq!(
        h.handle.get_total_tokens().await,
        100_000,
        "provider total must survive a surgical strip"
    );
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, ChatStateEvent::ConversationReset { .. })),
        "strip must not emit ConversationReset"
    );
}

/// The honest-failure half of the contract: a failed disk write must
/// surface as WriteFailed (never as Applied), so nobody tells the user a
/// still-poisoned file was cleaned.
#[tokio::test]
async fn strip_conversation_images_reports_write_failure() {
    let mut user = match ConversationItem::user("look at this") {
        ConversationItem::User(u) => u,
        _ => unreachable!(),
    };
    user.add_image("data:image/png;base64,AAAA");
    let (mock, persistence_rx) = MockChatPersistence::new_failing_strip_writes();
    let h = TestHarness::with_persistence(
        vec![ConversationItem::User(user)],
        test_config(),
        mock,
        persistence_rx,
    );

    let outcome = h
        .handle
        .strip_conversation_images(vec!["data:image/png;base64,AAAA".into()])
        .await;
    assert_eq!(
        outcome,
        crate::StripOutcome::WriteFailed { stripped: 1 },
        "a failed disk write must never read as Applied"
    );
}

#[tokio::test]
async fn strip_conversation_images_is_a_noop_without_images() {
    let mut h = TestHarness::with_conversation(vec![ConversationItem::user("plain text")]);

    let outcome = h
        .handle
        .strip_conversation_images(vec!["data:image/png;base64,AAAA".into()])
        .await;
    assert_eq!(
        outcome,
        crate::StripOutcome::NoMatch,
        "no match must be typed, not a fake success"
    );

    let conv = h.handle.get_conversation().await; // sync point
    assert_eq!(conv.len(), 1);
    assert!(
        h.drain_persistence().is_empty(),
        "no images stripped must mean no persistence write"
    );
}

#[tokio::test]
async fn strip_model_bound_history_drops_reasoning_and_backend_tool_call() {
    // XSWITCH-1 (apex-ayl.58): the persisted form of the sampler's in-flight
    // model-bound strip. The recoverability contract mirrors the image strip:
    // the rewrite goes through the single backup-gated, disk-acked flavor.
    let web_search: xai_grok_sampling_types::rs::WebSearchToolCall =
        serde_json::from_value(serde_json::json!({
            "action": {"type": "search", "query": "opaque state"},
            "id": "ws_mbs",
            "status": "completed"
        }))
        .expect("valid web search fixture");
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::user("q1"),
        ConversationItem::Reasoning(xai_grok_sampling_types::rs::ReasoningItem {
            id: Some("rs_mbs".to_string()),
            summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                xai_grok_sampling_types::rs::SummaryTextContent {
                    text: "private continuation".to_string(),
                },
            )],
            content: None,
            encrypted_content: Some("provider-signature".to_string()),
            status: None,
        }.into()),
        ConversationItem::BackendToolCall(xai_grok_sampling_types::BackendToolCallItem {
            kind: xai_grok_sampling_types::BackendToolKind::WebSearch(web_search),
        }),
        ConversationItem::assistant("a1"),
    ]);

    let outcome = h.handle.strip_model_bound_history().await;
    assert_eq!(
        outcome,
        crate::StripOutcome::Applied { stripped: 2 },
        "ack must carry the disk-applied count"
    );

    let conv = h.handle.get_conversation().await; // sync point
    assert_eq!(
        conv.len(),
        2,
        "the portable user + assistant items survive the strip"
    );
    assert!(
        conv.iter().all(|item| {
            !matches!(
                item,
                ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)
            )
        }),
        "no model-bound items remain in stored history"
    );

    let records = h.drain_persistence();
    assert!(
        records
            .iter()
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistoryForStrip(_))),
        "the strip must persist via the backup-gated flavor, got {records:?}"
    );
    assert!(
        !records
            .iter()
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistory(_))),
        "the strip must not use the unguarded replace, got {records:?}"
    );
}

#[tokio::test]
async fn strip_model_bound_history_is_a_noop_without_model_bound_items() {
    // XSWITCH-1: an already-portable history (e.g. a rewind replaced it after the
    // strip event was buffered) must not write or ack.
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::user("q"),
        ConversationItem::assistant("a"),
    ]);
    let outcome = h.handle.strip_model_bound_history().await;
    assert_eq!(
        outcome,
        crate::StripOutcome::NoMatch,
        "no match must be typed, not a fake success"
    );
    let conv = h.handle.get_conversation().await; // sync point
    assert_eq!(conv.len(), 2);
    assert!(
        h.drain_persistence().is_empty(),
        "a no-match strip must not persist"
    );
}

#[tokio::test]
async fn compaction_reseed_carries_provider_overhead() {
    let h = TestHarness::new();
    // ~1k estimated tokens; provider reports 51k → 50k overhead.
    h.handle
        .push_user_message(ConversationItem::user("x".repeat(4000)));
    h.handle.record_token_usage(51_000);

    let compacted = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("summary ".repeat(500)),
    ];
    h.handle.replace_conversation_for_compaction(compacted);

    let total = h.handle.get_total_tokens().await;
    let estimate_only = 1_000u64;
    assert!(
        total > estimate_only * 10,
        "reseed must carry provider overhead, got {total}"
    );
    assert!(
        total <= 51_000,
        "reseed must never exceed the pre-compaction provider total, got {total}"
    );
}

#[tokio::test]
async fn compaction_reseed_scales_overhead_down_with_deleted_content() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("x".repeat(160_000)));
    let estimate_at_response =
        crate::estimate_conversation_tokens(&h.handle.get_conversation().await);
    assert_eq!(estimate_at_response, 40_000);
    let provider_total = 87_000;
    h.handle.record_token_usage(provider_total);

    let compacted = vec![ConversationItem::user("z".repeat(12_000))];
    let compacted_estimate = crate::estimate_conversation_tokens(&compacted);
    assert_eq!(compacted_estimate, 3_000);
    h.handle.replace_conversation_for_compaction(compacted);

    let total = h.handle.get_total_tokens().await;
    assert_eq!(total, 6_525, "expected ratio-scaled overhead, got {total}");
    let additive_model = compacted_estimate + (provider_total - estimate_at_response);
    assert_eq!(additive_model, 50_000);
    assert!(
        total < additive_model / 4,
        "ratio reseed ({total}) must be far below the additive over-count ({additive_model})"
    );
    assert!(
        total > compacted_estimate,
        "some overhead must still be carried"
    );
}

#[tokio::test]
async fn compaction_reseed_excludes_post_response_deltas_from_overhead() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("y".repeat(4000)));
    h.handle.record_token_usage(11_000);
    h.handle
        .push_tool_result(ConversationItem::tool_result("c1", "z".repeat(100_000)));

    let compacted = vec![ConversationItem::user("s".repeat(2_000))];
    h.handle.replace_conversation_for_compaction(compacted);

    let total = h.handle.get_total_tokens().await;
    assert_eq!(
        total, 5_500,
        "overhead ratio must be measured against the last-response estimate \
         (1k), not the live estimate inflated by the 25k post-response tool \
         result, got {total}"
    );
}

#[tokio::test]
async fn compaction_overhead_unaffected_by_pruning_after_last_response() {
    let h = TestHarness::new();

    // 12 turns of large tool results so default pruning (10-turn age) fires.
    let mut conv = Vec::new();
    for i in 0..12 {
        conv.push(ConversationItem::user(format!("q{i}")));
        conv.push(ConversationItem::tool_result(
            format!("call-{i}"),
            "x".repeat(200_000),
        ));
    }
    h.handle.replace_conversation(conv.clone());
    for _ in 0..12 {
        h.handle.increment_prompt_index();
    }

    let estimate_at_response = crate::estimate_conversation_tokens(&conv);
    let provider_total = estimate_at_response + estimate_at_response / 2;
    h.handle.record_token_usage(provider_total);

    // Triggers pruning: old tool results are hard-cleared in place.
    h.handle.push_user_message(ConversationItem::user("new q"));
    let pruned_estimate = crate::estimate_conversation_tokens(&h.handle.get_conversation().await);
    assert!(
        pruned_estimate + 20_000 < estimate_at_response,
        "test setup must actually prune ({pruned_estimate} vs {estimate_at_response})"
    );

    let compacted = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("z".repeat(8_000)),
    ];
    let compacted_estimate = crate::estimate_conversation_tokens(&compacted);
    h.handle.replace_conversation_for_compaction(compacted);

    let total = h.handle.get_total_tokens().await;
    let expected = (compacted_estimate as f64
        * (provider_total as f64 / estimate_at_response as f64))
        .round() as u64;
    assert_eq!(
        total, expected,
        "overhead ratio must come from the snapshot at the last response, \
         not be inflated by content pruned afterwards"
    );
}

#[tokio::test]
async fn restore_snapshot_preserves_frozen_estimate_for_overhead() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("q".repeat(4000)));
    let frozen = crate::estimate_conversation_tokens(&h.handle.get_conversation().await);
    let provider_total = frozen + 30_000;
    h.handle.record_token_usage(provider_total);

    // Rewind-style restore: trim the conversation, keep token fields.
    let mut snap = h.handle.snapshot().await.unwrap();
    assert_eq!(snap.estimate_at_last_response, frozen);
    snap.conversation.truncate(0);
    h.handle.restore_snapshot(snap);

    let compacted = vec![ConversationItem::user("z".repeat(400))];
    let compacted_estimate = crate::estimate_conversation_tokens(&compacted);
    h.handle.replace_conversation_for_compaction(compacted);

    let expected =
        (compacted_estimate as f64 * (provider_total as f64 / frozen as f64)).round() as u64;
    assert_eq!(
        h.handle.get_total_tokens().await,
        expected,
        "overhead ratio must use the frozen estimate carried through the snapshot"
    );
}

#[tokio::test]
async fn restore_snapshot_without_frozen_estimate_falls_back_to_recompute() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("q".repeat(4000)));
    let provider_total = 31_000;
    h.handle.record_token_usage(provider_total);

    // Pre-field snapshot (serde default): estimate_at_last_response == 0.
    let mut snap = h.handle.snapshot().await.unwrap();
    snap.estimate_at_last_response = 0;
    h.handle.restore_snapshot(snap);
    let recomputed = crate::estimate_conversation_tokens(&h.handle.get_conversation().await);

    let compacted = vec![ConversationItem::user("z".repeat(400))];
    let compacted_estimate = crate::estimate_conversation_tokens(&compacted);
    h.handle.replace_conversation_for_compaction(compacted);

    let total = h.handle.get_total_tokens().await;
    let expected =
        (compacted_estimate as f64 * (provider_total as f64 / recomputed as f64)).round() as u64;
    assert_eq!(
        total, expected,
        "legacy snapshots must fall back to re-estimating the restored conversation"
    );
}

#[tokio::test]
async fn compaction_reseed_without_provider_count_matches_plain_estimate() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("hello"));

    let compacted = vec![ConversationItem::user("w".repeat(8000))];
    h.handle.replace_conversation_for_compaction(compacted);

    let total = h.handle.get_total_tokens().await;
    assert_eq!(
        total, 2_000,
        "fresh-session reseed must be the raw estimate"
    );
}

#[tokio::test]
async fn non_compaction_replace_carries_confirmed_total() {
    // Estimates run high vs the provider count (retained reasoning never
    // reaches the wire): a rewind/mode-switch/goal-prune replace must scale
    // from the confirmed count, not reseed to the raw estimate.
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("x".repeat(4000)));
    h.handle.record_token_usage(500);
    // Estimate at last response = 1_000, confirmed = 500 → ratio 0.5.

    h.handle
        .replace_conversation(vec![ConversationItem::user("q".repeat(4000))]);

    let total = h.handle.get_total_tokens().await;
    assert_eq!(
        total, 500,
        "same-size replace carries the provider-confirmed count"
    );
}

#[tokio::test]
async fn replace_never_increases_total_tokens() {
    // A growing replace (harness rebuild injecting AGENTS.md) is capped at the
    // confirmed total; the brief under-count self-heals on the next usage.
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("x".repeat(4000)));
    h.handle.record_token_usage(1_500);

    h.handle
        .replace_conversation(vec![ConversationItem::user("q".repeat(40_000))]);

    assert_eq!(h.handle.get_total_tokens().await, 1_500);
}

#[tokio::test]
async fn truncate_scales_from_confirmed_total() {
    // Rewind sibling path: `TruncateToPromptIndex` must use the same carry as
    // `replace_conversation`.
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("x".repeat(4000)));
    h.handle.increment_prompt_index();
    h.handle
        .push_user_message(ConversationItem::user("y".repeat(4000)));
    h.handle.increment_prompt_index();
    h.handle.record_token_usage(1_000);
    // Estimate at last response = 2_000, confirmed = 1_000 → ratio 0.5.

    h.handle.truncate_to_prompt_index(1).await;

    // Keeps the first user item (raw estimate 1_000) → scaled to 500.
    assert_eq!(h.handle.get_total_tokens().await, 500);
}

#[tokio::test]
async fn flush_calls_persistence_flush() {
    let mut h = TestHarness::new();
    h.handle.flush();

    // Use a query as sync point to ensure flush was processed
    let _ = h.handle.get_prompt_index().await;

    let records = h.drain_persistence();
    assert_eq!(records.len(), 1);
    assert!(matches!(records.first(), Some(PersistenceRecord::Flush)));
}

// ============================================================================
// Query tests
// ============================================================================

#[tokio::test]
async fn get_conversation_returns_current_state() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("msg1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("resp1"));

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 2);
}

#[tokio::test]
async fn replace_system_head_swaps_head_and_preserves_turns() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("old"),
        ConversationItem::user("hi"),
        ConversationItem::assistant("yo"),
    ]);
    let changed = h.handle.replace_system_head("new prompt").await;
    assert_eq!(changed, Some(true));
    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 3, "must not wipe user/assistant turns");
    assert!(
        matches!(conv.first(), Some(ConversationItem::System(s)) if s.content.as_ref() == "new prompt")
    );
    assert!(matches!(conv.get(1), Some(ConversationItem::User(_))));
    assert!(matches!(conv.get(2), Some(ConversationItem::Assistant(_))));
}

#[tokio::test]
async fn replace_system_head_noop_when_head_matches_modulo_newline() {
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::system("same\n"),
        ConversationItem::user("hi"),
    ]);
    let _ = h.drain_persistence(); // clear any seed writes
    let changed = h.handle.replace_system_head("same").await;
    assert_eq!(
        changed,
        Some(false),
        "trailing-newline-only diff is a no-op"
    );
    let conv = h.handle.get_conversation().await;
    assert!(
        matches!(conv.first(), Some(ConversationItem::System(s)) if s.content.as_ref() == "same\n")
    );
    assert!(
        h.drain_persistence().is_empty(),
        "a no-op must not re-persist"
    );
}

#[tokio::test]
async fn replace_system_head_inserts_when_absent() {
    let h = TestHarness::with_conversation(vec![ConversationItem::user("hi")]);
    let changed = h.handle.replace_system_head("sys").await;
    assert_eq!(changed, Some(true));
    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 2, "inserts System at head, keeps the user turn");
    assert!(
        matches!(conv.first(), Some(ConversationItem::System(s)) if s.content.as_ref() == "sys")
    );
    assert!(matches!(conv.get(1), Some(ConversationItem::User(_))));
}

/// Lost-update safety: an item pushed just before the head swap survives.
/// Both operations serialize through the actor mailbox, so a mid-turn reconnect is safe.
#[tokio::test]
async fn replace_system_head_retains_concurrently_pushed_item() {
    let h = TestHarness::with_conversation(vec![ConversationItem::system("old")]);
    h.handle
        .push_assistant_response(ConversationItem::assistant("in-flight turn output"));
    let changed = h.handle.replace_system_head("new").await;
    assert_eq!(changed, Some(true));
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        2,
        "the item pushed before the swap must not be lost"
    );
    assert!(
        matches!(conv.first(), Some(ConversationItem::System(s)) if s.content.as_ref() == "new")
    );
    assert!(matches!(conv.get(1), Some(ConversationItem::Assistant(_))));
}

/// A head swap during an active turn capture must not drop the in-flight captured tail.
/// `mem::take` before `replace_conversation` snapshotted emptied the tail (panic in dev, truncated in release).
#[tokio::test]
async fn replace_system_head_preserves_active_turn_capture() {
    let h = TestHarness::with_conversation(vec![ConversationItem::system("old")]);
    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("hello"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("in-flight"));

    let changed = h.handle.replace_system_head("new prompt").await;
    assert_eq!(changed, Some(true));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");
    assert_eq!(
        capture.messages.len(),
        2,
        "mid-turn head swap must not drop the captured turn tail"
    );
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(_))
    ));
}

#[tokio::test]
async fn empty_conversation_queries_return_defaults() {
    let h = TestHarness::new();
    assert!(h.handle.get_conversation().await.is_empty());
    assert_eq!(h.handle.get_prompt_index().await, 0);
    assert_eq!(h.handle.get_total_tokens().await, 0);
    assert!(h.handle.get_agent_edited_paths().await.is_empty());
}

#[tokio::test]
async fn check_auto_compact_triggers_at_threshold() {
    let h = TestHarness::with_context_window(10000);
    h.handle.record_token_usage(8600);
    let _ = h.handle.get_total_tokens().await;

    let trigger = h.handle.check_auto_compact_needed(85).await;
    assert!(trigger.is_some());
    let t = trigger.unwrap();
    assert_eq!(t.total_tokens, 8600);
    assert_eq!(t.context_window.get(), 10000);
    assert_eq!(t.utilization_percent, 86);
}

// ============================================================================
// Edge-case / integration tests
// ============================================================================

#[tokio::test]
async fn record_agent_edited_path_deduplicates() {
    let h = TestHarness::new();
    h.handle.record_agent_edited_path("src/main.rs".to_string());
    h.handle.record_agent_edited_path("src/main.rs".to_string());
    h.handle.record_agent_edited_path("src/lib.rs".to_string());

    let paths = h.handle.get_agent_edited_paths().await;
    assert_eq!(paths.len(), 2);
}

#[tokio::test]
async fn cache_prompt_text_appends_in_order() {
    let h = TestHarness::new();
    h.handle.cache_prompt_text("first".to_string());
    h.handle.cache_prompt_text("second".to_string());
    h.handle.cache_prompt_text("third".to_string());

    let snap = h.handle.snapshot().await.unwrap();
    assert_eq!(snap.prompt_texts, vec!["first", "second", "third"]);
}

#[tokio::test]
async fn update_sampling_config_is_queryable() {
    let h = TestHarness::new();
    let new_config = SamplingConfig {
        base_url: "https://new.example.com".to_string(),
        model: "grok-3".to_string(),
        max_completion_tokens: Some(4096),
        temperature: Some(0.5),
        max_retries: Some(6),
        rate_limit_retry_threshold: Some(4),
        context_window: NonZeroU64::new(200_000).unwrap(),
        ..Default::default()
    };
    h.handle.update_sampling_config(new_config.clone());

    let config = h.handle.get_sampling_config().await.unwrap();
    assert_eq!(config.model, "grok-3");
    assert_eq!(config.context_window, NonZeroU64::new(200_000).unwrap());
    assert_eq!(config.max_retries, Some(6));
    assert_eq!(config.rate_limit_retry_threshold, Some(4));
}

#[tokio::test]
async fn notification_meta_reflects_timing() {
    let h = TestHarness::new();
    h.handle.record_stream_start(1000);
    h.handle.record_turn_start(2000);

    let meta = h.handle.get_notification_meta().await.unwrap();
    assert_eq!(meta.stream_start_ms, Some(1000));
    assert_eq!(meta.turn_start_ms, Some(2000));
}

#[tokio::test]
async fn handle_clone_is_cheap_and_works() {
    let h = TestHarness::new();
    let handle2 = h.handle.clone();
    handle2.push_user_message(ConversationItem::user("from clone"));

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);
}

#[tokio::test]
async fn multiple_push_and_query_interleave() {
    let h = TestHarness::new();
    for i in 0..10 {
        h.handle
            .push_user_message(ConversationItem::user(format!("msg-{i}")));
    }
    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 10);
}

#[tokio::test]
async fn record_compaction_at_is_reflected_in_snapshot() {
    let h = TestHarness::new();
    h.handle.record_compaction_at(3);
    let snap = h.handle.snapshot().await.unwrap();
    assert_eq!(snap.last_compaction_prompt_index, Some(3));
}

#[tokio::test]
async fn truncate_removes_items_after_target_prompt_index() {
    let mut h = TestHarness::new();

    // Build 3 turns: system + 3x (user + assistant)
    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle.increment_prompt_index(); // 1
    h.handle.cache_prompt_text("q1".to_string());
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));

    h.handle.push_user_message(ConversationItem::user("q2"));
    h.handle.increment_prompt_index(); // 2
    h.handle.cache_prompt_text("q2".to_string());
    h.handle
        .push_assistant_response(ConversationItem::assistant("a2"));

    h.handle.push_user_message(ConversationItem::user("q3"));
    h.handle.increment_prompt_index(); // 3
    h.handle.cache_prompt_text("q3".to_string());
    h.handle
        .push_assistant_response(ConversationItem::assistant("a3"));

    // Sync + drain
    let _ = h.handle.get_prompt_index().await;
    h.drain_events();
    h.drain_persistence();

    // Truncate to prompt_index 1 → keep sys, q1, a1 (stop before q2)
    h.handle.truncate_to_prompt_index(1).await;

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 3); // sys + q1 + a1
    let idx = h.handle.get_prompt_index().await;
    assert_eq!(idx, 1);

    let snap = h.handle.snapshot().await.unwrap();
    assert_eq!(snap.prompt_texts, vec!["q1"]);

    // Verify persistence was called
    let records = h.drain_persistence();
    assert!(
        records
            .iter()
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistory(_)))
    );
}

#[tokio::test]
async fn truncate_to_zero_keeps_only_system() {
    let mut h = TestHarness::new();

    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle.increment_prompt_index();
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));

    let _ = h.handle.get_prompt_index().await;
    h.drain_events();

    h.handle.truncate_to_prompt_index(0).await;

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1); // just "sys"
    assert!(matches!(conv.first(), Some(ConversationItem::System(_))));
    assert_eq!(h.handle.get_prompt_index().await, 0);
}

#[tokio::test]
async fn truncate_is_noop_when_already_at_target() {
    let mut h = TestHarness::new();
    h.handle.increment_prompt_index(); // 1

    let _ = h.handle.get_prompt_index().await;
    h.drain_events();
    h.drain_persistence();

    h.handle.truncate_to_prompt_index(1).await;
    h.handle.truncate_to_prompt_index(5).await;

    let idx = h.handle.get_prompt_index().await;
    assert_eq!(idx, 1);

    let events = h.drain_events();
    assert!(events.is_empty());
}

// ============================================================================
// Snapshot/restore comprehensive tests
// ============================================================================

#[tokio::test]
async fn snapshot_restore_preserves_all_fields() {
    let h = TestHarness::new();

    // Set up state with non-default values for EVERY field
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));
    h.handle.record_token_usage(999);
    h.handle.increment_prompt_index();
    h.handle.record_agent_edited_path("src/foo.rs".to_string());
    h.handle.record_agent_edited_path("src/bar.rs".to_string());
    h.handle.cache_prompt_text("query 1".to_string());
    h.handle.record_stream_start(12345);
    h.handle.record_turn_start(12340);
    h.handle.record_compaction_at(0);

    let snapshot = h.handle.snapshot().await.unwrap();

    // Mutate everything to different values
    h.handle.replace_conversation(vec![]);
    h.handle.record_token_usage(0);
    h.handle.increment_prompt_index();
    h.handle.record_stream_start(99999);
    h.handle.record_turn_start(99990);
    h.handle.record_compaction_at(99);

    // Verify mutated
    let _ = h.handle.get_prompt_index().await;
    assert!(h.handle.get_conversation().await.is_empty());

    // Restore from snapshot
    h.handle.restore_snapshot(snapshot.clone());

    // Verify ALL fields match
    assert_eq!(
        h.handle.get_conversation().await.len(),
        snapshot.conversation.len()
    );
    assert_eq!(h.handle.get_total_tokens().await, snapshot.total_tokens);
    assert_eq!(h.handle.get_prompt_index().await, snapshot.prompt_index);
    assert_eq!(
        h.handle.get_agent_edited_paths().await,
        snapshot.agent_edited_paths
    );

    let meta = h.handle.get_notification_meta().await.unwrap();
    assert_eq!(meta.stream_start_ms, snapshot.stream_start_ms);
    assert_eq!(meta.turn_start_ms, snapshot.turn_start_ms);

    let restored_snap = h.handle.snapshot().await.unwrap();
    assert_eq!(restored_snap.prompt_texts, snapshot.prompt_texts);
    assert_eq!(
        restored_snap.last_compaction_prompt_index,
        snapshot.last_compaction_prompt_index
    );
}

#[tokio::test]
async fn auto_compact_does_not_trigger_below_threshold() {
    let h = TestHarness::with_context_window(10000);
    h.handle.record_token_usage(8400);
    let _ = h.handle.get_total_tokens().await;

    let trigger = h.handle.check_auto_compact_needed(85).await;
    assert!(trigger.is_none());
}

#[tokio::test]
async fn with_initial_conversation_preserves_items() {
    let items = vec![
        ConversationItem::system("sys prompt"),
        ConversationItem::user("initial msg"),
    ];
    let h = TestHarness::with_conversation(items);
    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 2);
}

// ============================================================================
// BuildConversationRequest tests
// ============================================================================

#[tokio::test]
async fn build_request_includes_all_messages() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("hello"));
    // Sync point
    let _ = h.handle.get_conversation().await;

    let request = h
        .handle
        .build_request(vec![], None, false, None, "conv-1".into(), "req-1".into())
        .await
        .unwrap();
    assert_eq!(request.items.len(), 2);
    assert_eq!(request.x_grok_conv_id, Some("conv-1".to_string()));
    assert_eq!(request.x_grok_req_id, Some("req-1".to_string()));
}

#[tokio::test]
async fn build_request_projects_agent_message_for_model_without_mutating_history() {
    let raw = format!(
        "{}\npayload starts with the exact label",
        crate::compaction_utils::AGENT_MESSAGE_MODEL_LABEL
    );
    let raw_item = ConversationItem::agent_message(&raw);
    let raw_bytes = serde_json::to_vec(&raw_item).unwrap();
    let h = TestHarness::with_conversation(vec![raw_item]);

    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(
        request.items.first().map(|i| i.text_content()),
        Some(format!(
            "{}\n{raw}",
            crate::compaction_utils::AGENT_MESSAGE_MODEL_LABEL
        ))
    );

    let persisted = h.handle.get_conversation().await;
    assert_eq!(persisted.first().map(|i| i.text_content()), Some(raw));
    let Some(persisted0) = persisted.first() else {
        panic!("expected persisted item: {persisted:?}");
    };
    assert_eq!(serde_json::to_vec(persisted0).unwrap(), raw_bytes);
}

#[tokio::test]
async fn build_request_with_empty_conversation() {
    let h = TestHarness::new();
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert!(request.items.is_empty());
}

#[tokio::test]
async fn build_request_preserves_system_message() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("You are a coding assistant."),
        ConversationItem::user("hi"),
    ]);
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(request.items.len(), 2);
    if let Some(ConversationItem::System(sys)) = request.items.first() {
        assert_eq!(sys.content.as_ref(), "You are a coding assistant.");
    } else {
        panic!("expected System item");
    }
}

#[tokio::test]
async fn build_request_injects_memory_reminder() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("You are helpful."),
        ConversationItem::user("hi"),
    ]);
    let request = h
        .handle
        .build_request(
            vec![],
            Some("Remember: user prefers Rust".to_string()),
            false,
            None,
            "c".into(),
            "r".into(),
        )
        .await
        .unwrap();

    if let Some(ConversationItem::System(sys)) = request.items.first() {
        assert!(sys.content.contains("Remember: user prefers Rust"));
        assert!(sys.content.starts_with("You are helpful."));
    } else {
        panic!("expected System item");
    }
}

#[tokio::test]
async fn build_request_injects_memory_when_no_system() {
    let h = TestHarness::with_conversation(vec![ConversationItem::user("hi")]);
    let request = h
        .handle
        .build_request(
            vec![],
            Some("Remember this".to_string()),
            false,
            None,
            "c".into(),
            "r".into(),
        )
        .await
        .unwrap();

    assert_eq!(request.items.len(), 2); // new System + original User
    assert!(matches!(
        request.items.first(),
        Some(ConversationItem::System(_))
    ));
}

#[tokio::test]
async fn build_request_repairs_dangling_tool_calls() {
    use xai_grok_sampling_types::ToolCall;

    // Repair happens in ChatState::new() (called by with_conversation → spawn),
    // not in build_request. Both handler and clone-level repair are no-ops here.
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("do something"),
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call_1".into(),
            name: "my_tool".to_string(),
            arguments: "{}".into(),
        }]),
        // No ToolResult for call_1 — repaired by ChatState::new() before any command.
    ]);

    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();

    // Synthetic ToolResult present (inserted at construction, not at request time).
    assert_eq!(request.items.len(), 4);
    assert!(matches!(
        request.items.get(3),
        Some(ConversationItem::ToolResult(_))
    ));
}

#[tokio::test]
async fn build_request_with_tool_definitions() {
    use xai_grok_sampling_types::{ToolExposure, ToolSpec};

    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ]);

    let tools = vec![ToolSpec {
        name: "read_file".to_string(),
        description: Some("Read a file".to_string()),
        parameters: serde_json::json!({"type": "object"}),
        exposure: ToolExposure::default(),

        namespace: None,
    }];

    let request = h
        .handle
        .build_request(tools, None, false, None, "c".into(), "r".into())
        .await
        .unwrap();

    assert_eq!(request.tools.len(), 1);
    assert_eq!(
        request.tools.first().map(|t| t.name.as_str()),
        Some("read_file")
    );
}

#[tokio::test]
async fn build_request_uses_sampling_config() {
    let config = SamplingConfig {
        base_url: "https://api.example.com".to_string(),
        model: "grok-3".to_string(),
        max_completion_tokens: Some(8192),
        temperature: Some(0.7),
        top_p: Some(0.9),
        context_window: NonZeroU64::new(128_000).unwrap(),
        cache_ttl: Some("1h".to_string()),
        ..Default::default()
    };
    let h = TestHarness::with_config(vec![ConversationItem::user("hi")], config);

    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();

    assert_eq!(request.model, Some("grok-3".to_string()));
    assert_eq!(request.temperature, Some(0.7));
    assert_eq!(request.max_output_tokens, Some(8192));
    assert_eq!(request.top_p, Some(0.9));
    // W1 review nit: close the request_builder.rs hop at value level —
    // SamplerConfig.cache_ttl must land on the built ConversationRequest.
    assert_eq!(request.cache_ttl, Some("1h".to_string()));
}

#[tokio::test]
async fn build_request_does_not_mutate_actor_state() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hi"),
    ]);

    // Build request (which clones + potentially mutates the clone)
    let _ = h
        .handle
        .build_request(
            vec![],
            Some("injected memory".to_string()),
            false,
            None,
            "c".into(),
            "r".into(),
        )
        .await
        .unwrap();

    // Actor's own conversation should be unchanged
    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 2);
    if let Some(ConversationItem::System(sys)) = conv.first() {
        assert_eq!(sys.content.as_ref(), "sys"); // no memory injected into original
    }
}

#[tokio::test]
async fn build_request_can_persist_memory_into_actor_state() {
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hi"),
    ]);

    let request = h
        .handle
        .build_request(
            vec![],
            Some("<memory-context>\nRemember this\n</memory-context>".to_string()),
            true,
            None,
            "c".into(),
            "r".into(),
        )
        .await
        .unwrap();

    if let Some(ConversationItem::System(sys)) = request.items.first() {
        assert!(sys.content.contains("Remember this"));
    } else {
        panic!("expected System item in request");
    }

    let conv = h.handle.get_conversation().await;
    if let Some(ConversationItem::System(sys)) = conv.first() {
        assert!(sys.content.contains("Remember this"));
    } else {
        panic!("expected persisted System item");
    }

    let records = h.drain_persistence();
    assert!(
        records
            .iter()
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistory(items) if matches!(items.first(), Some(ConversationItem::System(sys)) if sys.content.contains("Remember this"))))
    );
}

#[tokio::test]
async fn build_request_with_multiple_tool_calls_and_results() {
    use xai_grok_sampling_types::ToolCall;

    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("do things"),
        ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "tool_a".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "tool_b".to_string(),
                arguments: "{}".into(),
            },
        ]),
        ConversationItem::tool_result("call_1", "result a"),
        ConversationItem::tool_result("call_2", "result b"),
        ConversationItem::assistant("Done!"),
    ]);

    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();

    // All items should pass through (no dangling calls, no pruning needed)
    assert_eq!(request.items.len(), 6);
}

// ============================================================================
// Parallel tool calls with mixed accept/reject
// ============================================================================

/// Parallel tool-call sequence: accept, reject, then skip the rest with a synthetic cancel.
/// The conversation must end with a ToolResult for every call, including the skipped one.
#[tokio::test]
async fn parallel_tool_calls_accept_first_reject_second_skip_third() {
    use xai_grok_sampling_types::ToolCall;

    let h = TestHarness::new();

    // ── Turn setup ──────────────────────────────────────────────────────
    // System prompt
    h.handle.push_user_message(ConversationItem::system(
        "You are a helpful coding assistant.",
    ));

    // User asks the model to do something complex
    h.handle.push_user_message(ConversationItem::user(
        "Read main.rs, fix the typo, then run the tests",
    ));

    h.handle.increment_prompt_index();

    // Model response: one assistant message holding all 3 parallel tool calls.
    // In production this is built from the stream and pushed via `push_assistant_response`.
    let assistant_with_tools =
        ConversationItem::Assistant(xai_grok_sampling_types::AssistantItem {
            content: "I'll read the file, fix it, and run tests.".into(),
            tool_calls: vec![
                ToolCall {
                    namespace: None,
                    id: "call_1".into(),
                    name: "read_file".to_string(),
                    arguments: r#"{"target_file":"src/main.rs"}"#.into(),
                },
                ToolCall {
                    namespace: None,
                    id: "call_2".into(),
                    name: "edit_file".to_string(),
                    arguments: r#"{"target_file":"src/main.rs","new_string":"fixed"}"#.into(),
                },
                ToolCall {
                    namespace: None,
                    id: "call_3".into(),
                    name: "run_terminal_cmd".to_string(),
                    arguments: r#"{"command":"cargo test"}"#.into(),
                },
            ],
            model_id: Some("grok-3".to_string()),
            model_fingerprint: None,
            reasoning_effort: None,
        });
    h.handle.push_assistant_response(assistant_with_tools);

    // ── Tool execution results (simulating execute_tool_calls) ──────────

    // Tool #1: read_file — user accepted, tool executed successfully
    h.handle.push_tool_result(ConversationItem::tool_result(
        "call_1",
        "fn main() {\n    println!(\"hello wrold\");\n}",
    ));

    // Tool #2: edit_file — user rejected via permission prompt
    // In the shell, `handle_tool_not_executed` pushes a ToolResult with the
    // rejection reason and returns ToolLoop::PermissionReject.
    h.handle.push_tool_result(ConversationItem::tool_result(
        "call_2",
        "User rejected: permission denied for tool `edit_file`",
    ));

    // Tool #3: run_terminal_cmd — skipped because tool #2 was rejected.
    // In `execute_tool_calls`, when `final_result` is set, remaining tools
    // get a synthetic cancellation message.
    h.handle.push_tool_result(ConversationItem::tool_result(
        "call_3",
        "Tool execution cancelled due to earlier permission rejection for tool `run_terminal_cmd`",
    ));

    // ── Verify the conversation state ───────────────────────────────────
    let conv = h.handle.get_conversation().await;

    // Expected: System + User + Assistant(3 calls) + 3 ToolResults = 6 items
    assert_eq!(
        conv.len(),
        6,
        "expected 6 conversation items, got {}",
        conv.len()
    );

    // [0] System
    assert!(
        matches!(conv.first(), Some(ConversationItem::System(s)) if s.content.as_ref() == "You are a helpful coding assistant."),
        "item[0] should be the system prompt"
    );

    // [1] User
    assert!(
        matches!(conv.get(1), Some(ConversationItem::User(_))),
        "item[1] should be the user message"
    );

    // [2] Assistant with 3 tool calls
    match conv.get(2) {
        Some(ConversationItem::Assistant(a)) => {
            assert_eq!(a.tool_calls.len(), 3, "assistant should have 3 tool calls");
            let Some([c0, c1, c2]) = a.tool_calls.get(..3) else {
                panic!("expected 3 tool calls: {:?}", a.tool_calls);
            };
            assert_eq!(c0.id.as_ref(), "call_1");
            assert_eq!(c0.name, "read_file");
            assert_eq!(c1.id.as_ref(), "call_2");
            assert_eq!(c1.name, "edit_file");
            assert_eq!(c2.id.as_ref(), "call_3");
            assert_eq!(c2.name, "run_terminal_cmd");
            assert_eq!(
                a.content.as_ref(),
                "I'll read the file, fix it, and run tests."
            );
        }
        other => panic!("item[2] should be Assistant, got {:?}", other),
    }

    // [3] ToolResult for call_1 — success
    match conv.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "call_1");
            assert!(
                tr.content.contains("hello wrold"),
                "tool_result for call_1 should contain the file content"
            );
        }
        other => panic!("item[3] should be ToolResult, got {:?}", other),
    }

    // [4] ToolResult for call_2 — rejected
    match conv.get(4) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "call_2");
            assert!(
                tr.content.contains("rejected") || tr.content.contains("denied"),
                "tool_result for call_2 should indicate rejection, got: {}",
                tr.content
            );
        }
        other => panic!("item[4] should be ToolResult, got {:?}", other),
    }

    // [5] ToolResult for call_3 — cancelled due to earlier rejection
    match conv.get(5) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "call_3");
            assert!(
                tr.content.contains("cancelled")
                    && tr.content.contains("earlier permission rejection"),
                "tool_result for call_3 should indicate cancellation due to earlier rejection, got: {}",
                tr.content
            );
        }
        other => panic!("item[5] should be ToolResult, got {:?}", other),
    }
}

/// After parallel tool calls with rejection, `build_request` must see no dangling calls.
/// Dangling calls trigger synthetic repair which would corrupt the rejection messages.
#[tokio::test]
async fn parallel_tool_calls_with_rejection_has_no_dangling_calls() {
    use xai_grok_sampling_types::ToolCall;

    let h = TestHarness::new();

    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle
        .push_user_message(ConversationItem::user("do things"));

    // Assistant with 3 parallel tool calls
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "edit_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_3".into(),
                name: "run_terminal_cmd".to_string(),
                arguments: "{}".into(),
            },
        ]));

    // All 3 get ToolResults (accept, reject, skip)
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_1", "file contents"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_2", "rejected by user"));
    h.handle.push_tool_result(ConversationItem::tool_result(
        "call_3",
        "Tool execution cancelled due to earlier permission rejection for tool `run_terminal_cmd`",
    ));

    // Build request — should NOT add any synthetic ToolResults
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();

    // 2 (sys+user) + 1 (assistant) + 3 (tool results) = 6
    assert_eq!(
        request.items.len(),
        6,
        "build_request should not insert synthetic tool results when all calls have results"
    );

    // Verify the tool results are preserved with their original content
    let tool_results: Vec<_> = request
        .items
        .iter()
        .filter_map(|item| {
            if let ConversationItem::ToolResult(tr) = item {
                Some(tr)
            } else {
                None
            }
        })
        .collect();

    assert_eq!(tool_results.len(), 3);
    let Some([tr0, tr1, tr2]) = tool_results.get(..3) else {
        panic!("expected 3 tool results: {tool_results:?}");
    };
    assert_eq!(tr0.tool_call_id, "call_1");
    assert_eq!(tr0.content.as_ref(), "file contents");
    assert_eq!(tr1.tool_call_id, "call_2");
    assert_eq!(tr1.content.as_ref(), "rejected by user");
    assert_eq!(tr2.tool_call_id, "call_3");
    assert!(tr2.content.contains("cancelled"));
}

/// Verify that persistence records all 5 pushes (assistant + 3 tool results)
/// correctly for the parallel tool call scenario.
#[tokio::test]
async fn parallel_tool_calls_with_rejection_persists_all_items() {
    use xai_grok_sampling_types::ToolCall;

    let mut h = TestHarness::new();

    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle
        .push_user_message(ConversationItem::user("do things"));
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "edit_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_3".into(),
                name: "run_terminal_cmd".to_string(),
                arguments: "{}".into(),
            },
        ]));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_1", "success"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_2", "rejected"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_3", "cancelled"));

    // Sync point
    let _ = h.handle.get_conversation().await;

    // All 6 items should have been persisted as Message records
    let records = h.drain_persistence();
    let message_count = records
        .iter()
        .filter(|r| matches!(r, PersistenceRecord::Message(_)))
        .count();

    assert_eq!(
        message_count, 6,
        "expected 6 persisted messages (sys + user + assistant + 3 tool results), got {}",
        message_count
    );
}

// ============================================================================
// Race condition: cancellation mid-tool-execution → dangling calls on reload
// ============================================================================

/// Reload after cancel/crash mid-parallel-tools: history has the assistant plus only some results.
/// `ChatState::new` repairs dangling calls eagerly so in-memory state is clean from the start.
#[tokio::test]
async fn dangling_tool_calls_after_crash_are_repaired_on_load() {
    use xai_grok_sampling_types::ToolCall;

    // Simulate what chat_history.jsonl looks like after a crash:
    // The assistant message (with 3 tool calls) was persisted, and only
    // tool #1's result was persisted before the process died.
    let crashed_conversation = vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Read, edit, and test"),
        ConversationItem::Assistant(xai_grok_sampling_types::AssistantItem {
            content: std::sync::Arc::<str>::from(""),
            tool_calls: vec![
                ToolCall {
                    namespace: None,
                    id: "call_1".into(),
                    name: "read_file".to_string(),
                    arguments: r#"{"target_file":"src/main.rs"}"#.into(),
                },
                ToolCall {
                    namespace: None,
                    id: "call_2".into(),
                    name: "edit_file".to_string(),
                    arguments: r#"{"target_file":"src/main.rs","new_string":"fixed"}"#.into(),
                },
                ToolCall {
                    namespace: None,
                    id: "call_3".into(),
                    name: "run_terminal_cmd".to_string(),
                    arguments: r#"{"command":"cargo test"}"#.into(),
                },
            ],
            model_id: Some("grok-3".to_string()),
            model_fingerprint: None,
            reasoning_effort: None,
        }),
        // Only call_1 got persisted before the crash
        ConversationItem::tool_result("call_1", "fn main() { ... }"),
        // call_2 and call_3 are MISSING — this is the dangling state
    ];

    // "Reload" the session by creating an actor with the crashed conversation.
    // ChatState::new repairs dangling tool calls eagerly.
    let h = TestHarness::with_conversation(crashed_conversation);

    // The actor's conversation should already be repaired (6 items, not 4)
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        6,
        "actor should repair dangling calls on load: expected 6 items (sys + user + assistant + 3 results), got {}",
        conv.len()
    );

    // Verify the tool results
    let tool_results: Vec<_> = conv
        .iter()
        .filter_map(|item| {
            if let ConversationItem::ToolResult(tr) = item {
                Some(tr)
            } else {
                None
            }
        })
        .collect();

    assert_eq!(
        tool_results.len(),
        3,
        "should have 3 tool results (1 real + 2 synthetic)"
    );

    // call_1: real result (persisted before crash)
    let Some(tr0) = tool_results.first() else {
        panic!("expected tool results: {tool_results:?}");
    };
    assert_eq!(tr0.tool_call_id, "call_1");
    assert!(
        tr0.content.contains("fn main"),
        "call_1 should have the original result"
    );

    // call_2: synthetic repair
    let Some(tr1) = tool_results.get(1) else {
        panic!("expected tool results: {tool_results:?}");
    };
    assert_eq!(tr1.tool_call_id, "call_2");
    assert!(
        tr1.content.contains("cancelled") || tr1.content.contains("not executed"),
        "call_2 should have a synthetic cancellation result, got: {}",
        tr1.content
    );

    // call_3: synthetic repair
    let Some(tr2) = tool_results.get(2) else {
        panic!("expected tool results: {tool_results:?}");
    };
    assert_eq!(tr2.tool_call_id, "call_3");
    assert!(
        tr2.content.contains("cancelled") || tr2.content.contains("not executed"),
        "call_3 should have a synthetic cancellation result, got: {}",
        tr2.content
    );

    // build_request should also see 6 items (no double-repair)
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(
        request.items.len(),
        6,
        "build_request should not double-repair already-fixed conversation"
    );
}

/// Verify that both the actor state AND the build_request output are
/// consistent after repair — the synthetic results appear in both.
#[tokio::test]
async fn dangling_tool_calls_repair_is_consistent_between_state_and_request() {
    use xai_grok_sampling_types::ToolCall;

    let crashed_conversation = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("do stuff"),
        ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "edit_file".to_string(),
                arguments: "{}".into(),
            },
        ]),
        // Only call_1 has a result — call_2 is dangling
        ConversationItem::tool_result("call_1", "ok"),
    ];

    let h = TestHarness::with_conversation(crashed_conversation);

    // Actor state should have 5 items (repaired on load)
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        5,
        "actor state should be repaired on load: sys + user + assistant + 2 results"
    );

    // build_request should match (no extra synthetic results)
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(
        request.items.len(),
        5,
        "build_request should match actor state length"
    );
}

/// Worst case: crash happens right after the assistant message is persisted
/// but BEFORE any tool results. All 3 tool calls are dangling.
/// ChatState::new should repair all 3 eagerly.
#[tokio::test]
async fn all_tool_calls_dangling_after_crash() {
    use xai_grok_sampling_types::ToolCall;

    let crashed_conversation = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("do everything"),
        ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "edit_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_3".into(),
                name: "run_terminal_cmd".to_string(),
                arguments: "{}".into(),
            },
        ]),
        // NO tool results at all — complete crash right after assistant was persisted
    ];

    let h = TestHarness::with_conversation(crashed_conversation);

    // Actor state should be repaired: sys + user + assistant + 3 synthetic results = 6
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        6,
        "all 3 dangling calls should be repaired on load"
    );

    let tool_results: Vec<_> = conv
        .iter()
        .filter_map(|item| {
            if let ConversationItem::ToolResult(tr) = item {
                Some(tr)
            } else {
                None
            }
        })
        .collect();

    assert_eq!(tool_results.len(), 3);

    // All should be synthetic cancellation messages
    for (i, tr) in tool_results.iter().enumerate() {
        assert_eq!(tr.tool_call_id, format!("call_{}", i + 1));
        assert!(
            tr.content.contains("cancelled") || tr.content.contains("not executed"),
            "call_{} should have synthetic cancellation, got: {}",
            i + 1,
            tr.content
        );
    }

    // build_request should also see 6 items — no double-repair
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(request.items.len(), 6);
}

// ============================================================================
// Live-session cancellation: user cancels mid-tool-execution (no restart)
// ============================================================================

/// In-session abort: cancel before any tool results, then a new prompt, actor still alive.
/// `push_user_message` must repair dangling calls in place; `ChatState::new` does not run again.
#[tokio::test]
async fn live_cancel_before_any_tool_execution_repairs_on_next_user_message() {
    use xai_grok_sampling_types::ToolCall;

    let h = TestHarness::new();

    // ── Turn 1: normal conversation ─────────────────────────────────────
    h.handle
        .push_user_message(ConversationItem::system("You are a helpful assistant."));
    h.handle.push_user_message(ConversationItem::user("Hello"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("Hi! How can I help?"));

    // ── Turn 2: model wants 3 tool calls, user cancels immediately ──────
    h.handle
        .push_user_message(ConversationItem::user("Read, edit, and test everything"));

    // Model streams its response → assistant with 3 tool calls is pushed
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: r#"{"target_file":"src/main.rs"}"#.into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "edit_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_3".into(),
                name: "run_terminal_cmd".to_string(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
        ]));

    // *** USER CANCELS HERE (Ctrl+C) ***
    // The tokio task is aborted. execute_tool_calls never ran.
    // Zero ToolResult items pushed. The conversation has dangling calls.

    // get_conversation() and snapshot() are pure reads — they do NOT repair.
    // The dangling calls are visible in the raw state until the next write boundary.
    let conv_before = h.handle.get_conversation().await;
    // sys + user("Hello") + assistant("Hi!") + user("Read...") + assistant(3 calls) = 5
    assert_eq!(
        conv_before.len(),
        5,
        "get_conversation() should be a pure read (no repair), got {} items",
        conv_before.len()
    );

    let snap = h.handle.snapshot().await.unwrap();
    assert_eq!(
        snap.conversation.len(),
        5,
        "snapshot() should be a pure read (no repair)"
    );

    // ── Turn 3: push_user_message() is the write boundary; repairs here.
    h.handle
        .push_user_message(ConversationItem::user("Actually, just read the file"));

    let conv = h.handle.get_conversation().await;

    // sys + user + assistant + user + assistant(3 calls) + 3 repairs + user = 9
    assert_eq!(conv.len(), 9);

    // Verify the synthetic repairs are in the right place
    for (idx, expected_call_id) in [(5, "call_1"), (6, "call_2"), (7, "call_3")] {
        match conv.get(idx) {
            Some(ConversationItem::ToolResult(tr)) => {
                assert_eq!(tr.tool_call_id, expected_call_id);
                assert!(
                    tr.content.contains("cancelled") || tr.content.contains("not executed"),
                    "item[{}] should be synthetic cancellation for {}, got: {}",
                    idx,
                    expected_call_id,
                    tr.content
                );
            }
            other => panic!(
                "item[{}] should be synthetic ToolResult for {}, got {:?}",
                idx, expected_call_id, other
            ),
        }
    }

    // New user message is at the end
    assert!(
        matches!(conv.get(8), Some(ConversationItem::User(_))),
        "item[8] should be the new user message"
    );

    // build_request should work cleanly — no dangling calls, no double-repair
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(request.items.len(), 9);
}

/// Partial cancellation: tool #1 result was pushed, then user cancelled.
/// Tools #2 and #3 are dangling. Next user message should repair only those.
#[tokio::test]
async fn live_cancel_after_partial_tool_results_repairs_remaining() {
    use xai_grok_sampling_types::ToolCall;

    let h = TestHarness::new();

    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle
        .push_user_message(ConversationItem::user("do everything"));

    // Model returns 3 parallel tool calls
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "edit_file".to_string(),
                arguments: "{}".into(),
            },
            ToolCall {
                namespace: None,
                id: "call_3".into(),
                name: "run_terminal_cmd".to_string(),
                arguments: "{}".into(),
            },
        ]));

    // Tool #1 executed and result was pushed before abort
    h.handle.push_tool_result(ConversationItem::tool_result(
        "call_1",
        "file contents here",
    ));

    // *** USER CANCELS HERE — tool #2 and #3 never executed ***

    // User types a new prompt
    h.handle.push_user_message(ConversationItem::user(
        "never mind, just help me with something else",
    ));

    let conv = h.handle.get_conversation().await;

    // sys + user + assistant(3 calls) + result(call_1) + repair(call_2) + repair(call_3) + user(new) = 7
    assert_eq!(
        conv.len(),
        7,
        "expected 7 items after partial repair, got {}",
        conv.len()
    );

    // call_1 should still have the real result
    match conv.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "call_1");
            assert_eq!(tr.content.as_ref(), "file contents here");
        }
        other => panic!(
            "item[3] should be real ToolResult for call_1, got {:?}",
            other
        ),
    }

    // call_2 and call_3 should be synthetic repairs
    for (idx, expected_call_id) in [(4, "call_2"), (5, "call_3")] {
        match conv.get(idx) {
            Some(ConversationItem::ToolResult(tr)) => {
                assert_eq!(tr.tool_call_id, expected_call_id);
                assert!(
                    tr.content.contains("cancelled") || tr.content.contains("not executed"),
                    "item[{}] should be synthetic for {}, got: {}",
                    idx,
                    expected_call_id,
                    tr.content
                );
            }
            other => panic!("item[{}] should be ToolResult, got {:?}", idx, other),
        }
    }

    // New user message at the end
    assert!(matches!(conv.get(6), Some(ConversationItem::User(_))));
}

// Turn message capture tests
// ============================================================================

#[tokio::test]
async fn turn_capture_collects_all_message_types() {
    let h = TestHarness::new();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("hello"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "result"));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    assert_eq!(capture.messages.len(), 3);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(_))
    ));
    assert!(matches!(
        capture.messages.get(2),
        Some(ConversationItem::ToolResult(_))
    ));
    assert!(!capture.compaction_occurred);
}

#[tokio::test]
async fn harness_trace_items_ride_own_turn_not_the_live_capture() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();

    let live_before = h.handle.get_conversation().await.len();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("u1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));
    // Verifier-style: synthetic `task` pair recorded mid-turn must NOT splice
    // into the main turn capture — it rides its own harness trace turn.
    h.handle.append_harness_trace_items(vec![
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "verifier-1".into(),
            name: "spawn_subagent".into(),
            arguments: "{}".into(),
        }]),
        ConversationItem::tool_result("verifier-1", "Refuted"),
    ]);
    h.handle.flush_harness_trace_turn();
    h.handle.push_user_message(ConversationItem::user("u2"));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    // The main turn capture holds only the live items — no harness pair.
    assert_eq!(capture.messages.len(), 3);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(_))
    ));
    assert!(matches!(
        capture.messages.get(2),
        Some(ConversationItem::User(_))
    ));

    // The harness pair is drained as its own standalone trace turn.
    let harness = h.handle.take_harness_trace_turns().await;
    assert_eq!(harness.len(), 1, "one sealed verifier trace turn");
    let Some(turn) = harness.first() else {
        panic!("expected a harness turn: {harness:?}");
    };
    assert_eq!(turn.len(), 2);
    assert!(matches!(
        turn.first(),
        Some(ConversationItem::Assistant(a)) if !a.tool_calls.is_empty()
    ));
    assert!(matches!(turn.get(1), Some(ConversationItem::ToolResult(_))));

    // Harness items never enter the live conversation fed to the model.
    let live_after = h.handle.get_conversation().await.len();
    assert_eq!(
        live_after - live_before,
        3,
        "live conversation gained only u1, a1, u2 — not the harness pair",
    );
}

#[tokio::test]
async fn harness_trace_recorded_before_capture_seals_into_own_turn() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();

    // Planner-style: synthetic pair recorded BEFORE the turn's capture starts
    // (the goal planner runs during setup_goal, ahead of begin_turn_capture).
    h.handle.append_harness_trace_items(vec![
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "planner-1".into(),
            name: "spawn_subagent".into(),
            arguments: "{}".into(),
        }]),
        ConversationItem::tool_result("planner-1", "Done"),
    ]);
    h.handle.flush_harness_trace_turn();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("u1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    // The main capture holds only the live turn items — the planner pair does
    // not lead it.
    assert_eq!(capture.messages.len(), 2);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(_))
    ));

    // The planner pair is its own harness trace turn.
    let harness = h.handle.take_harness_trace_turns().await;
    assert_eq!(harness.len(), 1);
    let Some(turn) = harness.first() else {
        panic!("expected a harness turn: {harness:?}");
    };
    assert_eq!(turn.len(), 2);
    assert!(matches!(
        turn.first(),
        Some(ConversationItem::Assistant(a)) if !a.tool_calls.is_empty()
    ));
    assert!(matches!(turn.get(1), Some(ConversationItem::ToolResult(_))));
}

#[tokio::test]
async fn harness_trace_turns_separate_per_flush_and_drain_clears() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();

    let pair = |id: &str| {
        vec![
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                namespace: None,
                id: id.into(),
                name: "spawn_subagent".into(),
                arguments: "{}".into(),
            }]),
            ConversationItem::tool_result(id, "Refuted"),
        ]
    };

    // Two verifier panels (rounds) each seal into their own turn; an
    // un-flushed third accumulator is sealed defensively on take.
    h.handle.append_harness_trace_items(pair("round-1"));
    h.handle.flush_harness_trace_turn();
    h.handle.append_harness_trace_items(pair("round-2"));
    h.handle.flush_harness_trace_turn();
    h.handle
        .append_harness_trace_items(pair("round-3-unflushed"));

    let harness = h.handle.take_harness_trace_turns().await;
    assert_eq!(harness.len(), 3, "two flushed + one defensively sealed");

    // Drain clears the buffer — a second take returns nothing.
    let second = h.handle.take_harness_trace_turns().await;
    assert!(second.is_empty());

    // The buffers are reusable across user turns: a fresh append + flush after
    // the drain produces a new turn, not a leftover from the cleared batch.
    h.handle.append_harness_trace_items(pair("turn-2"));
    h.handle.flush_harness_trace_turn();
    let reused = h.handle.take_harness_trace_turns().await;
    assert_eq!(reused.len(), 1, "append-after-drain seals a fresh turn");
    assert_eq!(reused.first().map(|t| t.len()), Some(2));
}

#[tokio::test]
async fn flush_without_items_is_noop() {
    let h = TestHarness::new();
    // Fail-open verifier path (no skeptics spawned) flushes nothing.
    h.handle.flush_harness_trace_turn();
    let harness = h.handle.take_harness_trace_turns().await;
    assert!(harness.is_empty());
}

#[tokio::test]
async fn turn_capture_survives_compaction_and_flags_it() {
    let h = TestHarness::new();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));

    h.handle
        .replace_conversation_for_compaction(vec![ConversationItem::system("compacted")]);

    h.handle.push_user_message(ConversationItem::user("q2"));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    assert_eq!(capture.messages.len(), 3);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(_))
    ));
    assert!(matches!(
        capture.messages.get(2),
        Some(ConversationItem::User(_))
    ));
    assert!(capture.compaction_occurred);
}

#[tokio::test]
async fn replace_conversation_without_compaction_does_not_set_flag() {
    let h = TestHarness::new();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("q1"));

    h.handle
        .replace_conversation(vec![ConversationItem::system("new state")]);

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    assert!(!capture.compaction_occurred);
}

#[tokio::test]
async fn take_without_begin_returns_none() {
    let h = TestHarness::new();

    h.handle.push_user_message(ConversationItem::user("hello"));

    let result = h.handle.take_turn_messages().await;
    assert!(result.is_none());
}

#[tokio::test]
async fn take_twice_returns_none_second_time() {
    let h = TestHarness::new();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("hello"));

    let first = h.handle.take_turn_messages().await;
    assert!(first.is_some());

    let second = h.handle.take_turn_messages().await;
    assert!(second.is_none());
}

#[tokio::test]
async fn begin_capture_clears_previous_buffer() {
    let h = TestHarness::new();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("old"));

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("new"));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    assert_eq!(capture.messages.len(), 1);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
}

#[tokio::test]
async fn truncate_clears_turn_capture() {
    let h = TestHarness::new();

    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle.increment_prompt_index();
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("q2"));
    h.handle.increment_prompt_index();

    h.handle.truncate_to_prompt_index(1).await;

    let result = h.handle.take_turn_messages().await;
    assert!(result.is_none());
}

#[tokio::test]
async fn restore_snapshot_does_not_touch_turn_capture() {
    let h = TestHarness::new();

    let snapshot = h.handle.snapshot().await.unwrap();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("hello"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));

    h.handle.restore_snapshot(snapshot);

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture should survive restore");

    assert_eq!(capture.messages.len(), 2);
    assert!(!capture.compaction_occurred);
}

#[tokio::test]
async fn turn_capture_survives_integrity_repair_prefix_shrink() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();

    // Prefix holds three removable duplicate ToolResults, one per tool call.
    // Dedup keeps the last result per id, shrinking the prefix by three when repair runs.
    let call = |id: &'static str| ToolCall {
        namespace: None,
        id: id.into(),
        name: "t".into(),
        arguments: "{}".into(),
    };
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            call("call-1"),
            call("call-2"),
            call("call-3"),
        ]));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "dup-1"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "real-1"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-2", "dup-2"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-2", "real-2"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-3", "dup-3"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-3", "real-3"));

    // Capture starts after the 7-item prefix: turn_start_offset == 7.
    h.handle.begin_turn_capture();

    // First turn item lands while the prefix duplicates are still present.
    h.handle
        .push_assistant_response(ConversationItem::assistant("turn-1"));

    // Integrity repair shrinks the conversation below the un-rebased capture offset.
    // Without the fix the later slice is out of range, panics the actor, and the query returns None.
    h.handle
        .repair_dangling_after_harness_halt("test-halt", HashMap::new());

    // Second turn item lands after the rebase — it must still be captured.
    h.handle
        .push_assistant_response(ConversationItem::assistant("turn-2"));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture survived the in-place integrity repair (no actor panic)");

    // turn-1 via the pre-repair snapshot, turn-2 via the rebased offset; none of
    // the deduped prefix items leak in.
    assert_eq!(capture.messages.len(), 2);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::Assistant(a)) if a.content.as_ref() == "turn-1" && a.tool_calls.is_empty()
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(a)) if a.content.as_ref() == "turn-2" && a.tool_calls.is_empty()
    ));
}

#[tokio::test]
async fn integrity_repair_does_not_flag_compaction() {
    let h = TestHarness::new();

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));

    // An in-place integrity repair goes through `snapshot_turn_slice` like
    // compaction does, but it is NOT compaction — the flag must stay unset.
    h.handle
        .repair_dangling_after_harness_halt("test-halt", HashMap::new());

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    assert!(!capture.compaction_occurred);
    assert_eq!(capture.messages.len(), 2);
}

#[tokio::test]
async fn turn_capture_survives_persisted_memory_reminder_prepend() {
    // No leading System item, so the persisted memory inject prepends one via
    // `items.insert(0, ..)`, shifting every index by one under an active capture.
    let h = TestHarness::with_conversation(vec![ConversationItem::user("hi")]);

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("turn-q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("turn-a"));

    // Persist path injects into the LIVE conversation; without the snapshot +
    // rebase the prepend shifts every index but not the offset, so the off-by-one
    // tail over-reads past the turn boundary (the len check below catches it).
    let request = h
        .handle
        .build_request(
            vec![],
            Some("Remember this".to_string()),
            true,
            None,
            "c".into(),
            "r".into(),
        )
        .await
        .unwrap();
    assert!(matches!(
        request.items.first(),
        Some(ConversationItem::System(_))
    ));

    let capture = h
        .handle
        .take_turn_messages()
        .await
        .expect("capture was active");

    // Exactly the two turn items, in order.
    assert_eq!(capture.messages.len(), 2);
    assert!(matches!(
        capture.messages.first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        capture.messages.get(1),
        Some(ConversationItem::Assistant(a)) if a.content.as_ref() == "turn-a"
    ));
}

// ============================================================================
// Narrow targeted query tests
// ============================================================================

#[tokio::test]
async fn get_conversation_len_matches_full_conversation() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("a"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("b"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("c1", "r"));

    // Use len query as sync point and verify it matches the full vec
    let len = h.handle.get_conversation_len().await;
    let full = h.handle.get_conversation().await;
    assert_eq!(len, full.len());
    assert_eq!(len, 3);
}

#[tokio::test]
async fn has_dangling_tool_calls_reflects_unanswered_calls() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();
    assert!(!h.handle.has_dangling_tool_calls().await);

    // `push_assistant_response` does not run the repair, so the unanswered call
    // stays dangling (mirrors a turn parked mid-tool / on a permission prompt).
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call_1".into(),
            name: "my_tool".to_string(),
            arguments: "{}".into(),
        }]));
    assert!(h.handle.has_dangling_tool_calls().await);

    // Answering the call clears the dangling state.
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_1", "ok"));
    assert!(!h.handle.has_dangling_tool_calls().await);
}

#[tokio::test]
async fn get_last_assistant_text_empty_conversation() {
    let h = TestHarness::new();
    assert!(h.handle.get_last_assistant_text().await.is_none());
}

#[tokio::test]
async fn get_last_assistant_text_returns_last_nonempty() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("first answer"));
    h.handle.push_user_message(ConversationItem::user("q2"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("second answer"));

    let text = h.handle.get_last_assistant_text().await;
    assert_eq!(text.as_deref(), Some("second answer"));
}

#[tokio::test]
async fn get_last_assistant_text_skips_whitespace_only() {
    let h = TestHarness::new();
    h.handle
        .push_assistant_response(ConversationItem::assistant("real answer"));
    // Push a whitespace-only assistant message after the real one
    h.handle
        .push_assistant_response(ConversationItem::assistant("   \n  "));

    let text = h.handle.get_last_assistant_text().await;
    // Must skip the whitespace-only entry and return the previous one
    assert_eq!(text.as_deref(), Some("real answer"));
}

#[tokio::test]
async fn get_last_assistant_text_in_turn_stops_at_boundary() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("previous turn answer"));
    h.handle.push_user_message(ConversationItem::user("q2"));

    assert!(h.handle.get_last_assistant_text_in_turn().await.is_none());
    assert_eq!(
        h.handle.get_last_assistant_text().await.as_deref(),
        Some("previous turn answer"),
        "the unbounded sibling still sees prior turns"
    );
}

#[tokio::test]
async fn get_last_assistant_text_in_turn_walks_past_synthetic_injections() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("turn answer"));
    h.handle
        .push_user_message(ConversationItem::stop_hook_feedback("keep working"));

    assert_eq!(
        h.handle.get_last_assistant_text_in_turn().await.as_deref(),
        Some("turn answer"),
        "synthetic mid-turn items must not act as turn boundaries"
    );

    // A turn-starting synthetic item (auto-wake) IS a boundary.
    h.handle
        .push_user_message(ConversationItem::task_completed("task done"));
    assert!(h.handle.get_last_assistant_text_in_turn().await.is_none());
}

#[tokio::test]
async fn get_assistant_text_in_turn_concatenates_multi_round_bubbles() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("first bubble"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call-1", "ok"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("last bubble"));

    assert_eq!(
        h.handle.get_last_assistant_text_in_turn().await.as_deref(),
        Some("last bubble"),
        "last-bubble helper stays last-only"
    );
    assert_eq!(
        h.handle.get_assistant_text_in_turn().await.as_deref(),
        Some("first bubble\nlast bubble"),
        "completed multi-round turn must export earlier bubbles, not only the last"
    );
}

#[tokio::test]
async fn get_assistant_text_in_turn_stops_at_boundary() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("previous turn"));
    h.handle.push_user_message(ConversationItem::user("q2"));
    assert!(h.handle.get_assistant_text_in_turn().await.is_none());
}

#[tokio::test]
async fn get_last_assistant_text_no_assistant_messages() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("hi"));
    assert!(h.handle.get_last_assistant_text().await.is_none());
}

#[tokio::test]
async fn get_trailing_assistant_report_single_item_matches_last_assistant_text() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("the answer"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("the answer")
    );
    assert_eq!(
        h.handle.get_trailing_assistant_report().await,
        h.handle.get_last_assistant_text().await,
        "normal turn must match the single-item query"
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_joins_salvaged_segments() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("seg1"));
    // The Length-salvage continue reminder committed between segments.
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("seg2"));

    // Joined forward with no separator: Length cuts mid-token, so the
    // continuation carries its own leading whitespace when one is needed.
    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("seg1seg2")
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_skips_reasoning_between_segments() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle.push_tool_result(ConversationItem::Reasoning(
        xai_grok_sampling_types::synthesized_reasoning_item("r1").into(),
    ));
    h.handle
        .push_assistant_response(ConversationItem::assistant("seg1"));
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    // Reasoning models commit a reasoning sibling before each segment; the
    // turn loop pushes it via the same non-Assistant commit path used here.
    h.handle.push_tool_result(ConversationItem::Reasoning(
        xai_grok_sampling_types::synthesized_reasoning_item("r2").into(),
    ));
    h.handle
        .push_assistant_response(ConversationItem::assistant("seg2"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("seg1seg2"),
        "reasoning siblings are not report content and not a boundary"
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_stops_at_non_salvage_reminder() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("Analysis done."));
    // A todo-gate style nudge separates two DISTINCT answers; joining them
    // with no separator would garble the report.
    h.handle
        .push_user_message(ConversationItem::system_reminder("finish your todos"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("Final report: X."));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("Final report: X."),
        "only the Length-continue reminder joins segments"
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_stops_at_tool_boundary() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("pre-tool commentary"));
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call_1".into(),
            name: "my_tool".to_string(),
            arguments: "{}".into(),
        }]));
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_1", "ok"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("final report"));

    // Tool items and tool-calling assistants end the walk: text before them
    // belongs to an earlier step, not the trailing report.
    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("final report")
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_stops_at_real_user_message() {
    let h = TestHarness::new();
    h.handle
        .push_assistant_response(ConversationItem::assistant("previous turn"));
    h.handle.push_user_message(ConversationItem::user("q2"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("this turn"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("this turn")
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_skips_empty_assistant_items() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("real report"));
    // Reasoning-only responses commit an empty assistant item.
    h.handle
        .push_assistant_response(ConversationItem::assistant("   \n  "));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("real report")
    );
}

#[tokio::test]
async fn cancel_integrity_repair_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("partial"));
    // Cancel raced between the reminder push and the continuation sample.
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));

    h.handle
        .repair_dangling_after_harness_halt("test-cancel", HashMap::new());
    let conv = h.handle.get_conversation().await;
    assert!(
        !matches!(
            conv.last(),
            Some(ConversationItem::User(u))
                if u.synthetic_reason
                    == xai_grok_sampling_types::SyntheticReason::LengthContinue
        ),
        "the stranded reminder must not survive the cancel repair"
    );
    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("partial"),
        "the committed partial stays"
    );
}

#[tokio::test]
async fn recovery_prompt_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("partial"));
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    // The continuation died; the recovery wrapper injects its prompt.
    h.handle
        .push_user_message(ConversationItem::auto_recovery("try again"));

    let conv = h.handle.get_conversation().await;
    assert!(
        !conv.iter().any(|i| matches!(
            i,
            ConversationItem::User(u)
                if u.synthetic_reason
                    == xai_grok_sampling_types::SyntheticReason::LengthContinue
        )),
        "the dead continuation's reminder must not precede the recovery prompt"
    );
}

#[tokio::test]
async fn next_real_prompt_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("partial"));
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    // Cancel raced the continuation; the user types a new prompt.
    h.handle.push_user_message(ConversationItem::user("next q"));

    let conv = h.handle.get_conversation().await;
    assert!(
        !conv.iter().any(|i| matches!(
            i,
            ConversationItem::User(u)
                if u.synthetic_reason
                    == xai_grok_sampling_types::SyntheticReason::LengthContinue
        )),
        "the stranded reminder must not precede the new prompt"
    );
    assert!(matches!(
        conv.last(),
        Some(ConversationItem::User(u)) if u.synthetic_reason.is_human()
    ));
}

/// No trailing `LengthContinue` item anywhere in the conversation.
async fn assert_no_continue_reminder(h: &TestHarness, context: &str) {
    let conv = h.handle.get_conversation().await;
    assert!(
        !conv.iter().any(|i| matches!(
            i,
            ConversationItem::User(u)
                if u.synthetic_reason
                    == xai_grok_sampling_types::SyntheticReason::LengthContinue
        )),
        "{context}: the dead continuation's reminder must be popped"
    );
}

/// Seed `[user, partial assistant, stranded reminder]`.
fn seed_stranded_reminder(h: &TestHarness) {
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("partial"));
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
}

#[tokio::test]
async fn stop_hook_feedback_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    seed_stranded_reminder(&h);
    // The turn completed truncated; the stop gate keeps the model working.
    h.handle
        .push_user_message(ConversationItem::stop_hook_feedback("keep going"));
    assert_no_continue_reminder(&h, "stop-hook feedback").await;
}

#[tokio::test]
async fn goal_directive_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    seed_stranded_reminder(&h);
    h.handle
        .push_user_message(ConversationItem::goal_summary("next goal round"));
    assert_no_continue_reminder(&h, "goal directive").await;
}

#[tokio::test]
async fn drained_interjection_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    seed_stranded_reminder(&h);
    // The continuation failed empty; the turn drains a queued interjection.
    // Drains are deferred while a continuation is in flight, so a trailing
    // reminder at this push is always dead.
    h.handle
        .push_user_message(ConversationItem::interjection("also do this"));
    assert_no_continue_reminder(&h, "drained interjection").await;
}

#[tokio::test]
async fn working_directory_switch_push_drops_stranded_continue_reminder() {
    let h = TestHarness::new();
    seed_stranded_reminder(&h);
    h.handle
        .push_user_message(ConversationItem::working_directory_switch(
            "cd /elsewhere",
            2,
        ));
    assert_no_continue_reminder(&h, "directory-switch push").await;
}

#[tokio::test]
async fn working_directory_switch_append_drops_stranded_continue_reminder() {
    let mut h = TestHarness::new();
    seed_stranded_reminder(&h);
    // Resume-time disk-authoritative append (not a push): must not bury the
    // stranded reminder behind the switch item.
    h.handle
        .append_working_directory_switch_and_ack(
            "cd /elsewhere".to_string(),
            NonZeroU64::new(2).expect("nonzero"),
        )
        .await
        .expect("append acked");
    assert_no_continue_reminder(&h, "directory-switch append").await;
    // The pop's history rewrite must precede the acked append; a rewrite
    // after it would erase the durably-acknowledged switch item from disk.
    let records = h.drain_persistence();
    let append_at = records
        .iter()
        .position(|r| matches!(r, PersistenceRecord::AcknowledgedMessage(_)))
        .expect("the switch append reached persistence");
    assert!(
        !records
            .iter()
            .skip(append_at)
            .any(|r| matches!(r, PersistenceRecord::ReplaceHistory(_))),
        "no history rewrite may follow the acked append: {records:?}"
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_joins_later_reminderless_segments() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("one, "));
    // The reminder is injected on the first continue only; segments from
    // later continues sit adjacent (with at most Reasoning between).
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("two, "));
    h.handle.push_tool_result(ConversationItem::Reasoning(
        xai_grok_sampling_types::synthesized_reasoning_item("r").into(),
    ));
    h.handle
        .push_assistant_response(ConversationItem::assistant("three"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("one, two, three"),
        "the budget-2 exhaustion path produces three segments; all must join"
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_joins_into_a_tool_calling_tail() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("cut sen"));
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    // The continuation finishes the sentence and then calls a tool.
    let mut tail = ConversationItem::assistant_tool_calls(vec![ToolCall {
        namespace: None,
        id: "call_1".into(),
        name: "my_tool".to_string(),
        arguments: "{}".into(),
    }]);
    if let ConversationItem::Assistant(a) = &mut tail {
        a.content = "tence, done.".into();
    }
    h.handle.push_assistant_response(tail);

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("cut sentence, done."),
        "earlier salvage segments join into a tool-calling tail"
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_survives_trailing_reminder() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("final report"));
    // Todo-gate impasse: the reminder lands after the final text and the
    // turn completes without sampling again. The report must survive.
    h.handle
        .push_user_message(ConversationItem::system_reminder("todo impasse"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("final report")
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_survives_trailing_tool_results() {
    use xai_grok_sampling_types::ToolCall;
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("commentary then stop"));
    h.handle
        .push_assistant_response(ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call_1".into(),
            name: "my_tool".to_string(),
            arguments: "{}".into(),
        }]));
    // Stationarity-style tail: the turn ends right after tool results with
    // no further assistant text. The last commentary must survive, unjoined.
    h.handle
        .push_tool_result(ConversationItem::tool_result("call_1", "ok"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("commentary then stop")
    );
}

#[tokio::test]
async fn get_trailing_assistant_report_no_assistant_text() {
    let h = TestHarness::new();
    assert!(h.handle.get_trailing_assistant_report().await.is_none());
    h.handle.push_user_message(ConversationItem::user("hi"));
    assert!(h.handle.get_trailing_assistant_report().await.is_none());
}

#[tokio::test]
async fn get_first_user_text_empty_conversation() {
    let h = TestHarness::new();
    assert!(h.handle.get_first_user_text().await.is_none());
}

#[tokio::test]
async fn get_first_user_text_returns_first_user_text() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle
        .push_user_message(ConversationItem::user("hello world"));
    h.handle.push_user_message(ConversationItem::user("second"));

    let text = h.handle.get_first_user_text().await;
    assert_eq!(text.as_deref(), Some("hello world"));
}

#[tokio::test]
async fn get_first_user_text_no_user_messages() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::system("sys only"));

    assert!(h.handle.get_first_user_text().await.is_none());
}

#[tokio::test]
async fn get_conversation_item_at_out_of_bounds() {
    let h = TestHarness::new();
    assert!(h.handle.get_conversation_item_at(0).await.is_none());
    assert!(h.handle.get_conversation_item_at(99).await.is_none());
}

#[tokio::test]
async fn get_conversation_item_at_returns_correct_item() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("hello"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));

    // Sync point
    let _ = h.handle.get_conversation_len().await;

    let item0 = h.handle.get_conversation_item_at(0).await.unwrap();
    assert!(matches!(item0, ConversationItem::System(_)));

    let item1 = h.handle.get_conversation_item_at(1).await.unwrap();
    assert!(matches!(item1, ConversationItem::User(_)));

    let item2 = h.handle.get_conversation_item_at(2).await.unwrap();
    assert!(matches!(item2, ConversationItem::Assistant(_)));

    assert!(h.handle.get_conversation_item_at(3).await.is_none());
}

#[tokio::test]
async fn get_conversation_item_at_does_not_mutate_state() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("q"));

    // Fetching item[1] should not change what get_conversation returns
    let _ = h.handle.get_conversation_item_at(1).await;

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 2);
}

// ── Multimodal regression tests for get_first_user_text() ────────────────────

/// Confirms that `get_first_user_text()` returns `None` when the first content
/// part of the first user message is an image (not text). This preserves the
/// original call-site semantics used by the memory-search path.
#[tokio::test]
async fn get_first_user_text_image_first_returns_none() {
    use xai_grok_sampling_types::{ContentPart, UserItem};

    let h = TestHarness::new();
    // First message: image-only user message (no text part)
    h.handle.push_user_message(ConversationItem::User(UserItem {
        content: vec![ContentPart::Image {
            url: "data:image/png;base64,abc".into(),
        }],
        synthetic_reason: SyntheticReason::Human,
        ..Default::default()
    }));

    // Must return None — first content part is not Text.
    assert!(h.handle.get_first_user_text().await.is_none());
}

/// Confirms that when the first user message has an image first and text second,
/// `get_first_user_text()` still returns `None` (first-part-is-text semantics).
#[tokio::test]
async fn get_first_user_text_image_then_text_returns_none() {
    use xai_grok_sampling_types::{ContentPart, UserItem};

    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::User(UserItem {
        content: vec![
            ContentPart::Image {
                url: "data:image/png;base64,abc".into(),
            },
            ContentPart::Text {
                text: "describe this image".into(),
            },
        ],
        synthetic_reason: SyntheticReason::Human,
        ..Default::default()
    }));

    // Still None — first part is an image, so we do not fall through to the text part.
    assert!(h.handle.get_first_user_text().await.is_none());
}

/// Confirms the happy path for text-first multimodal messages.
#[tokio::test]
async fn get_first_user_text_text_then_image_returns_text() {
    use xai_grok_sampling_types::{ContentPart, UserItem};

    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::User(UserItem {
        content: vec![
            ContentPart::Text {
                text: "look at this".into(),
            },
            ContentPart::Image {
                url: "data:image/png;base64,abc".into(),
            },
        ],
        synthetic_reason: SyntheticReason::Human,
        ..Default::default()
    }));

    let text = h.handle.get_first_user_text().await;
    assert_eq!(text.as_deref(), Some("look at this"));
}

// ── Tests for GetLastUserQueryText, GetConversationCounts, GetSystemMessage ───

#[tokio::test]
async fn get_last_user_query_text_empty_conversation() {
    let h = TestHarness::new();
    assert!(h.handle.get_last_user_query_text().await.is_none());
}

#[tokio::test]
async fn get_last_user_query_text_returns_last() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("first question"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("answer"));
    h.handle
        .push_user_message(ConversationItem::user("second question"));

    let text = h.handle.get_last_user_query_text().await;
    assert_eq!(text.as_deref(), Some("second question"));
}

#[tokio::test]
async fn get_conversation_counts_empty() {
    let h = TestHarness::new();
    let counts = h.handle.get_conversation_counts().await;
    assert_eq!(counts.total, 0);
    assert_eq!(counts.user, 0);
    assert_eq!(counts.assistant, 0);
    assert_eq!(counts.tool_result, 0);
}

#[tokio::test]
async fn get_conversation_counts_mixed() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("c1", "r1"));
    h.handle.push_user_message(ConversationItem::user("q2"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a2"));

    let counts = h.handle.get_conversation_counts().await;
    assert_eq!(counts.total, 6);
    assert_eq!(counts.user, 2);
    assert_eq!(counts.assistant, 2);
    assert_eq!(counts.tool_result, 1);
}

#[tokio::test]
async fn get_system_message_none_when_absent() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("no sys"));
    assert!(h.handle.get_system_message().await.is_none());
}

#[tokio::test]
async fn get_system_message_returns_first_system() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::system("You are helpful."));
    h.handle.push_user_message(ConversationItem::user("hi"));

    let sys = h.handle.get_system_message().await.unwrap();
    assert!(matches!(sys, ConversationItem::System(s) if s.content.as_ref() == "You are helpful."));
}

// Subagent bootstrap: `replace_conversation` must sync the system prompt into an actor
// spawned before the prompt was built — the `spawn_session_actor` sequence.

#[tokio::test]
async fn fresh_subagent_bootstrap_has_system_message_after_replace() {
    // Simulate a fresh (non-forked) subagent: actor starts with an empty conversation.
    let h = TestHarness::new(); // spawns with vec![]

    // At this point the actor has no system message, mirroring the bug.
    assert!(h.handle.get_system_message().await.is_none());

    // Build the system prompt and inject it (mirrors acp_session.rs lines 1287-1295).
    let system_prompt = "You are a helpful subagent.".to_string();
    let conversation = vec![ConversationItem::system(system_prompt.clone())];
    h.handle.replace_conversation(conversation);

    // After the sync the system message must be available for compaction.
    let sys = h.handle.get_system_message().await.unwrap();
    assert!(
        matches!(&sys, ConversationItem::System(s) if s.content.as_ref() == system_prompt),
        "expected system prompt after replace_conversation, got {sys:?}"
    );
}

#[tokio::test]
async fn forked_subagent_bootstrap_replaces_parent_system_message() {
    let parent_prompt = "You are the parent agent.".to_string();
    let child_prompt = "You are the child subagent.".to_string();

    // Simulate a forked subagent: actor starts with the parent's conversation
    // which already contains the parent's system message.
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system(parent_prompt.clone()),
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi"),
    ]);

    // Verify the parent's system message is present initially.
    let sys = h.handle.get_system_message().await.unwrap();
    assert!(matches!(&sys, ConversationItem::System(s) if s.content.as_ref() == parent_prompt));

    // Build the child's system prompt and replace the first System item
    // (mirrors acp_session.rs lines 1287-1295).
    let mut conversation = vec![
        ConversationItem::system(parent_prompt),
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi"),
    ];
    if let Some(ConversationItem::System(sys)) = conversation.first_mut() {
        sys.content = child_prompt.clone().into();
    }
    h.handle.replace_conversation(conversation);

    // The system message must now be the child's prompt, not the parent's.
    let sys = h.handle.get_system_message().await.unwrap();
    assert!(
        matches!(&sys, ConversationItem::System(s) if s.content.as_ref() == child_prompt),
        "expected child prompt after replace_conversation, got {sys:?}"
    );

    // The rest of the conversation must be preserved.
    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 3);
}

// ============================================================================
// In-memory retained pruning tests (PR3)
// ============================================================================

/// Helper: push N complete turns (user + assistant + tool-result) so the
/// conversation grows to a predictable length.
async fn push_turns(handle: &crate::handle::ChatStateHandle, turns: usize, content_len: usize) {
    for i in 0..turns {
        handle.push_user_message(ConversationItem::user(format!("q{i}")));
        handle.increment_prompt_index();
        handle.push_assistant_response(ConversationItem::assistant(format!("a{i}")));
        handle.push_tool_result(ConversationItem::tool_result(
            format!("call_{i}"),
            "x".repeat(content_len),
        ));
    }
    // Sync point
    let _ = handle.get_conversation_len().await;
}

/// After fewer turns than `hard_clear_age_turns` the retained conversation
/// must not be touched (fast-exit path).
#[tokio::test]
async fn prune_retained_no_op_when_session_is_young() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let config = PruningConfig {
        hard_clear_age_turns: 10,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config(),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    // Push 5 turns — below the hard_clear_age_turns threshold of 10.
    push_turns(&handle, 5, 10_000).await;

    // All tool results must be untouched.
    let conv = handle.get_conversation().await;
    for item in &conv {
        if let ConversationItem::ToolResult(tr) = item {
            assert_eq!(
                tr.content.len(),
                10_000,
                "young session: tool result must not be pruned"
            );
        }
    }
}

/// After `hard_clear_age_turns + 1` turns, tool results from the oldest
/// turns must be hard-cleared in the in-memory conversation.
#[tokio::test]
async fn prune_retained_hard_clears_old_tool_results() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let config = PruningConfig {
        hard_clear_age_turns: 5,
        keep_last_n_turns: 2,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config(),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    // Push 8 turns — turns 0..2 will be older than hard_clear_age_turns=5.
    push_turns(&handle, 8, 5_000).await;

    let conv = handle.get_conversation().await;
    // Turns are laid out as [User, Assistant, ToolResult] * 8.
    // ToolResult for turn 0 is at index 2.
    let oldest_tr = match conv.get(2) {
        Some(ConversationItem::ToolResult(tr)) => tr.content.clone(),
        other => panic!("expected ToolResult at index 2, got {other:?}"),
    };
    assert_eq!(
        oldest_tr.as_ref(),
        "[Tool result omitted — too old]",
        "oldest tool result must be hard-cleared"
    );

    // Recent turns (6, 7) must be untouched.
    let recent_tr_6 = match conv.get(6 * 3 + 2) {
        Some(ConversationItem::ToolResult(tr)) => tr.content.clone(),
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert_eq!(
        recent_tr_6.len(),
        5_000,
        "recent tool result must NOT be pruned"
    );
}

/// Pruning is a no-op when `enabled = false`.
#[tokio::test]
async fn prune_retained_disabled_is_noop() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let config = PruningConfig {
        enabled: false,
        hard_clear_age_turns: 3,
        keep_last_n_turns: 1,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config(),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    push_turns(&handle, 6, 10_000).await;

    let conv = handle.get_conversation().await;
    for item in &conv {
        if let ConversationItem::ToolResult(tr) = item {
            assert_eq!(
                tr.content.len(),
                10_000,
                "disabled pruning: tool result must not be pruned"
            );
        }
    }
}

#[tokio::test]
async fn apply_turn_request_pruning_soft_trims_old_results_over_half_window() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let config = PruningConfig {
        keep_last_n_turns: 2,
        soft_trim_threshold: 4000,
        soft_trim_head: 20,
        soft_trim_tail: 20,
        hard_clear_age_turns: 10,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config_with_window(10_000),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    push_turns(&handle, 5, 8_000).await;
    handle.record_token_usage(6_001);
    let _ = handle.get_total_tokens().await;

    let conv = handle.get_conversation().await;
    let pruned = handle.apply_turn_request_pruning(conv.clone()).await;

    let stored_oldest = match conv.get(2) {
        Some(ConversationItem::ToolResult(tr)) => tr.content.len(),
        other => panic!("expected ToolResult at index 2, got {other:?}"),
    };
    assert_eq!(stored_oldest, 8_000);

    let pruned_oldest = match pruned.get(2) {
        Some(ConversationItem::ToolResult(tr)) => tr.content.as_ref(),
        other => panic!("expected ToolResult at index 2, got {other:?}"),
    };
    assert!(
        pruned_oldest.contains("[…trimmed…]"),
        "expected soft trim, got {pruned_oldest:?}"
    );
    assert!(pruned_oldest.len() < 8_000);

    let recent = match pruned.get(4 * 3 + 2) {
        Some(ConversationItem::ToolResult(tr)) => tr.content.len(),
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert_eq!(recent, 8_000);
}

#[tokio::test]
async fn apply_turn_request_pruning_is_noop_under_half_window() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config_with_window(10_000),
        Default::default(),
        Box::new(mock),
        event_tx,
        token,
    );

    push_turns(&handle, 5, 8_000).await;
    handle.record_token_usage(4_000);
    let _ = handle.get_total_tokens().await;

    let conv = handle.get_conversation().await;
    let pruned = handle.apply_turn_request_pruning(conv.clone()).await;
    let oldest = match pruned.get(2) {
        Some(ConversationItem::ToolResult(tr)) => tr.content.len(),
        other => panic!("expected ToolResult at index 2, got {other:?}"),
    };
    assert_eq!(oldest, 8_000);
}

#[tokio::test]
async fn apply_turn_request_pruning_keeps_items_when_actor_is_gone() {
    let handle = crate::handle::ChatStateHandle::noop();
    let items = vec![ConversationItem::user("keep me")];
    let out = handle.apply_turn_request_pruning(items).await;
    assert_eq!(out.len(), 1);
    assert!(matches!(out.first(), Some(ConversationItem::User(_))));
}

/// Retained conversation size is bounded after many turns: old tool results
/// are replaced with a short placeholder, not retained in full.
#[tokio::test]
async fn prune_retained_bounds_long_session_footprint() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    const TURNS: usize = 50; // enough turns to clear many old tool results
    const CONTENT_LEN: usize = 50_000; // 50 KB per tool result
    const PLACEHOLDER_LEN: usize = "[Tool result omitted — too old]".len();

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let config = PruningConfig {
        hard_clear_age_turns: 5,
        keep_last_n_turns: 2,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config(),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    push_turns(&handle, TURNS, CONTENT_LEN).await;

    let conv = handle.get_conversation().await;

    // Count how many tool results are still at full size vs. cleared.
    let (full, cleared) = conv.iter().fold((0usize, 0usize), |(f, c), item| {
        if let ConversationItem::ToolResult(tr) = item {
            if tr.content.len() == PLACEHOLDER_LEN {
                (f, c + 1)
            } else {
                (f + 1, c)
            }
        } else {
            (f, c)
        }
    });

    // Most tool results must be cleared; only the very recent ones (≤ keep_last_n_turns) are kept.
    assert!(
        cleared > full,
        "majority of old tool results must be hard-cleared (cleared={cleared}, full={full})"
    );

    // Approximate in-memory footprint of tool results should be much less than
    // the naive uncompressed size.
    let actual_tr_bytes: usize = conv
        .iter()
        .filter_map(|i| {
            if let ConversationItem::ToolResult(tr) = i {
                Some(tr.content.len())
            } else {
                None
            }
        })
        .sum();
    let naive_bytes = TURNS * CONTENT_LEN;
    assert!(
        actual_tr_bytes < naive_bytes / 5,
        "retained tool-result bytes ({actual_tr_bytes}) must be << naive ({naive_bytes})"
    );
}

/// Rewind (truncate_to_prompt_index) still produces the correct item count
/// after in-memory pruning has cleared some old tool results.
#[tokio::test]
async fn prune_retained_rewind_still_correct() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    let (mock, mut rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    // Aggressive pruning to make in-memory pruning fire quickly.
    let config = PruningConfig {
        hard_clear_age_turns: 3,
        keep_last_n_turns: 1,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config(),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    // Push 6 turns: [User, Assistant, ToolResult] * 6 = 18 items.
    push_turns(&handle, 6, 1_000).await;

    // Rewind to prompt index 3 (keep turns 0..3 = 9 items).
    handle.truncate_to_prompt_index(3).await;

    let conv = handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        9,
        "after rewind to prompt_index=3, should have 9 items (3 turns * 3 items)"
    );
    let idx = handle.get_prompt_index().await;
    assert_eq!(idx, 3);

    // Verify we have the right item types: (User, Assistant, ToolResult) * 3.
    for turn in 0..3 {
        assert!(
            matches!(conv.get(turn * 3), Some(ConversationItem::User(_))),
            "item[{turn}*3] should be User"
        );
        assert!(
            matches!(conv.get(turn * 3 + 1), Some(ConversationItem::Assistant(_))),
            "item[{turn}*3+1] should be Assistant"
        );
        assert!(
            matches!(
                conv.get(turn * 3 + 2),
                Some(ConversationItem::ToolResult(_))
            ),
            "item[{turn}*3+2] should be ToolResult"
        );
    }

    // Drain to avoid memory leak warning.
    rx.drain();
}

/// Synthetic mid-turn `User` items must not clear old tool results before `hard_clear_age_turns` real turns.
/// Age is measured in real turns (`prompt_index`), not every `User` item.
#[tokio::test]
async fn prune_retained_synthetic_user_does_not_advance_age() {
    use crate::actor::ChatStateActor;
    use crate::persistence::MockChatPersistence;
    use crate::types::PruningConfig;

    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let config = PruningConfig {
        hard_clear_age_turns: 5,
        keep_last_n_turns: 1,
        ..Default::default()
    };
    let handle = ChatStateActor::spawn_with_pruning(
        vec![],
        test_config(),
        config,
        Box::new(mock),
        event_tx,
        token,
    );

    // Three real turns, each with a large tool result.
    for i in 0..3usize {
        handle.push_user_message(ConversationItem::user(format!("real q{i}")));
        handle.increment_prompt_index(); // prompt_index = i+1
        handle.push_assistant_response(ConversationItem::assistant(format!("a{i}")));
        handle.push_tool_result(ConversationItem::tool_result(
            format!("call_{i}"),
            "x".repeat(10_000),
        ));
    }

    // Two synthetic User items injected mid-turn (e.g. doom-loop warnings).
    // These do NOT call increment_prompt_index — prompt_index stays at 3.
    handle.push_user_message(ConversationItem::user("⚠️ doom-loop warning 1"));
    handle.push_user_message(ConversationItem::user("⚠️ doom-loop warning 2"));

    // Fourth real turn starts: prompt_index → 4, pruning fires inside push_user_message.
    handle.push_user_message(ConversationItem::user("real q3"));
    handle.increment_prompt_index(); // prompt_index = 4

    // Sync
    let conv = handle.get_conversation().await;

    // None of the original tool results should be cleared: oldest real age is under the threshold.
    // Without synthetic-count compensation the extra User items would cause a premature clear.
    for item in &conv {
        if let ConversationItem::ToolResult(tr) = item {
            assert_ne!(
                tr.content.as_ref(),
                "[Tool result omitted — too old]",
                "tool result must NOT be cleared: oldest is only 3 real turns old \
                 (threshold is 5), synthetic user injections must not advance age"
            );
        }
    }
}

#[tokio::test]
async fn get_last_model_metadata_returns_both_fields() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hi"),
        ConversationItem::Assistant(xai_grok_sampling_types::AssistantItem {
            content: "hello".into(),
            tool_calls: vec![],
            model_id: Some("grok-4.5".into()),
            model_fingerprint: Some("fp_abc123".into()),
            reasoning_effort: None,
        }),
    ]);
    let meta = h.handle.get_last_model_metadata().await;
    assert_eq!(meta.resolved_model_id.as_deref(), Some("grok-4.5"));
    assert_eq!(meta.model_fingerprint.as_deref(), Some("fp_abc123"));
}

#[tokio::test]
async fn get_last_model_metadata_returns_default_when_no_assistant() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hi"),
    ]);
    let meta = h.handle.get_last_model_metadata().await;
    assert!(meta.resolved_model_id.is_none());
    assert!(meta.model_fingerprint.is_none());
}

/// After compaction replaces the conversation, `get_sampling_config` must still return the original config.
/// `SamplingConfig` is a separate field — `replace_conversation` must not touch it.
#[tokio::test]
async fn sampling_config_survives_compaction_replacement() {
    use xai_grok_sampling_types::ApiBackend;

    let config = SamplingConfig {
        base_url: "https://api.example.com".to_string(),
        model: "grok-build".to_string(),
        temperature: Some(0.7),
        top_p: Some(0.95),
        api_backend: ApiBackend::Responses,
        conversation_group_id: Some("conversation-group".into()),
        context_window: NonZeroU64::new(500_000).unwrap(),
        ..Default::default()
    };

    let h = TestHarness::with_config(
        vec![
            ConversationItem::system("You are a helpful assistant."),
            ConversationItem::user("fix the bug"),
            ConversationItem::Assistant(xai_grok_sampling_types::AssistantItem {
                content: "I'll fix it.".into(),
                tool_calls: vec![],
                model_id: Some("grok-4.5".into()),
                model_fingerprint: Some("fp_abc123".into()),
                reasoning_effort: None,
            }),
        ],
        config,
    );

    // Pre-compaction: everything correct.
    let pre = h.handle.get_sampling_config().await.unwrap();
    assert_eq!(pre.model, "grok-build");
    assert_eq!(pre.context_window.get(), 500_000);
    assert_eq!(pre.api_backend, ApiBackend::Responses);

    let pre_meta = h.handle.get_last_model_metadata().await;
    assert_eq!(pre_meta.resolved_model_id.as_deref(), Some("grok-4.5"));
    assert_eq!(pre_meta.model_fingerprint.as_deref(), Some("fp_abc123"));

    // Simulate compaction: replace conversation with compacted history.
    // The compacted history has system + user summary, NO AssistantItem.
    h.handle.replace_conversation_for_compaction(vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Compaction summary: user asked to fix a bug..."),
    ]);

    // Post-compaction: SamplingConfig MUST be preserved.
    let post = h.handle.get_sampling_config().await.unwrap();
    assert_eq!(
        post.model, "grok-build",
        "BUG: model changed after compaction"
    );
    assert_eq!(
        post.context_window.get(),
        500_000,
        "BUG: context_window dropped to default after compaction"
    );
    assert_eq!(
        post.api_backend,
        ApiBackend::Responses,
        "BUG: api_backend switched to ChatCompletions after compaction"
    );
    assert_eq!(
        post.conversation_group_id.as_ref().map(|id| id.as_ref()),
        Some("conversation-group"),
        "conversation group changed after compaction"
    );

    // Post-compaction: model metadata is LOST (no AssistantItem in compacted history).
    // This is the visible symptom -- fingerprint/hash disappears from /session-info.
    let post_meta = h.handle.get_last_model_metadata().await;
    assert!(
        post_meta.resolved_model_id.is_none(),
        "resolved_model_id should be None after compaction (no AssistantItem)"
    );
    assert!(
        post_meta.model_fingerprint.is_none(),
        "model_fingerprint should be None after compaction (no AssistantItem)"
    );
}

/// After compaction, session-info display uses `get_sampling_config().model` as the slug.
/// If that slug is not in the catalog, the pager shows the raw slug — this locks that behavior.
#[tokio::test]
async fn model_metadata_lost_after_compaction_then_recovered_on_next_turn() {
    let config = SamplingConfig {
        base_url: "https://api.example.com".to_string(),
        model: "grok-build".to_string(),
        temperature: Some(0.7),
        top_p: Some(0.95),
        context_window: NonZeroU64::new(500_000).unwrap(),
        ..Default::default()
    };

    let h = TestHarness::with_config(
        vec![
            ConversationItem::system("sys"),
            ConversationItem::user("task"),
            ConversationItem::Assistant(xai_grok_sampling_types::AssistantItem {
                content: "done".into(),
                tool_calls: vec![],
                model_id: Some("grok-4.5".into()),
                model_fingerprint: Some("fp_acd3142484d3ad6f".into()),
                reasoning_effort: None,
            }),
        ],
        config,
    );

    // Before compaction: metadata present.
    let meta = h.handle.get_last_model_metadata().await;
    assert_eq!(meta.resolved_model_id.as_deref(), Some("grok-4.5"));
    assert_eq!(
        meta.model_fingerprint.as_deref(),
        Some("fp_acd3142484d3ad6f")
    );

    // Compaction replaces conversation — no AssistantItem in compacted history.
    h.handle.replace_conversation_for_compaction(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("compacted summary"),
    ]);

    // Metadata gone.
    let meta = h.handle.get_last_model_metadata().await;
    assert!(meta.resolved_model_id.is_none());
    assert!(meta.model_fingerprint.is_none());

    // Simulate next turn: model responds and metadata is restored.
    h.handle
        .push_user_message(ConversationItem::user("next task"));
    h.handle
        .push_assistant_response(ConversationItem::Assistant(
            xai_grok_sampling_types::AssistantItem {
                content: "working on it".into(),
                tool_calls: vec![],
                model_id: Some("grok-4.5".into()),
                model_fingerprint: Some("fp_acd3142484d3ad6f".into()),
                reasoning_effort: None,
            },
        ));

    // Metadata recovered.
    let meta = h.handle.get_last_model_metadata().await;
    assert_eq!(meta.resolved_model_id.as_deref(), Some("grok-4.5"));
    assert_eq!(
        meta.model_fingerprint.as_deref(),
        Some("fp_acd3142484d3ad6f")
    );
}

/// A context_window downgrade via `update_sampling_config` must fire auto-compact when usage already exceeds the new window.
/// The actor accepts any value; the session layer blocks response-header downgrades, so this is mainly model switches.
#[tokio::test]
async fn context_window_downgrade_triggers_auto_compact() {
    use xai_grok_sampling_types::ApiBackend;

    // Initial config: 500k context, Responses backend (matches grok-4.5)
    let config = SamplingConfig {
        base_url: "https://api.x.ai/v1".to_string(),
        model: "grok-4.5".to_string(),
        temperature: Some(0.7),
        top_p: Some(0.95),
        api_backend: ApiBackend::Responses,
        context_window: NonZeroU64::new(500_000).unwrap(),
        ..Default::default()
    };

    let h = TestHarness::with_config(vec![], config);

    // Simulate 217k tokens of conversation (matching turn 587's total_tokens)
    h.handle.record_token_usage(217_000);

    // Pre-downgrade: 217k / 500k = 43% — well under auto-compact threshold
    let pre = h.handle.get_sampling_config().await.unwrap();
    assert_eq!(pre.context_window.get(), 500_000);

    let trigger = h.handle.check_auto_compact_needed(85).await;
    assert!(
        trigger.is_none(),
        "should NOT trigger auto-compact at 43% (217k/500k)"
    );

    // Simulate a context_window downgrade (e.g. model switch, response
    // header from cli-chat-proxy, or stale prefetched model list).
    let mut downgraded = pre.clone();
    downgraded.context_window = NonZeroU64::new(128_000).unwrap();
    h.handle.update_sampling_config(downgraded);

    // Post-downgrade: 217k / 128k = 170% — massively over capacity
    let post = h.handle.get_sampling_config().await.unwrap();
    assert_eq!(
        post.context_window.get(),
        128_000,
        "context_window should be overwritten by update_sampling_config"
    );
    assert_eq!(post.model, "grok-4.5", "model slug must not change");
    assert_eq!(
        post.api_backend,
        ApiBackend::Responses,
        "api_backend must not change"
    );

    // Now auto-compact sees the 128k window and fires
    let trigger = h.handle.check_auto_compact_needed(85).await;
    assert!(
        trigger.is_some(),
        "MUST trigger auto-compact at 170% (217k/128k) — this is the bug!"
    );
    let info = trigger.unwrap();
    assert_eq!(info.context_window, NonZeroU64::new(128_000).unwrap());
    assert_eq!(info.total_tokens, 217_000);
    // utilization_percent is u8 so it caps at 255, but we just need >85
    assert!(
        info.utilization_percent > 85,
        "utilization should be well above threshold but got {}%",
        info.utilization_percent
    );
}

// KV-cache prefix stability through `build_conversation_request` (prune, memory, images, restore).
// Prefix stability within a compaction epoch is what keeps the inference prefix cache hitting.
// Targets the sibling-Reasoning shape: no placeholder/splice machinery.

/// Serialize a ConversationRequest via the public `From` impl only.
/// After the sibling-Reasoning refactor the From output is the wire shape; type-stamping does not reorder items.
fn serialize_via_public_api(
    req: &xai_grok_sampling_types::ConversationRequest,
) -> serde_json::Value {
    use xai_grok_sampling_types::rs;
    let create_response: rs::CreateResponse = req.into();
    let mut body = serde_json::to_value(&create_response).unwrap();
    xai_grok_sampling_types::patch_reasoning_text_types(&mut body);
    // Sanity guard: the placeholder string from the pre-refactor design
    // must never appear in the serialized output. If a future change
    // re-introduces a stringly-typed splice, this catches it.
    let body_str = serde_json::to_string(&body).unwrap();
    assert!(
        !body_str.contains("__RAW_OUTPUT_PLACEHOLDER_"),
        "placeholder sentinel must never appear in serialized output \
         post-sibling-Reasoning refactor"
    );
    body
}

/// Assert that request N's serialized input is a byte-stable prefix of
/// request N+1's.
fn assert_prefix_stable_pair(
    base: &xai_grok_sampling_types::ConversationRequest,
    extended: &xai_grok_sampling_types::ConversationRequest,
    label: &str,
) {
    let base_body = serialize_via_public_api(base);
    let ext_body = serialize_via_public_api(extended);

    let base_input = base_body.get("input").and_then(|v| v.as_array()).unwrap();
    let ext_input = ext_body.get("input").and_then(|v| v.as_array()).unwrap();

    assert!(
        ext_input.len() >= base_input.len(),
        "{label}: extended request has fewer input items ({}) than base ({})",
        ext_input.len(),
        base_input.len(),
    );
    assert_eq!(
        ext_input.get(..base_input.len()).unwrap_or(&[]),
        base_input.as_slice(),
        "{label}: prefix broken. Base has {} items, extended has {}. \
         First divergence at index {}",
        base_input.len(),
        ext_input.len(),
        base_input
            .iter()
            .zip(ext_input.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(base_input.len()),
    );
}

/// Build a sibling Reasoning item with the given id and (optionally)
/// encrypted_content. Replaces the pre-refactor "AssistantItem.raw_output"
/// helper.
fn reasoning_sibling(id: &str, encrypted: Option<&str>) -> ConversationItem {
    use xai_grok_sampling_types::rs;
    ConversationItem::Reasoning(rs::ReasoningItem {
        id: Some(id.to_string()),
        summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
            text: format!("thinking for {id}"),
        })],
        content: None,
        encrypted_content: encrypted.map(str::to_owned),
        status: None,
    }.into())
}

/// Basic multi-turn prefix stability through build_request().
/// Each turn adds a user message + assistant response; the serialized
/// input from turn N must be a prefix of turn N+1.
#[tokio::test]
async fn prefix_stable_across_user_assistant_turns() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Hello"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("Hi there!"));
    h.handle
        .push_user_message(ConversationItem::user("How are you?"));

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "turn 1 -> turn 2");

    h.handle
        .push_assistant_response(ConversationItem::assistant("I'm well!"));
    h.handle.push_user_message(ConversationItem::user("Great"));

    let req3 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r3".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req2, &req3, "turn 2 -> turn 3");
}

/// Prefix stability when memory reminders are injected.
/// Once a memory reminder is established, subsequent requests with the
/// SAME reminder must produce stable prefixes.
#[tokio::test]
async fn prefix_stable_with_consistent_memory_injection() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("You are helpful."),
        ConversationItem::user("Hello"),
    ]);

    let req1 = h
        .handle
        .build_request(
            vec![],
            Some("Remember: user likes Rust".to_string()),
            false,
            None,
            "c".into(),
            "r1".into(),
        )
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("Hi!"));
    h.handle
        .push_user_message(ConversationItem::user("Tell me more"));

    let req2 = h
        .handle
        .build_request(
            vec![],
            Some("Remember: user likes Rust".to_string()),
            false,
            None,
            "c".into(),
            "r2".into(),
        )
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "memory-injected turn 1 -> turn 2");
}

/// Prefix stability with Reasoning siblings through the full build_request pipeline.
/// Structural equivalent of the earlier raw_output test on the post-refactor data model.
#[tokio::test]
async fn prefix_stable_with_reasoning_siblings_through_build_request() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("u1"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    // Push Reasoning sibling + Assistant (the new ordering produced by
    // `response_to_conversation_items`: Reasoning before Assistant).
    h.handle
        .push_tool_result(reasoning_sibling("r_abc", Some("enc1")));
    h.handle
        .push_assistant_response(ConversationItem::assistant("response 1"));
    h.handle.push_user_message(ConversationItem::user("u2"));

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "Reasoning sibling turn 1 -> turn 2");

    // Push another turn's Reasoning + Assistant
    h.handle
        .push_tool_result(reasoning_sibling("r_def", Some("enc2")));
    h.handle
        .push_assistant_response(ConversationItem::assistant("response 2"));
    h.handle.push_user_message(ConversationItem::user("u3"));

    let req3 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r3".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(
        &req2,
        &req3,
        "Reasoning sibling turn 2 -> turn 3 (cross-turn prefix-stability regression)",
    );
}

/// Tool definitions are in the `tools` field, not the `input` array.
/// Changing the tool set between requests must not affect the input prefix.
#[tokio::test]
async fn prefix_stable_after_tool_schema_change() {
    use xai_grok_sampling_types::{ToolExposure, ToolSpec};

    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ]);

    let tools_v1 = vec![ToolSpec {
        name: "read_file".to_string(),
        description: Some("Read a file".to_string()),
        parameters: serde_json::json!({"type": "object"}),
        exposure: ToolExposure::default(),

        namespace: None,
    }];

    let req1 = h
        .handle
        .build_request(tools_v1, None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("read it"));
    h.handle
        .push_user_message(ConversationItem::user("now edit"));

    let tools_v2 = vec![
        ToolSpec {
            name: "read_file".to_string(),
            description: Some("Read a file".to_string()),
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "edit_file".to_string(),
            description: Some("Edit a file".to_string()),
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
    ];

    let req2 = h
        .handle
        .build_request(tools_v2, None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "tool schema v1 -> v2");
}

/// Model switch between turns: model is in request metadata, not input
/// items. Input prefix must remain stable.
#[tokio::test]
async fn prefix_stable_after_model_switch() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));
    h.handle
        .push_user_message(ConversationItem::user("continue"));

    let new_config = SamplingConfig {
        model: "grok-3-mini".to_string(),
        ..test_config()
    };
    h.handle.update_sampling_config(new_config);

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "model switch");
}

/// Synthetic user messages (doom loop warning, auto-continue) are
/// appended -- not inserted before existing items -- so the prefix
/// must remain stable.
#[tokio::test]
async fn prefix_stable_with_synthetic_user_messages() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));

    h.handle
        .push_user_message(ConversationItem::system_reminder("stop looping"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("ok"));
    h.handle
        .push_user_message(ConversationItem::auto_continue("keep going"));

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "with synthetic user messages");
}

/// Prefix stability after size-gated image eviction near the 50 MB ceiling.
/// Text items before the evicted region must stay prefix-stable in relative order.
#[tokio::test]
async fn prefix_stable_after_image_pruning() {
    use xai_grok_sampling_types::ContentPart;

    // Large enough that the serialized body crosses the compaction trigger.
    let big_image_url = format!(
        "data:image/png;base64,{}",
        "A".repeat(crate::image_budget::IMAGE_COMPACT_TRIGGER_BYTES)
    );

    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::User(xai_grok_sampling_types::UserItem {
            content: vec![
                ContentPart::Text {
                    text: "look at this image".into(),
                },
                ContentPart::Image {
                    url: big_image_url.into(),
                },
            ],
            synthetic_reason: SyntheticReason::Human,
            ..Default::default()
        }),
        ConversationItem::assistant("I see it"),
        ConversationItem::user("u2"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("a2"));
    h.handle
        .push_user_message(ConversationItem::User(xai_grok_sampling_types::UserItem {
            content: vec![
                ContentPart::Text {
                    text: "new image".into(),
                },
                ContentPart::Image {
                    url: "data:image/png;base64,newImageData".into(),
                },
            ],
            synthetic_reason: SyntheticReason::Human,
            ..Default::default()
        }));

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    // Image stripping mutates the old user turn, so full byte-level prefix stability cannot hold there.
    // Verify system prompt preserved, items grew, and text items keep relative order.
    let body1 = serialize_via_public_api(&req1);
    let body2 = serialize_via_public_api(&req2);

    let input1 = body1.get("input").and_then(|v| v.as_array()).unwrap();
    let input2 = body2.get("input").and_then(|v| v.as_array()).unwrap();

    assert_eq!(
        input1.first(),
        input2.first(),
        "system prompt must be preserved after image pruning"
    );
    assert!(
        input2.len() > input1.len(),
        "extended request must have more items"
    );

    let extract_text_items = |input: &[serde_json::Value]| -> Vec<String> {
        input
            .iter()
            .filter_map(|v| {
                let role = v.get("role").and_then(|r| r.as_str())?;
                let content = v.get("content").and_then(|c| c.as_str())?;
                Some(format!("{role}:{content}"))
            })
            .collect()
    };
    let texts1 = extract_text_items(input1);
    let texts2 = extract_text_items(input2);
    let mut idx2 = 0;
    for t1 in &texts1 {
        while texts2.get(idx2).is_some_and(|x| x != t1) {
            idx2 += 1;
        }
        assert!(
            idx2 < texts2.len(),
            "text item {t1:?} from req1 must appear in req2 in the same order"
        );
        idx2 += 1;
    }
}

/// Regression: small images under the 50 MB ceiling must be preserved across turns.
/// Rewriting old images every turn busted the KV-cache prefix (the behavior this size-gate replaces).
#[tokio::test]
async fn build_request_preserves_small_old_images() {
    use xai_grok_sampling_types::{ContentPart, UserItem};

    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::User(UserItem {
            content: vec![
                ContentPart::Text {
                    text: "look at this".into(),
                },
                ContentPart::Image {
                    url: "data:image/png;base64,iVBORw0KGgo=".into(),
                },
            ],
            synthetic_reason: SyntheticReason::Human,
            ..Default::default()
        }),
        ConversationItem::assistant("I see it"),
        ConversationItem::user("follow up question"),
    ]);

    let req = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();

    // The old user turn's image must survive (small payload, far under 50 MB),
    // so the KV-cache prefix stays byte-stable instead of being rewritten.
    let image_retained = req.items.iter().any(|item| {
        matches!(item, ConversationItem::User(u)
            if u.content.iter().any(|p| matches!(p, ContentPart::Image { .. })))
    });
    assert!(
        image_retained,
        "a small old image must be preserved, not stripped to a placeholder"
    );
}

#[tokio::test]
async fn build_request_budgets_tool_images_on_request_copy_only() {
    use xai_grok_sampling_types::{ContentPart, ToolCall};

    let image_url = format!(
        "data:image/png;base64,{}",
        "A".repeat(crate::image_budget::IMAGE_COMPACT_TRIGGER_BYTES)
    );
    let source = vec![
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: r#"{"target_file":"image.png"}"#.into(),
        }]),
        ConversationItem::tool_result_with_images(
            "call-1",
            "tool text",
            vec![ContentPart::Image {
                url: image_url.into(),
            }],
        ),
    ];
    let source_bytes = serde_json::to_vec(&source).unwrap().len();
    let mut h = TestHarness::with_conversation(source);
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let event = h.next_event().await;
    let canonical = h.handle.get_conversation().await;

    let ChatStateEvent::ImageBudget {
        body_bytes,
        body_bytes_after,
        inline_images,
        needs_image_compaction,
        evicted,
        ..
    } = event
    else {
        panic!("expected image budget event");
    };
    assert_eq!(body_bytes, source_bytes);
    assert_eq!(
        body_bytes_after,
        serde_json::to_vec(&request.items).unwrap().len()
    );
    assert_eq!(inline_images, 1);
    assert!(needs_image_compaction);
    assert_eq!(evicted, 1);
    let Some(ConversationItem::ToolResult(request_result)) = request.items.get(1) else {
        panic!("expected request tool result");
    };
    assert!(request_result.images.is_empty());
    assert_eq!(request_result.tool_call_id, "call-1");
    assert!(request_result.content.starts_with("tool text\n\n"));
    assert!(
        request_result
            .content
            .contains("images from this tool result were removed")
    );
    let Some(ConversationItem::ToolResult(canonical_result)) = canonical.get(1) else {
        panic!("expected canonical tool result");
    };
    assert_eq!(canonical_result.images.len(), 1);
    assert_eq!(canonical_result.content.as_ref(), "tool text");
}

/// Prefix stability after tool result pruning above 50% utilization.
/// Pruning happens on a clone — items outside the pruned region must remain identical.
#[tokio::test]
async fn prefix_stable_after_tool_result_pruning() {
    let h = TestHarness::with_context_window(10_000);

    h.handle.push_user_message(ConversationItem::system("sys"));
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("a1"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("c1", "x".repeat(500)));
    h.handle.push_user_message(ConversationItem::user("q2"));

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("a2"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("c2", "y".repeat(500)));
    h.handle.push_user_message(ConversationItem::user("q3"));
    h.handle.record_token_usage(6000); // > 50% of 10k context

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    let body1 = serialize_via_public_api(&req1);
    let body2 = serialize_via_public_api(&req2);
    let input1 = body1.get("input").and_then(|v| v.as_array()).unwrap();
    let input2 = body2.get("input").and_then(|v| v.as_array()).unwrap();

    assert_eq!(
        input1.first(),
        input2.first(),
        "system prompt must be stable after pruning"
    );
    assert!(
        input2.len() >= input1.len(),
        "pruned request should still have >= items"
    );

    let extract_user_texts = |input: &[serde_json::Value]| -> Vec<String> {
        input
            .iter()
            .filter_map(|v| {
                if v.get("role").and_then(|r| r.as_str()) == Some("user") {
                    v.get("content").and_then(|c| c.as_str()).map(String::from)
                } else {
                    None
                }
            })
            .collect()
    };
    let users1 = extract_user_texts(input1);
    let users2 = extract_user_texts(input2);
    let mut idx2 = 0;
    for u1 in &users1 {
        while users2.get(idx2).is_some_and(|x| x != u1) {
            idx2 += 1;
        }
        assert!(
            idx2 < users2.len(),
            "user message {u1:?} from req1 must appear in req2 in same order"
        );
        idx2 += 1;
    }
}

/// `BackendToolCall` items (web search) must serialize stably across
/// turns. Once emitted, a backend tool call sits at a fixed position
/// in the conversation list and the wire input.
#[tokio::test]
async fn prefix_stable_with_backend_tool_calls() {
    use xai_grok_sampling_types::{BackendToolCallItem, BackendToolKind, rs};

    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("search for capybaras"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("Found info about capybaras"));
    h.handle
        .push_tool_result(ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::WebSearch(rs::WebSearchToolCall {
                id: "ws_capybara".to_string(),
                status: rs::WebSearchCallStatus::Completed,
                action: Some(rs::WebSearchToolCallAction::Search(rs::WebSearchActionSearch {
                    query: Some("capybara facts".to_string()),
                    queries: None,
                    sources: Some(vec![]),
                })),
            }),
        }));
    h.handle
        .push_user_message(ConversationItem::user("tell me more"));

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req2, "with backend tool calls");

    h.handle
        .push_assistant_response(ConversationItem::assistant("More capybara info"));
    h.handle.push_user_message(ConversationItem::user("thanks"));

    let req3 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r3".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req2, &req3, "backend tool call stable across 3 turns");
}

/// Snapshot/restore must preserve prefix stability within the same
/// compaction epoch. After restoring a snapshot, build_request output
/// should match what it was before the restore.
#[tokio::test]
async fn prefix_stable_after_session_resume() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ]);

    let req1 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r1".into())
        .await
        .unwrap();

    h.handle
        .push_assistant_response(ConversationItem::assistant("hi"));
    h.handle.push_user_message(ConversationItem::user("q2"));

    let req2 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r2".into())
        .await
        .unwrap();

    let snapshot = h.handle.snapshot().await.unwrap();

    h.handle
        .replace_conversation(vec![ConversationItem::system("different")]);

    h.handle.restore_snapshot(snapshot);

    let req3 = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r3".into())
        .await
        .unwrap();

    assert_prefix_stable_pair(&req1, &req3, "after session resume");

    let body2 = serialize_via_public_api(&req2);
    let body3 = serialize_via_public_api(&req3);
    let input2 = body2.get("input").and_then(|v| v.as_array()).unwrap();
    let input3 = body3.get("input").and_then(|v| v.as_array()).unwrap();
    assert_eq!(
        input2, input3,
        "restored snapshot must produce identical request items"
    );
}

// ============================================================================
// Out-of-band history repair (x.ai/session/repair)
// ============================================================================

/// Bricked-session shape: an orphaned tool result survives load (the eager
/// repairs only fix dangling calls) and 400s on every request. The
/// out-of-band `RepairHistory` command must strip it and persist the fix.
#[tokio::test]
async fn repair_history_command_strips_orphan_and_persists() {
    use xai_grok_sampling_types::ToolCall;

    let corrupted = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("prompt"),
        // ← assistant owning call_LOST is missing (skipped corrupt line)
        ConversationItem::tool_result("call_LOST", "orphaned"),
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call_OK".into(),
            name: "read_file".to_string(),
            arguments: "{}".into(),
        }]),
        ConversationItem::tool_result("call_OK", "fine"),
    ];
    let mut h = TestHarness::with_conversation(corrupted);

    // Load-time repairs leave the orphan in place (the bug under test).
    assert_eq!(h.handle.get_conversation().await.len(), 5);
    h.drain_persistence();

    // Dry run: reports the orphan, mutates nothing, persists nothing.
    let report = h.handle.repair_history(true, None).await.unwrap().unwrap();
    assert!(report.changed());
    assert_eq!(report.stripped_tool_result_ids, vec!["call_LOST"]);
    assert_eq!(h.handle.get_conversation().await.len(), 5);
    assert!(h.drain_persistence().is_empty(), "dry run must not persist");

    // Real repair: orphan stripped, fix persisted via a full history replace.
    let report = h.handle.repair_history(false, None).await.unwrap().unwrap();
    assert!(report.changed());
    assert_eq!(report.stripped_tool_result_ids, vec!["call_LOST"]);

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 4);
    assert!(!conv.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(tr) if tr.tool_call_id == "call_LOST"
    )));

    let replaced = h
        .drain_persistence()
        .into_iter()
        .find_map(|r| match r {
            PersistenceRecord::ReplaceHistory(items) => Some(items),
            _ => None,
        })
        .expect("repair must persist a full history replace");
    assert_eq!(replaced.len(), 4);

    // Idempotent: a second repair reports no changes and persists nothing.
    let report = h.handle.repair_history(false, None).await.unwrap().unwrap();
    assert!(!report.changed());
    assert!(h.drain_persistence().is_empty());
}

/// A repair command processed while the shared turn-active flag is set must
/// be refused without mutating or persisting anything (the in-actor check
/// closes the race with a turn starting after the caller's own check).
#[tokio::test]
async fn repair_history_command_refused_while_turn_active() {
    let corrupted = vec![
        ConversationItem::user("prompt"),
        ConversationItem::tool_result("call_ORPHAN", "orphaned"),
    ];
    let mut h = TestHarness::with_conversation(corrupted);
    h.drain_persistence();

    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let result = h
        .handle
        .repair_history(false, Some(flag.clone()))
        .await
        .unwrap();
    assert!(matches!(result, Err(crate::commands::RepairHistoryBlocked)));
    // Nothing was mutated or persisted.
    assert_eq!(h.handle.get_conversation().await.len(), 2);
    assert!(h.drain_persistence().is_empty());

    // Once the turn ends, the same call succeeds.
    flag.store(false, std::sync::atomic::Ordering::SeqCst);
    let report = h
        .handle
        .repair_history(false, Some(flag))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.stripped_tool_result_ids, vec!["call_ORPHAN"]);
}

#[tokio::test]
async fn restore_snapshot_restores_all_fields() {
    let mut h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("msg"));
    h.handle.record_token_usage(500);
    h.handle.increment_prompt_index();

    // Drain events from the mutations above
    let _ = h.handle.get_conversation().await;
    h.drain_events();

    let snapshot = h.handle.snapshot().await.unwrap();
    assert_eq!(snapshot.prompt_index, 1);
    assert_eq!(snapshot.total_tokens, 500);
    assert_eq!(snapshot.conversation.len(), 1);

    // Replace state
    h.handle.replace_conversation(vec![]);
    let _ = h.handle.get_conversation().await;

    // Restore
    h.handle.restore_snapshot(snapshot);

    let conv = h.handle.get_conversation().await;
    assert_eq!(conv.len(), 1);
    let idx = h.handle.get_prompt_index().await;
    assert_eq!(idx, 1);
    let tokens = h.handle.get_total_tokens().await;
    assert_eq!(tokens, 500);
}

// ============================================================================
// MGW F2 (apex-ayl.113) — actor assembly: top_k / stop_sequences thread
// from the SamplingConfig; metadata.user_id = the OS-user hash (FIX-PASS 4).
// ============================================================================

#[tokio::test]
async fn mgw_f2_actor_threads_top_k_and_stop_sequences_into_request() {
    // U-RED-1 (actor half): the row-resolved values reach the
    // ConversationRequest the actor hands to the sampler.
    let mut config = test_config();
    config.top_k = Some(40);
    config.stop_sequences = Some(vec!["MGW-STOPSEQ-END".to_owned()]);
    let mut h = TestHarness::with_config(vec![], config);
    h.handle.push_user_message(ConversationItem::user("hello"));
    let request = h
        .handle
        .build_request(
            vec![],
            None,
            false,
            None,
            "conv-1".to_owned(),
            "req-1".to_owned(),
        )
        .await
        .expect("actor alive");
    assert_eq!(
        request.top_k,
        Some(40),
        "SamplingConfig.top_k must thread into the ConversationRequest"
    );
    assert_eq!(
        request.stop_sequences.as_deref(),
        Some(std::slice::from_ref(&"MGW-STOPSEQ-END".to_owned())),
        "SamplingConfig.stop_sequences must thread into the ConversationRequest"
    );
}

#[tokio::test]
async fn mgw_f2_actor_emits_os_user_hash_as_metadata_user_id() {
    // U-RED-3 (actor half): the main-turn actor path always emits
    // user_id = msgw_user_id_hash(); the projected wire body carries
    // "metadata":{"user_id":"<that 64-hex value>"}.
    let mut h = TestHarness::with_config(vec![ConversationItem::user("hello")], test_config());
    let request = h
        .handle
        .build_request(
            vec![],
            None,
            false,
            None,
            "conv-1".to_owned(),
            "req-1".to_owned(),
        )
        .await
        .expect("actor alive");
    let expected = super::request_builder::tests::mgw_f2_expected_user_id_hash();
    assert_eq!(
        request.user_id.as_ref(),
        expected.as_ref(),
        "actor user_id must be the deterministic OS-user hash (helper is the \
         ONLY producer; no session-id path)"
    );
    let msgs = xai_grok_sampling_types::conversation::build_messages_request(&request);
    let json = serde_json::to_value(&msgs).unwrap();
    match &expected {
        Some(hash) => assert_eq!(
            json.pointer("/metadata/user_id"),
            Some(&serde_json::Value::String(hash.clone())),
            "projected body must carry metadata.user_id: {json:#}"
        ),
        None => assert!(
            json.get("metadata").is_none(),
            "unresolvable identity ⇒ metadata omitted (pre-cut parity): {json:#}"
        ),
    }
}

// ============================================================================
// MGW F5 (apex-ayl.114) — actor assembly: disable_parallel_tool_use +
// tool_cache_breakpoint thread from the SamplingConfig onto the
// ConversationRequest (the producer nests dptu into tool_choice and places
// the per-tool cache breakpoint).
// ============================================================================

#[tokio::test]
async fn mgw_f5_actor_threads_dptu_and_tool_cache_breakpoint_into_request() {
    // U-RED (actor half, compile RED pre-cut): the row-resolved values reach
    // the ConversationRequest the actor hands to the sampler.
    use xai_grok_sampling_types::conversation::ToolCacheBreakpoint;
    let mut config = test_config();
    config.disable_parallel_tool_use = Some(true);
    config.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    let mut h = TestHarness::with_config(vec![], config);
    h.handle.push_user_message(ConversationItem::user("hello"));
    let request = h
        .handle
        .build_request(
            vec![],
            None,
            false,
            None,
            "conv-1".to_owned(),
            "req-1".to_owned(),
        )
        .await
        .expect("actor alive");
    assert_eq!(
        request.disable_parallel_tool_use,
        Some(true),
        "SamplingConfig.disable_parallel_tool_use must thread into the ConversationRequest"
    );
    assert_eq!(
        request.tool_cache_breakpoint,
        Some(ToolCacheBreakpoint::Last),
        "SamplingConfig.tool_cache_breakpoint must thread into the ConversationRequest"
    );
}

#[tokio::test]
async fn mgw_f5_actor_default_keeps_tool_control_keys_absent() {
    // U-PARITY (actor half, green both sides): default config (no F5 keys)
    // ⇒ both fields None AND the projected wire carries no tool_choice key
    // and no tool cache_control (the actor path hardcodes tool_choice None;
    // None choice + no toggle ⇒ absent, pre-cut parity).
    let mut h = TestHarness::with_config(vec![ConversationItem::user("hello")], test_config());
    let request = h
        .handle
        .build_request(
            vec![],
            None,
            false,
            None,
            "conv-1".to_owned(),
            "req-1".to_owned(),
        )
        .await
        .expect("actor alive");
    assert!(
        request.disable_parallel_tool_use.is_none(),
        "default config ⇒ disable_parallel_tool_use None"
    );
    assert!(
        request.tool_cache_breakpoint.is_none(),
        "default config ⇒ tool_cache_breakpoint None"
    );
    let msgs = xai_grok_sampling_types::conversation::build_messages_request(&request);
    let json = serde_json::to_value(&msgs).unwrap();
    assert!(
        json.get("tool_choice").is_none(),
        "no choice + no toggle ⇒ tool_choice key absent (pre-cut parity): {json:#}"
    );
    if let Some(tools) = msgs.tools() {
        for (i, t) in tools.iter().enumerate() {
            // MGW F1 (apex-ayl.115): union-forced — the marker field now
            // lives on the Custom variant of the untagged ToolParam union.
            let none_cc = match t {
                xai_grok_sampling_types::messages::ToolParam::Custom(c) => c.cache_control.is_none(),
                xai_grok_sampling_types::messages::ToolParam::Server(_) => false,
            };
            assert!(
                none_cc,
                "default config ⇒ tools[{i}].cache_control None: {json:#}"
            );
        }
    }
}

// ---------- apex-waj.21: the discovery pair through actor history mutations ----------
//
// A-26 (RULING-apex-waj-18): `tool_search_output` is the only record of the tool set
// the provider loaded, so no actor-side rewrite — persist, strip, project, rewind —
// may lose or split it. M-D17 covers the rewind snap; the rest pin the keeps.

/// The pair the provider authored: completed client call, completed namespaced
/// output, one join key. The shapes are the captures'; the join key is set here
/// because the captures split the pair across files.
const DISCOVERY_TEST_KEY: &str = "call_AOphypzlL1KKckJugyBS2PYn";

fn discovery_item(raw: serde_json::Value) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(raw)
            .expect("fixture is a tool_search item"),
    }
}

fn discovery_call_item() -> ConversationItem {
    discovery_item(serde_json::json!({
        "type": "tool_search_call",
        "id": "tsc_02005a6c7856d15c016ab6aa70e9208194bc939a9b4707c556",
        "call_id": DISCOVERY_TEST_KEY,
        "status": "completed",
        "execution": "client",
        "arguments": { "query": "crm order management", "limit": 8 }
    }))
}

fn discovery_output_item() -> ConversationItem {
    discovery_item(serde_json::json!({
        "type": "tool_search_output",
        "id": "tso_01a0d978-6771-7420-8b21-567a1f96b61c",
        "call_id": DISCOVERY_TEST_KEY,
        "status": "completed",
        "execution": "client",
        "tools": [{
            "type": "namespace",
            "name": "mcp__ratchet_fixture",
            "tools": [{ "type": "function", "name": "crm_fixture_tool_00" }]
        }]
    }))
}

fn discovery_half_count(items: &[ConversationItem]) -> usize {
    items.iter().filter(|item| item.discovery().is_some()).count()
}

/// M-D17a: a turn's discovery siblings reach persistence through the same append seam
/// the shell uses for backend tool items, in authoring order, so a resumed session
/// reloads the pair rather than starting a search the provider already answered.
#[tokio::test]
async fn push_model_output_persists_both_halves_of_a_discovery_pair() {
    let mut h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("find the crm tools"));
    h.handle.push_model_output(discovery_call_item());
    h.handle.push_model_output(discovery_output_item());

    let conv = h.handle.get_conversation().await;
    assert_eq!(discovery_half_count(&conv), 2, "both halves are stored");
    let keys: Vec<Option<&str>> = conv
        .iter()
        .filter_map(|item| item.discovery())
        .map(|item| item.call_id())
        .collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1], "the stored pair still shares its call_id");

    let records = h.drain_persistence();
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record, PersistenceRecord::Message(_)))
            .count(),
        3,
        "user + call + output each append one line; a dropped sibling is the A-26 loss"
    );
}

/// M-D17b: the model-bound strip keeps the pair. The strip drops the provider's
/// model-bound CONTINUATION state (reasoning, backend tool calls); a discovery pair is
/// provider-side loaded-tool state and is not in its set, so the rewrite must not even
/// fire (a needless backup-gated full-history write is itself a regression).
#[tokio::test]
async fn strip_model_bound_history_keeps_a_discovery_pair_and_writes_nothing() {
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::user("q"),
        discovery_call_item(),
        discovery_output_item(),
        ConversationItem::assistant("a"),
    ]);
    let outcome = h.handle.strip_model_bound_history().await;
    assert_eq!(
        outcome,
        crate::StripOutcome::NoMatch,
        "a discovery pair is not model-bound state; stripping it would be the A-26 drop"
    );
    let conv = h.handle.get_conversation().await;
    assert_eq!(discovery_half_count(&conv), 2);
    assert!(
        h.drain_persistence().is_empty(),
        "changed == 0 must not rewrite the stored history"
    );
}

/// The switch-time projection must report zero changes for a history whose only
/// non-portable content is a discovery pair. A spurious non-zero would rewrite the
/// whole stored conversation (and its backup) on every model switch.
#[tokio::test]
async fn project_switch_history_reports_no_change_for_a_discovery_pair_only_history() {
    let mut h = TestHarness::with_conversation(vec![
        ConversationItem::user("q"),
        discovery_call_item(),
        discovery_output_item(),
        ConversationItem::assistant("a"),
    ]);
    let outcome = h
        .handle
        .project_switch_history("gpt-5.5", None, &az_strict_responses_route())
        .await;
    assert_eq!(
        outcome,
        crate::StripOutcome::NoMatch,
        "AzStrict projection has no rule for a discovery pair; touching one is A-26"
    );
    let conv = h.handle.get_conversation().await;
    assert_eq!(discovery_half_count(&conv), 2, "both halves ride the switch verbatim");
    let raws: Vec<&serde_json::Value> = conv
        .iter()
        .filter_map(|item| item.discovery())
        .map(|item| item.raw())
        .collect();
    assert_eq!(
        raws,
        vec![discovery_call_item().discovery().unwrap().raw(), discovery_output_item().discovery().unwrap().raw()],
        "the provider bytes are the ones that went in"
    );
    assert!(h.drain_persistence().is_empty(), "no change means no rewrite");
}

/// The route for the switch-projection test whose subject is the shipped AzStrict arms:
/// a `/v1/responses` row on an AZ-strict boundary, admission closed. Built through
/// [`TargetRoute::new`] because that is the only construction path (SPEC-W2 PA-4); named
/// rather than inline so the boundary it pins is readable at the call site.
fn az_strict_responses_route() -> TargetRoute {
    TargetRoute::new(
        xai_grok_sampling_types::ApiBackend::Responses,
        Boundary::AzStrict,
        xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: false,
        },
    )
}

/// apex-waj.35 (SPEC-W2 T-1, with T-3 folded in): the switch projection takes the ROUTE,
/// not the slug. `mutations.rs` used to call `model_boundary_class(target_model)` itself;
/// with the tuple threaded from the target row it must read `route.boundary()`, so a route
/// that disagrees with the slug is answered by the route.
///
/// `glm-5.2` is deliberately a VL-lenient slug — that class drops nothing here — so a
/// mutation site still keying on the slug reports `NoMatch` and this test fails. The Vertex
/// arm is the observable: a non-carrier backend call is pair-atomically removed on a Vertex
/// target and on no other. It stands in for T-1's stated observable ("sees D3 instead of
/// D2") because the tier arms are apex-waj.2's, not this bead's — the boundary is the one
/// axis of the tuple the projector consumes at this head.
///
/// Building `SearchAdmission` and `TargetRoute` from this crate is the T-3 proof: PA-3's
/// widening is three changes (the type, the fields plus `admitted()`, and a construction
/// path), and a half-done one does not even warn here.
#[tokio::test]
async fn route_tuple_reaches_the_projector_from_the_actor() {
    let web_search: xai_grok_sampling_types::rs::WebSearchToolCall =
        serde_json::from_value(serde_json::json!({
            "action": {"type": "search", "query": "vertex-only drop"},
            "id": "fc_route_tuple",
            "status": "completed"
        }))
        .expect("valid web search fixture");
    let h = TestHarness::with_conversation(vec![
        ConversationItem::user("q1"),
        ConversationItem::BackendToolCall(xai_grok_sampling_types::BackendToolCallItem {
            kind: xai_grok_sampling_types::BackendToolKind::WebSearch(web_search),
        }),
        ConversationItem::assistant("a1"),
    ]);
    let admission = xai_grok_sampling_types::SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    };
    assert!(
        admission.admitted(),
        "admitted() is reachable and is the conjunction of both signals"
    );
    let route = TargetRoute::new(
        xai_grok_sampling_types::ApiBackend::Responses,
        Boundary::Vertex,
        admission,
    );
    assert_eq!(
        route.boundary(),
        Boundary::Vertex,
        "the tuple carries the boundary it was built with"
    );

    let outcome = h
        .handle
        .project_switch_history("glm-5.2", None, &route)
        .await;
    assert!(
        matches!(outcome, crate::StripOutcome::Applied { .. }),
        "a Vertex ROUTE must drive the Vertex arms even though the slug class is VL-lenient: {outcome:?}"
    );
    let conv = h.handle.get_conversation().await;
    assert!(
        !conv
            .iter()
            .any(|item| matches!(item, ConversationItem::BackendToolCall(_))),
        "the non-carrier backend call goes with the Vertex target: {conv:?}"
    );
    assert_eq!(
        conv.len(),
        2,
        "only the portable user + assistant items remain"
    );
}

/// M-D17a2: a rewind to a turn boundary keeps the pair. `truncate_to_prompt_index`
/// cuts at the NEXT `User` item, so a turn that was answered keeps everything the
/// provider answered with — dropping the pair here would be the A-26 strip wearing a
/// rewind's clothes.
#[tokio::test]
async fn rewind_to_a_turn_boundary_keeps_a_discovery_pair_intact() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q1"));
    h.handle.increment_prompt_index();
    h.handle.push_model_output(discovery_call_item());
    h.handle.push_model_output(discovery_output_item());
    h.handle.push_assistant_response(ConversationItem::assistant("a1"));
    h.handle.push_user_message(ConversationItem::user("q2"));
    h.handle.increment_prompt_index();
    assert_eq!(h.handle.get_prompt_index().await, 2, "two prompts cached");

    h.handle.truncate_to_prompt_index(1).await;
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        discovery_half_count(&conv),
        2,
        "the kept turn loses neither half, got {conv:?}"
    );
    let halves: Vec<&str> = conv
        .iter()
        .filter_map(|item| item.discovery())
        .map(|t| t.kind().item_type())
        .collect();
    assert_eq!(
        halves,
        vec!["tool_search_call", "tool_search_output"],
        "call still precedes its output in the stored order"
    );
    assert!(
        conv.iter()
            .any(|item| item.text_content().contains("crm order management")),
        "the kept pair keeps its model-visible trace"
    );
}

/// M-D17b2: when a cut genuinely does fall INSIDE a pair — here a `User` item that
/// landed between a call and its output — the pair-atomic snap must move the cut
/// DOWN to the group's first item and drop BOTH halves. Persisting `[call]` is the
/// strict-backend 400 shape; persisting `[output]` alone references a call the
/// provider never saw.
#[tokio::test]
async fn rewind_snaps_a_cut_that_would_land_inside_a_discovery_pair() {
    // Synthetic interleaving on purpose: it is the only history shape that puts a
    // User boundary between the halves, which is what the snap exists to catch. The
    // index arithmetic itself is witnessed in
    // `snap_index_over_discovery_pairs_never_splits_a_group`.
    let h = TestHarness::with_conversation(vec![
        ConversationItem::user("q1"),
        discovery_call_item(),
        ConversationItem::user("q2"),
        discovery_output_item(),
        ConversationItem::assistant("a1"),
    ]);
    h.handle.increment_prompt_index();
    h.handle.increment_prompt_index();
    assert_eq!(h.handle.get_prompt_index().await, 2, "two prompts cached");

    h.handle.truncate_to_prompt_index(1).await;
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        discovery_half_count(&conv),
        0,
        "the cut sat between the halves; the snap must drop both, got {conv:?}"
    );
    assert_eq!(
        conv.len(),
        1,
        "the snap dropped back to the call, so the whole pair is gone, got {conv:?}"
    );
    assert!(
        !conv
            .iter()
            .any(|item| item.text_content().contains("crm order management")),
        "the pair's trace is gone too, not just the typed items"
    );
}

/// The operator-visible count: a desync that lost one half of a pair has to be
/// diagnosable from `/session-info`, so each half is counted.
#[tokio::test]
async fn get_conversation_counts_reports_discovery_halves() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::user("q"),
        discovery_call_item(),
        discovery_output_item(),
        ConversationItem::assistant("a"),
    ]);
    let counts = h.handle.get_conversation_counts().await;
    assert_eq!(counts.discovery, 2, "each half counts once");
    assert_eq!(counts.total, 4);
}

/// The pair is transparent to the dangling-call repair pass: a `tool_search_output`
/// is not an unanswered client tool call, so repairing must not synthesise a
/// `ToolResult` for it or treat the assistant behind it as unfinished.
#[tokio::test]
async fn repair_history_does_not_answer_a_discovery_pair_with_a_synthetic_result() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::user("q"),
        ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: "call_1".into(),
            name: "search".to_string(),
            arguments: "{}".into(),
        }]),
        discovery_call_item(),
        discovery_output_item(),
        ConversationItem::tool_result("call_1", "hits"),
    ]);
    let report = h
        .handle
        .repair_history(true, None)
        .await
        .expect("actor alive")
        .expect("no turn in flight");
    assert_eq!(
        report.synthetic_results_inserted, 0,
        "the discovery pair must not break the assistant→results walk: {report:?}"
    );
    assert!(
        report.stripped_tool_result_ids.is_empty(),
        "nor make a paired result look displaced: {report:?}"
    );
    let _ = h.handle.get_conversation().await;
}

/// W21R1-10: the salvage join treats a provider-executed tool search as a real step
/// boundary, exactly as it treats a hosted backend tool call — text before the search
/// belongs to an earlier step, not to the trailing report.
#[tokio::test]
async fn get_trailing_assistant_report_stops_at_a_discovery_step_boundary() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("seg1"));
    h.handle.push_model_output(discovery_call_item());
    h.handle.push_model_output(discovery_output_item());
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("seg2"));

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("seg2"),
        "the report stops at the search instead of joining across a step boundary"
    );
}

/// The other side of the same seek: a pair committed AFTER the last assistant text is
/// mid-turn noise, not a boundary and not a turn end — the backwards seek walks past it
/// to find the turn's last assistant text.
#[tokio::test]
async fn get_trailing_assistant_report_seeks_past_a_trailing_discovery_pair() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("q"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("the report"));
    h.handle.push_model_output(discovery_call_item());
    h.handle.push_model_output(discovery_output_item());

    assert_eq!(
        h.handle.get_trailing_assistant_report().await.as_deref(),
        Some("the report"),
        "a trailing pair neither hides the report nor truncates the walk"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// apex-waj.35 requirement 4 — the row admission persists at the switch and rides
// every later request. These two tests are the `xai-chat-state` half of the fix:
// `ConversationRequest::search_admission` has exactly two production writers — this
// producer (`actor/request_builder.rs:88`) and `xai-grok-shell`'s cache-aligned aux door
// (`acp_session_impl/side_call.rs:139`) — so if the producer here is wrong the
// declaration never reaches the wire no matter what the sampler's three call sites do.
// ─────────────────────────────────────────────────────────────────────────────

fn one_tool(name: &str) -> Vec<xai_grok_sampling_types::ToolSpec> {
    vec![xai_grok_sampling_types::ToolSpec {
        name: name.to_owned(),
        description: Some("a tool".to_owned()),
        parameters: serde_json::json!({"type": "object"}),
        exposure: xai_grok_sampling_types::ToolExposure::default(),

        namespace: None,
    }]
}

/// The request the turn would actually send: one declared tool, no memory reminder.
async fn build_turn_request(h: &TestHarness) -> xai_grok_sampling_types::ConversationRequest {
    h.handle
        .build_request(
            one_tool("read_file"),
            /* memory_reminder */ None,
            /* persist_memory_reminder */ false,
            /* trace */ None,
            "c".into(),
            "r".into(),
        )
        .await
        .expect("actor answers BuildConversationRequest")
}

/// The request a TOOL-LESS call would send: no declared tool, no memory reminder, no trace.
/// The labels are AGENTS §7 and mirror `build_turn_request` above; the callee is `build_request`
/// (`handle.rs:453`), whose labelled params are `memory_reminder`, `persist_memory_reminder`
/// and `trace`.
async fn build_tool_less_request(h: &TestHarness) -> xai_grok_sampling_types::ConversationRequest {
    h.handle
        .build_request(
            vec![],
            /* memory_reminder */ None,
            /* persist_memory_reminder */ false,
            /* trace */ None,
            "c".into(),
            "r".into(),
        )
        .await
        .expect("actor answers BuildConversationRequest")
}

/// A sampling config for one row, i.e. what the actor is spawned holding at boot. The operator
/// has left this row's `supports_search_tool` flag off.
fn row_config(model: &str) -> SamplingConfig {
    let mut config = test_config();
    config.model = model.to_owned();
    config
}

/// The same row with the operator's flag on: the config `xai-grok-shell`'s
/// `acp_session_impl/spawn.rs::chat_state_sampling_config` builds when the catalog row carries
/// the flag, and the one `handle_set_session_model` installs when the session switches onto it
/// (bead apex-waj.35).
fn flagged_row_config(model: &str) -> SamplingConfig {
    SamplingConfig {
        supports_search_tool: true,
        ..row_config(model)
    }
}

/// The declaration channel the sampler would splice for THIS request, as serialized
/// bytes — serde_json's object compare is order-blind, so byte equality is the
/// assertion that survives an inserted or re-keyed entry. Only non-trivial over a
/// populated hosted surface, so pair it with [`with_hosted_tools`]; the serialized BODY
/// is owned one altitude up, by `xai-grok-sampler`'s
/// `client::tests::unadmitted_route_sends_the_same_bytes_as_the_admission_less_call`
/// and `xai-grok-sampling-types`'s
/// `conversation::responses_tests::unadmitted_route_entries_stay_byte_identical`.
fn declaration_channel(request: &xai_grok_sampling_types::ConversationRequest) -> String {
    serde_json::to_string(&xai_grok_sampling_types::extra_tool_entries_for_route(
        &request.hosted_tools,
        request.search_admission,
        request.tool_search,
        &request.tools,
    ))
    .expect("entries serialize")
}

/// The channel the pre-item producer (`extra_tool_entries`) emits for the same
/// request — the byte-identical form every non-admitted route must keep.
fn pre_item_channel(request: &xai_grok_sampling_types::ConversationRequest) -> String {
    serde_json::to_string(&xai_grok_sampling_types::extra_tool_entries(
        &request.hosted_tools,
    ))
    .expect("entries serialize")
}

/// Give an actor-built request the hosted surface a row with `web_search`/`x_search` seeded
/// would carry, so comparing [`declaration_channel`] against [`pre_item_channel`] over it is a
/// real channel rather than `[] == []`.
///
/// `build_conversation_request` always assembles `hosted_tools: vec![]` — it is that struct
/// field's only PRODUCTION writer in this crate (`request_builder.rs:95`) — so a byte-identity
/// assertion straight off the actor's request compares empty arrays and cannot see a declaration
/// among hosted entries. Same surface the producer-level pin uses
/// (`responses_tests::unadmitted_route_entries_stay_byte_identical`), so the two altitudes are
/// comparing the same bytes. The admission under test still comes from the actor, unchanged.
fn with_hosted_tools(request: &mut xai_grok_sampling_types::ConversationRequest) {
    request.hosted_tools = vec![
        xai_grok_sampling_types::HostedTool::WebSearch { options: None },
        xai_grok_sampling_types::HostedTool::XSearch { options: None },
    ];
}

/// The producer's three states: a row the operator left off, an admitted row with a non-empty
/// declared surface, and the same row after the surface went empty. The row half comes from the
/// config that names the row; the surface half is recomputed per request (ruling D1).
#[tokio::test]
async fn build_request_carries_the_row_flag_over_its_own_tool_surface() {
    let h = TestHarness::with_conversation(vec![ConversationItem::user("q")]);

    let request = build_turn_request(&h).await;
    assert_eq!(
        request.search_admission,
        Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }),
        "an unflagged row still reports the surface it declares, and `admitted()` is what keeps \
         it off the wire"
    );
    assert!(
        !request.search_admission.is_some_and(|a| a.admitted()),
        "the flag is off, so this request rides the un-admitted route"
    );

    h.handle
        .update_sampling_config(flagged_row_config("gpt-5.6-sol"));

    let request = build_turn_request(&h).await;
    assert_eq!(
        request.search_admission,
        Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        }),
        "an admitted row plus a declared tool must put an admitted admission on the request"
    );
    assert!(
        request.search_admission.is_some_and(|a| a.admitted()),
        "and the request must therefore be admitted"
    );

    let request = build_tool_less_request(&h).await;
    assert_eq!(
        request.search_admission,
        Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: false,
        }),
        "the surface half is this request's own: declaring nothing closes the gate even though \
         the row's flag is still on"
    );
}

/// The asymmetry that proves WHICH half moves. The row flag is constant across the two requests
/// and only the declared surface changes: a producer that folded the pair once and cached it
/// fails the second assertion, and one that derived the row half from the surface fails the third.
#[tokio::test]
async fn build_request_recomputes_the_surface_half_per_request() {
    let h = TestHarness::with_conversation(vec![ConversationItem::user("q")]);
    h.handle
        .update_sampling_config(flagged_row_config("gpt-5.6-sol"));

    let with_tools = build_turn_request(&h).await;
    assert!(
        with_tools
            .search_admission
            .is_some_and(|a| a.has_searchable_tools),
        "an MCP connect after the row was installed must not leave the request on a stale \
        empty surface"
    );

    let without_tools = build_tool_less_request(&h).await;
    assert!(
        !without_tools.search_admission.is_some_and(|a| a.admitted()),
        "and an empty declared surface must close the gate on its own"
    );

    assert_eq!(
        with_tools.search_admission.map(|a| a.supports_search_tool),
        without_tools
            .search_admission
            .map(|a| a.supports_search_tool),
        "the row half is the config's own on both requests"
    );
}

/// RANGE.md §1's operator shape, at the actor seam: the session is SPAWNED already holding a
/// row whose operator flag is on, and nothing else ever happens — no `SetSessionModel`, no
/// `UpdateSamplingConfig`, no switch projection. The row the actor was spawned holding IS the
/// row the first request goes to (`actor/request_builder.rs` stamps `model` from
/// `state.sampling_config`), so that config's own flag must already be in force at boot.
/// Ruling D5 pins the `execution` value on the same entry, because `server` paired with the
/// description/parameters this producer always emits 400s `gpt-5.6-sol`.
#[tokio::test]
async fn the_row_flag_on_the_boot_config_admits_the_first_request() {
    let h = TestHarness::with_config(
        vec![ConversationItem::user("q")],
        flagged_row_config("gpt-5.6-sol"),
    );

    let request = build_turn_request(&h).await;
    assert!(
        request.search_admission.is_some_and(|a| a.admitted()),
        "a session that boots on an admitting row must be admitted on its very first request: \
         {:?}",
        request.search_admission
    );
    let entries = xai_grok_sampling_types::extra_tool_entries_for_route(
        &request.hosted_tools,
        request.search_admission,
        request.tool_search,
        &request.tools,
    );
    assert_eq!(
        entries
            .iter()
            .map(|e| e["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["tool_search"],
        "so the first request of the session carries the declaration"
    );
    assert_eq!(
        entries[0]["execution"],
        serde_json::json!("client"),
        "ruling D5: `server` paired with the description/parameters this producer always emits \
         400s the strict row: {:?}",
        entries[0]
    );
}

/// A session that boots onto a row whose flag is off stays on the un-admitted route, and an
/// explicit off must be indistinguishable on the wire from the feature not existing at all.
#[tokio::test]
async fn a_boot_config_that_declines_the_declaration_stays_unadmitted() {
    let h = TestHarness::with_config(vec![ConversationItem::user("q")], row_config("grok-4"));

    let mut request = build_turn_request(&h).await;
    with_hosted_tools(&mut request);
    assert_eq!(
        request.search_admission.map(|a| a.admitted()),
        Some(false),
        "the row declines, so the declared surface cannot open the gate on its own"
    );
    assert_eq!(
        declaration_channel(&request),
        pre_item_channel(&request),
        "and the channel is the pre-item channel, byte for byte, hosted entries included"
    );
}

/// Hazard (b): a RESUME of the same session. Bring-up rebuilds the actor from the restored
/// transcript plus the resolved row — the same `ChatState::new` path (`actor/state.rs:221`) a
/// new session takes — and the resume-time refresh in `xai-grok-shell`'s
/// `acp_session_impl/session_setup.rs:389` clones the config (`:496`) and re-sends it with only
/// the caps changed (`:505`, `:516`, installed at `:519-521`), so the row flag rides untouched. The
/// declaration must survive the refresh without any second message.
#[tokio::test]
async fn resuming_onto_an_admitting_row_keeps_the_declaration() {
    const ADMITTING_ROW: &str = "gpt-5.6-sol";
    let restored = vec![
        ConversationItem::system("restored system"),
        ConversationItem::user("a turn from before the restart"),
        ConversationItem::assistant("and its reply"),
    ];
    let h = TestHarness::with_config(restored, flagged_row_config(ADMITTING_ROW));

    let mut first = build_turn_request(&h).await;
    with_hosted_tools(&mut first);
    assert!(
        declaration_channel(&first).contains("tool_search"),
        "stage 1: the resumed transcript is admitted straight away"
    );

    let refreshed = xai_grok_sampling_types::SamplingConfig {
        context_window: NonZeroU64::new(256_000).expect("test window"),
        ..flagged_row_config(ADMITTING_ROW)
    };
    h.handle.update_sampling_config(refreshed);

    let mut request = build_turn_request(&h).await;
    with_hosted_tools(&mut request);
    assert_eq!(
        request.search_admission,
        Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        }),
        "a refresh that leaves the row in place must not cost the session its declaration"
    );
    assert!(declaration_channel(&request).contains("tool_search"));
}

/// The third writer of the installed config, and the only one that can move the row BACKWARD:
/// `ChatStateActor::restore_snapshot` (`actor/mutations.rs:707`) replaces `sampling_config`
/// wholesale (`:713`) on a rewind to a snapshot taken before a switch. Reached through the
/// handle's own snapshot/restore pair (`handle.rs:595` / `handle.rs:382`), because a rewind is
/// a command, not a field write.
#[tokio::test]
async fn restoring_a_snapshot_whose_row_admits_re_admits_the_declaration() {
    let h = TestHarness::with_config(vec![ConversationItem::user("q")], row_config("grok-4.5"));
    let unadmitted = build_turn_request(&h).await;
    assert!(
        !unadmitted.search_admission.is_some_and(|a| a.admitted()),
        "stage 1: the session starts on a row whose flag is off"
    );

    let mut snapshot = h
        .handle
        .snapshot()
        .await
        .expect("the actor answers the Snapshot query");
    snapshot.sampling_config = flagged_row_config("gpt-5.6-sol");
    h.handle.restore_snapshot(snapshot);

    let mut request = build_turn_request(&h).await;
    with_hosted_tools(&mut request);
    assert_eq!(
        request.search_admission.map(|a| a.supports_search_tool),
        Some(true),
        "the restored row's flag must be the one in force, not the flag the live session had"
    );
    assert!(
        declaration_channel(&request).contains("tool_search"),
        "so the declaration rides the very next request built off the restored state"
    );
}

/// Hazard (e): a TOOL-LESS auxiliary request on an admitting row must emit NO declaration. Nothing
/// sets a flag to get this answer: `build_conversation_request` computes the surface half from
/// the tools THIS request declares, so an empty surface closes ruling D1's gate by itself — which
/// is why no production `SamplingConfig` literal is allowed to hand-set the row flag here. The
/// tool-less doors in `xai-grok-shell` declare no tools and are correct to stay un-admitted —
/// eleven of them, and they get there two ways. Ten hand-build the request and leave this field
/// to `Default`, so they carry `None` rather than a computed denial:
/// `acp_session_impl/recap.rs:521` and `:666`, `acp_session_impl/laziness.rs:428`,
/// `session/goal_evaluator.rs:180`, `acp_session_impl/memory_dream.rs:487`/`:605` (no `tools:`
/// field) and `:854` (`tools: vec![]`), `acp_session_impl/sampler_turn.rs:938`, and the two
/// `from_items` chains `agent/subagent/mod.rs:1411` (sent at `:1424`) and
/// `session/image_describe.rs:367` (sent at `:372`) — neither chain calls `.with_tools(..)`,
/// and `from_items` fills the rest from `Default` (`conversation.rs:2630-2633`). The eleventh,
/// `acp_session_impl/title_refresh.rs:136`, is the only door a producer computes the answer
/// for: its `AuxCall` hands `tools: Vec::new()` to `parent_cached_request`
/// (`acp_session_impl/side_call.rs:108`), which rules it at
/// `acp_session_impl/side_call.rs:139`. The two routes are wire-identical —
/// `extra_tool_entries_for_route` denies the declaration to `None` and to an un-admitted pair at
/// one branch (`xai-grok-sampling-types/src/conversation/responses.rs:878-879`), so this test's ruling
/// covers all eleven. (`session/compaction.rs:1413` builds a tool-less
/// `ConversationRequest` too, but only to check item caps locally — it is not a request door.)
///
/// The CACHE-ALIGNED doors, which attach the main turn's tool surface instead of none, do not come
/// through this fn's `Default`: `parent_cached_request` (`acp_session_impl/side_call.rs:108`)
/// derives the admission over the tools that call declares — pinned shell-side by
/// `side_call::tests::a_side_call_on_an_admitted_row_carries_the_turns_admission` and its tool-less
/// sibling, not by this test. Two cache-aligned doors are still open at this revision, and they are
/// owed as one apex-waj.35 follow-up: the Responses arm of `generate_session_compact`
/// (`helpers/session_compact.rs:630`, fed from `session/compaction.rs:273` and
/// `session/helpers/full_replace_compaction.rs:133`) leaves the field to `Default` because the fn is
/// handed the sampler's `SamplerConfig`, which carries no row flag, so closing it needs the
/// admission threaded from those callers; and the Codex remote-compaction request
/// (`session/compaction.rs:1039-1042`, sent at `session/compaction.rs:1051`) attaches `hosted_tools`
/// and leaves the field to `Default` on a path whose body builder already reads it
/// (`xai-grok-sampler/src/client.rs:2736`). Until both close, those bodies' `tools` arrays diverge
/// from the turn's on an admitted row (apex-waj.35, owed).
#[tokio::test]
async fn a_tool_less_request_on_an_admitting_row_emits_no_declaration() {
    let h = TestHarness::with_config(
        vec![ConversationItem::user("q")],
        flagged_row_config("gpt-5.6-sol"),
    );

    let mut request = build_tool_less_request(&h).await;
    with_hosted_tools(&mut request);

    assert!(
        !request.search_admission.is_some_and(|a| a.admitted()),
        "the row admits, but this request declares no tool at all: {:?}",
        request.search_admission
    );
    let channel = declaration_channel(&request);
    assert!(
        !channel.contains("tool_search"),
        "so no declaration may move into the aux prefix: {channel}"
    );
    assert_eq!(
        channel,
        pre_item_channel(&request),
        "and the hosted entries themselves must not shift one byte"
    );

    let mut turn = build_turn_request(&h).await;
    with_hosted_tools(&mut turn);
    assert!(
        declaration_channel(&turn).contains("tool_search"),
        "anti-vacuity: the same actor on the same row admits a request that DOES declare a tool"
    );
}

/// The config that moves the row IS the message that carries its admission, so every
/// `update_sampling_config` caller gets the right answer with no second publication and no
/// ordering rule: a same-row refresh keeps the admission, and a config naming a declining row
/// takes it off again. Inside this actor the flag changes only with the config that carries it; the
/// live catalog row can still move without such a message (`side_call.rs:131-135`).
#[tokio::test]
async fn the_config_that_moves_the_row_carries_its_own_flag() {
    const ADMITTING_ROW: &str = "gpt-5.6-sol";
    const DECLINING_ROW: &str = "grok-4";
    let h = TestHarness::with_config(
        vec![ConversationItem::user("q")],
        flagged_row_config(ADMITTING_ROW),
    );
    let baseline = build_turn_request(&h).await;
    assert!(
        baseline.search_admission.is_some_and(|a| a.admitted()),
        "stage 0: the booted row admits"
    );

    // Same row, different non-row settings: the shape of every
    // `handle_model_metadata_update` / resume-refresh caller. Not a row change, so the
    // admission survives.
    let mut same_row = flagged_row_config(ADMITTING_ROW);
    same_row.context_window = NonZeroU64::new(200_000).expect("test window");
    h.handle.update_sampling_config(same_row);
    let request = build_turn_request(&h).await;
    assert_eq!(
        request.search_admission.map(|a| a.supports_search_tool),
        Some(true),
        "a config update that leaves the row in place must not clear the row's admission"
    );

    // A declining row, installed with no projection and no publication of any kind.
    h.handle.update_sampling_config(row_config(DECLINING_ROW));
    let request = build_turn_request(&h).await;
    assert_eq!(
        request.search_admission.map(|a| a.supports_search_tool),
        Some(false),
        "the flag now describes the row that is installed, not the one that was here before"
    );
    assert!(
        !request.search_admission.is_some_and(|a| a.admitted()),
        "and the next request rides the un-admitted route"
    );
}

/// Hazard (c): switching from an admitting row to a non-admitting one must take the declaration
/// off the channel AND leave the serialized channel byte-identical to the pre-item form.
/// The stage-1 assertion is what makes stage 2 non-vacuous: the same actor, one step
/// earlier, really was carrying the declaration.
#[tokio::test]
async fn switching_to_a_declining_row_takes_the_declaration_off_a_byte_identical_channel() {
    const ADMITTING_ROW: &str = "gpt-5.6-sol";
    const DECLINING_ROW: &str = "grok-4";
    let h = TestHarness::with_config(
        vec![ConversationItem::user("q")],
        flagged_row_config(ADMITTING_ROW),
    );
    let mut admitted = build_turn_request(&h).await;
    with_hosted_tools(&mut admitted);
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(&declaration_channel(&admitted))
            .expect("channel parses")
            .iter()
            .map(|e| e["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["tool_search", "web_search", "x_search"],
        "stage 1: the admitting row leads the hosted entries with the declaration and displaces \
         neither of them"
    );

    h.handle.update_sampling_config(row_config(DECLINING_ROW));

    let mut request = build_turn_request(&h).await;
    with_hosted_tools(&mut request);
    assert_eq!(
        request.search_admission.map(|a| a.admitted()),
        Some(false),
        "the declining row's own config says `false`, so the surface cannot open the gate alone"
    );
    let channel = declaration_channel(&request);
    assert!(
        !channel.contains("tool_search"),
        "the declaration must be gone from the channel: {channel}"
    );
    assert_eq!(
        channel,
        pre_item_channel(&request),
        "and the rest of the channel must not move one byte, hosted entries included"
    );
}

/// The other switch door: `project_switch_history` carries a route tuple built from the target
/// row, and it deliberately does NOT write the row flag (ruling §"O3, run 5" — a second writer
/// would be a second, independent answer to which row the session is on). So a projection handed
/// an admitting route must not be able to re-admit a session whose installed config declines:
/// if that write ever comes back, this reddens.
#[tokio::test]
async fn a_switch_projection_cannot_re_admit_a_row_the_installed_config_declines() {
    const ADMITTING_ROW: &str = "gpt-5.6-sol";
    const DECLINING_ROW: &str = "grok-4";
    let h = TestHarness::with_config(
        vec![ConversationItem::user("q")],
        flagged_row_config(ADMITTING_ROW),
    );
    assert!(
        declaration_channel(&build_turn_request(&h).await).contains("tool_search"),
        "stage 1: the admitting row is carrying the declaration"
    );

    h.handle.update_sampling_config(row_config(DECLINING_ROW));
    let route = TargetRoute::new(
        xai_grok_sampling_types::ApiBackend::Responses,
        Boundary::AzStrict,
        xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        },
    );
    h.handle
        .project_switch_history(DECLINING_ROW, None, &route)
        .await;

    let mut request = build_turn_request(&h).await;
    with_hosted_tools(&mut request);
    assert!(
        !request.search_admission.is_some_and(|a| a.admitted()),
        "the installed config is the only writer of the row flag, so an admitting route cannot \
         override it: {:?}",
        request.search_admission
    );
    assert_eq!(
        declaration_channel(&request),
        pre_item_channel(&request),
        "the channel of a declining row is the pre-item channel, byte for byte, hosted entries \
         included"
    );
}

/// Hazard (d): a row switch taken WHILE a turn is in flight. The shell gates its
/// switch-time projection on `!turn_in_flight` (`acp_session_impl/model_switch.rs:201`);
/// admission is not — it rides the config, so the switch moves the row and its flag
/// together mid-turn, and the previous row's flag has no separate life to leak from.
/// The in-flight turn capture is the anti-vacuity: this really is the racing shape.
#[tokio::test]
async fn a_row_switch_with_a_turn_in_flight_moves_the_admission_with_the_row() {
    const ADMITTING_ROW: &str = "gpt-5.6-sol";
    const DECLINING_ROW: &str = "grok-4";
    let h = TestHarness::with_config(
        vec![ConversationItem::user("q")],
        flagged_row_config(ADMITTING_ROW),
    );
    assert!(
        declaration_channel(&build_turn_request(&h).await).contains("tool_search"),
        "stage 1: the booted row admits"
    );

    h.handle.begin_turn_capture();
    h.handle.push_user_message(ConversationItem::user("go"));
    h.handle.update_sampling_config(row_config(DECLINING_ROW));

    let mut request = build_turn_request(&h).await;
    with_hosted_tools(&mut request);
    assert_eq!(
        request.search_admission.map(|a| a.supports_search_tool),
        Some(false),
        "the config that moved the row is the same message that moved its flag, so no admission \
         from {ADMITTING_ROW} can survive onto {DECLINING_ROW}: {:?}",
        request.search_admission
    );
    assert_eq!(
        declaration_channel(&request),
        pre_item_channel(&request),
        "so the in-flight switch sends exactly the pre-item channel, hosted entries included"
    );

    assert!(
        h.handle.take_turn_messages().await.is_some(),
        "anti-vacuity: a turn really was captured, so this is the in-flight shape"
    );
}

fn binding_fixture(
    model: &str,
    url: &str,
    backend: xai_grok_sampling_types::ApiBackend,
    key: &str,
) -> crate::RequestTransportBinding {
    let mut config = test_config();
    config.model = model.into();
    config.base_url = url.into();
    config.api_backend = backend;
    config
        .extra_headers
        .insert("x-test-private".into(), "header-sentinel".into());
    crate::RequestTransportBinding {
        config,
        credentials: crate::Credentials {
            api_key: Some(key.into()),
            auth_type: crate::AuthType::ApiKey,
            alpha_test_key: Some("alpha-sentinel".into()),
            client_version: Some("fixture-version".into()),
        },
    }
}

#[tokio::test]
async fn pair_install_and_capture_are_coherent() {
    use xai_grok_sampling_types::ApiBackend;
    let a = binding_fixture(
        "pair-a",
        "https://a.example/v1",
        ApiBackend::Responses,
        "key-a-sentinel",
    );
    let b = binding_fixture(
        "pair-b",
        "https://b.example/v1",
        ApiBackend::Messages,
        "key-b-sentinel",
    );
    let h = TestHarness::with_config(vec![], a.config.clone());
    h.handle.update_credentials(a.credentials.clone());
    let before = h.handle.capture_transport_binding().await.unwrap();
    assert_eq!(
        serde_json::to_value(&before.config).unwrap(),
        serde_json::to_value(&a.config).unwrap()
    );
    assert_eq!(before.credentials, a.credentials);
    let (tx, rx) = tokio::sync::oneshot::channel();
    *h.handle.pair_install_probe.lock().unwrap() = Some(tx);
    assert!(
        h.handle
            .install_transport_binding(b.clone())
            .await
            .is_some()
    );
    let observed = rx.await.unwrap();
    assert_eq!(
        (
            observed.config.model,
            observed.config.base_url,
            observed.config.api_backend,
            observed.credentials
        ),
        (
            b.config.model.clone(),
            b.config.base_url.clone(),
            b.config.api_backend.clone(),
            b.credentials.clone()
        ),
        "single pair publication must not expose B config with A credentials"
    );
    let after = h.handle.capture_transport_binding().await.unwrap();
    assert_eq!(
        serde_json::to_value(after.config).unwrap(),
        serde_json::to_value(b.config).unwrap()
    );
    assert_eq!(after.credentials, b.credentials);
}

#[test]
fn transport_binding_debug_redacts_secrets() {
    let binding = binding_fixture(
        "debug-model",
        "https://debug.example/v1",
        xai_grok_sampling_types::ApiBackend::Responses,
        "key-debug-sentinel",
    );
    let rendered = format!("{binding:?}");
    for sentinel in ["key-debug-sentinel", "alpha-sentinel", "header-sentinel"] {
        assert!(
            !rendered.contains(sentinel),
            "transport binding Debug must omit every credential/header value"
        );
    }
}

#[tokio::test]
async fn api_key_patch_checks_row_and_complete_credentials() {
    use xai_grok_sampling_types::ApiBackend;
    let a = binding_fixture(
        "patch-a",
        "https://patch.example/v1",
        ApiBackend::Responses,
        "a-key",
    );
    let h = TestHarness::with_config(vec![], a.config.clone());
    h.handle.update_credentials(a.credentials.clone());
    let installed = h.handle.capture_transport_binding().await.unwrap();
    for mismatch in 0..7 {
        let mut expected = installed.clone();
        match mismatch {
            0 => expected.config.model = "wrong".into(),
            1 => expected.config.base_url = "https://wrong.example/v1".into(),
            2 => expected.config.api_backend = ApiBackend::Messages,
            3 => expected.credentials.api_key = Some("wrong".into()),
            4 => expected.credentials.alpha_test_key = None,
            5 => expected.credentials.client_version = None,
            6 => expected.credentials.auth_type = crate::AuthType::SessionToken,
            _ => unreachable!(),
        }
        assert!(
            !h.handle
                .patch_api_key(expected, Some("new-key".into()))
                .await
                .unwrap(),
            "key patch must refuse each expected row/complete credential mismatch"
        );
        assert_eq!(
            h.handle
                .capture_transport_binding()
                .await
                .unwrap()
                .credentials,
            installed.credentials
        );
    }
    assert!(
        h.handle
            .patch_api_key(installed.clone(), Some("new-key".into()))
            .await
            .unwrap()
    );
    let changed = h.handle.capture_transport_binding().await.unwrap();
    let mut expected = installed.credentials.clone();
    expected.api_key = Some("new-key".into());
    assert_eq!(changed.credentials, expected);
    assert!(h.handle.patch_api_key(changed, None).await.unwrap());
    assert_eq!(
        h.handle
            .capture_transport_binding()
            .await
            .unwrap()
            .credentials
            .api_key,
        None
    );
    h.handle.install_transport_binding(a.clone()).await.unwrap();
    let b = binding_fixture(
        "patch-b",
        "https://b.example/v1",
        ApiBackend::Messages,
        "b-key",
    );
    h.handle.install_transport_binding(b).await.unwrap();
    h.handle.install_transport_binding(a).await.unwrap();
    assert!(
        h.handle
            .patch_api_key(installed, Some("equal-a-valid".into()))
            .await
            .unwrap(),
        "equal-value A to B to A requires no epoch"
    );
}

#[tokio::test]
async fn config_field_patch_preserves_current_pair() {
    use xai_grok_sampling_types::ApiBackend;
    let a = binding_fixture(
        "config-a",
        "https://a.example/v1",
        ApiBackend::Responses,
        "a-key",
    );
    let h = TestHarness::with_config(vec![], a.config.clone());
    h.handle.update_credentials(a.credentials.clone());
    let b = binding_fixture(
        "config-b",
        "https://b.example/v1",
        ApiBackend::Messages,
        "b-key",
    );
    h.handle.install_transport_binding(b.clone()).await.unwrap();
    assert!(
        !h.handle
            .patch_sampling_fields(
                a,
                crate::SamplingFieldPatch {
                    max_completion_tokens: Some(Some(42)),
                    ..Default::default()
                }
            )
            .await
            .unwrap(),
        "config patch must refuse stale source row"
    );
    let mut expected = h.handle.capture_transport_binding().await.unwrap();
    expected.config.temperature = Some(0.1);
    let mut current = b.clone();
    current.config.temperature = Some(0.9);
    current
        .config
        .extra_headers
        .insert("preserved".into(), "new-value".into());
    h.handle
        .install_transport_binding(current.clone())
        .await
        .unwrap();
    assert!(
        h.handle
            .patch_sampling_fields(
                expected,
                crate::SamplingFieldPatch {
                    max_completion_tokens: Some(Some(42)),
                    ..Default::default()
                }
            )
            .await
            .unwrap()
    );
    let after = h.handle.capture_transport_binding().await.unwrap();
    assert_eq!(after.config.max_completion_tokens, Some(42));
    assert_eq!(
        after.config.temperature,
        Some(0.9),
        "field patch must preserve unrelated current config fields"
    );
    assert_eq!(after.config.extra_headers, current.config.extra_headers);
    assert_eq!(after.credentials, current.credentials);
}

#[tokio::test]
async fn pair_capture_after_snapshot_restore_preserves_both_halves() {
    use xai_grok_sampling_types::ApiBackend;
    let a = binding_fixture(
        "restore-a",
        "https://restore-a.example/v1",
        ApiBackend::Responses,
        "restore-a-key",
    );
    let b = binding_fixture(
        "restore-b",
        "https://restore-b.example/v1",
        ApiBackend::Messages,
        "restore-b-key",
    );
    let h = TestHarness::new();
    h.handle.install_transport_binding(a.clone()).await.unwrap();
    let snapshot = h.handle.snapshot().await.unwrap();
    h.handle.install_transport_binding(b).await.unwrap();
    h.handle.restore_snapshot(snapshot);
    let restored = h.handle.capture_transport_binding().await.unwrap();
    assert_eq!(
        serde_json::to_value(&restored.config).unwrap(),
        serde_json::to_value(&a.config).unwrap()
    );
    assert_eq!(restored.credentials, a.credentials);
}

fn bound_build_rows() -> (
    crate::RequestTransportBinding,
    crate::RequestTransportBinding,
) {
    use xai_grok_sampling_types::ApiBackend;
    let mut a = binding_fixture(
        "bound-a",
        "https://bound-a.example/v1",
        ApiBackend::Messages,
        "bound-api-key-a",
    );
    a.config.supports_search_tool = true;
    a.config.temperature = Some(0.25);
    a.config.top_p = Some(0.75);
    a.config.max_completion_tokens = Some(4096);
    a.config.cache_ttl = Some("1h".into());
    let mut b = binding_fixture(
        "bound-b",
        "https://bound-b.example/v2",
        ApiBackend::Responses,
        "bound-api-key-b",
    );
    b.config.temperature = Some(0.5);
    b.config.max_completion_tokens = Some(8192);
    b.config.context_window = NonZeroU64::new(256_000).unwrap();
    b.config
        .extra_headers
        .insert("x-test-private".into(), "header-b".into());
    b.credentials.alpha_test_key = Some("alpha-b".into());
    b.credentials.client_version = Some("client-b".into());
    (a, b)
}

fn bound_build_items() -> Vec<ConversationItem> {
    let ConversationItem::User(mut user) = ConversationItem::user("bind this image") else {
        unreachable!();
    };
    user.add_image(concat!(
        "data:image/png;base64,",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    ));
    vec![
        ConversationItem::system("bound system"),
        ConversationItem::User(user),
    ]
}

fn bound_build_specs() -> Vec<xai_grok_sampling_types::ToolSpec> {
    let mut tools = one_tool("zebra_builtin");
    tools[0].parameters = serde_json::json!({
        "type": "object",
        "properties": {"path": {"type": "string"}},
        "required": ["path"],
        "additionalProperties": false
    });
    tools.extend(one_tool("alpha_builtin"));
    tools[1].exposure = xai_grok_sampling_types::ToolExposure::Deferred;
    tools
}

fn assert_bound_request_matches_legacy(
    actual: &xai_grok_sampling_types::ConversationRequest,
    expected: &xai_grok_sampling_types::ConversationRequest,
) {
    // ConversationRequest has no PartialEq/Serialize; its derived Debug includes every field.
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    assert_eq!(
        serde_json::to_vec(&serialize_via_public_api(actual)).unwrap(),
        serde_json::to_vec(&serialize_via_public_api(expected)).unwrap(),
    );
    assert_eq!(declaration_channel(actual), declaration_channel(expected));
}

#[tokio::test]
async fn bound_build_captures_request_and_transport_atomically() {
    let (a, b) = bound_build_rows();
    let tools = bound_build_specs();
    let h = TestHarness::with_config(bound_build_items(), a.config.clone());
    h.handle.install_transport_binding(a.clone()).await.unwrap();
    let legacy_a = TestHarness::with_config(bound_build_items(), a.config.clone());
    legacy_a
        .handle
        .install_transport_binding(a.clone())
        .await
        .unwrap();
    let expected_a = legacy_a
        .handle
        .build_request(
            tools.clone(),
            None,
            false,
            None,
            "bound-conv".into(),
            "bound-req".into(),
        )
        .await
        .unwrap();

    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    *h.handle.bound_build_probe.lock().unwrap() = Some((reached_tx, resume_rx));
    let mut build = Box::pin(h.handle.build_request_with_binding(
        u8_with_entry(crate::NativeToolCandidates::builtins_only(tools.clone())),
        None,
        false,
        None,
        "bound-conv".into(),
        "bound-req".into(),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            reached = reached_rx => reached.expect("bound build reached its reply barrier"),
            _ = &mut build => panic!("bound build bypassed its test-owned reply barrier"),
        }
    })
    .await
    .expect("bound build reply barrier timed out");
    h.handle.install_transport_binding(b.clone()).await.unwrap();
    resume_tx.send(()).unwrap();
    let (request, binding) = tokio::time::timeout(Duration::from_secs(5), build)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            format!("{request:?}"),
            serde_json::to_value(&binding.config).unwrap(),
            binding.credentials
        ),
        (
            format!("{expected_a:?}"),
            serde_json::to_value(&a.config).unwrap(),
            a.credentials.clone()
        ),
        "bound request and transport must remain A across installation of B"
    );
    assert_bound_request_matches_legacy(&request, &expected_a);

    let legacy_b = TestHarness::with_config(bound_build_items(), b.config.clone());
    legacy_b
        .handle
        .install_transport_binding(b.clone())
        .await
        .unwrap();
    let expected_b = legacy_b
        .handle
        .build_request(
            tools.clone(),
            None,
            false,
            None,
            "bound-conv".into(),
            "bound-req".into(),
        )
        .await
        .unwrap();
    let (next, next_binding) = h
        .handle
        .build_request_with_binding(
            u8_with_entry(crate::NativeToolCandidates::builtins_only(tools)),
            None,
            false,
            None,
            "bound-conv".into(),
            "bound-req".into(),
        )
        .await
        .unwrap();
    assert_bound_request_matches_legacy(&next, &expected_b);
    assert_eq!(
        (
            serde_json::to_value(&next_binding.config).unwrap(),
            next_binding.credentials
        ),
        (
            serde_json::to_value(&b.config).unwrap(),
            b.credentials.clone()
        ),
    );
    let installed = h.handle.capture_transport_binding().await.unwrap();
    assert_eq!(
        (
            serde_json::to_value(&installed.config).unwrap(),
            installed.credentials
        ),
        (serde_json::to_value(&b.config).unwrap(), b.credentials),
        "a bound build must not reinstall its older source"
    );
}

#[tokio::test]
async fn bound_build_preserves_legacy_bytes_and_builder_effects() {
    let (a, b) = bound_build_rows();
    for row in [a, b] {
        for tools in [Vec::new(), bound_build_specs()] {
            for persist_memory_reminder in [false, true] {
                let mut h = TestHarness::with_config(bound_build_items(), row.config.clone());
                let mut legacy = TestHarness::with_config(bound_build_items(), row.config.clone());
                let pending = ConversationItem::assistant_tool_calls(vec![
                    xai_grok_sampling_types::ToolCall {
                        namespace: None,
                        id: "bound-dangling".into(),
                        name: "zebra_builtin".into(),
                        arguments: "{}".into(),
                    },
                ]);
                for actor in [&mut h, &mut legacy] {
                    actor
                        .handle
                        .install_transport_binding(row.clone())
                        .await
                        .unwrap();
                    actor.handle.push_assistant_response(pending.clone());
                    let before = actor.handle.get_conversation().await;
                    assert!(
                        !before
                            .iter()
                            .any(|item| matches!(item, ConversationItem::ToolResult(_)))
                    );
                    assert!(actor.handle.check_auto_compact_needed(85).await.is_none());
                    actor.drain_events();
                    actor.drain_persistence();
                }
                let reminder = Some("<memory-context>\nbound memory\n</memory-context>".into());
                let candidates = crate::NativeToolCandidates::builtins_only(tools.clone());
                assert!(candidates.mcp_membership.is_empty());
                let (request, binding) = h
                    .handle
                    .build_request_with_binding(
                        u8_with_entry(candidates),
                        reminder.clone(),
                        persist_memory_reminder,
                        None,
                        "bound-conv".into(),
                        "bound-req".into(),
                    )
                    .await
                    .unwrap();
                let expected = legacy
                    .handle
                    .build_request(
                        tools.clone(),
                        reminder,
                        persist_memory_reminder,
                        None,
                        "bound-conv".into(),
                        "bound-req".into(),
                    )
                    .await
                    .unwrap();
                let history = h.handle.get_conversation().await;
                let legacy_history = legacy.handle.get_conversation().await;
                let events = h.drain_events();
                let legacy_events = legacy.drain_events();
                let image_budget_events: Vec<_> = events
                    .iter()
                    .filter(|event| matches!(event, ChatStateEvent::ImageBudget { .. }))
                    .collect();
                assert_eq!(
                    image_budget_events.len(),
                    1,
                    "bound builder must emit ImageBudget exactly once"
                );
                assert!(matches!(
                    image_budget_events[0],
                    ChatStateEvent::ImageBudget {
                        inline_images: 1,
                        needs_image_compaction: false,
                        evicted: 0,
                        ..
                    }
                ));
                assert_eq!(format!("{events:?}"), format!("{legacy_events:?}"));
                assert_bound_request_matches_legacy(&request, &expected);
                assert_eq!(
                    serde_json::to_value(&request.tools).unwrap(),
                    serde_json::to_value(&tools).unwrap()
                );
                assert_eq!(
                    (
                        serde_json::to_value(&binding.config).unwrap(),
                        binding.credentials
                    ),
                    (
                        serde_json::to_value(&row.config).unwrap(),
                        row.credentials.clone()
                    ),
                );
                assert_eq!(
                    serde_json::to_value(&history).unwrap(),
                    serde_json::to_value(&legacy_history).unwrap()
                );
                assert!(history.iter().any(|item| matches!(item,
                    ConversationItem::ToolResult(result) if result.tool_call_id == "bound-dangling"
                )));
                assert_eq!(
                    history[0].text_content().contains("bound memory"),
                    persist_memory_reminder
                );
                assert!(history.iter().any(|item| matches!(item, ConversationItem::User(user)
                    if user.content.iter().any(|part| matches!(part, xai_grok_sampling_types::ContentPart::Image { .. }))
                )));
                assert_eq!(
                    format!("{:?}", h.drain_persistence()),
                    format!("{:?}", legacy.drain_persistence())
                );
            }
        }
    }
}

#[tokio::test]
async fn bound_build_closed_actor_returns_none() {
    let closed = crate::ChatStateHandle::noop();
    assert!(
        closed
            .build_request_with_binding(
                u8_with_entry(crate::NativeToolCandidates::builtins_only(
                    bound_build_specs()
                )),
                None,
                false,
                None,
                "closed-conv".into(),
                "closed-req".into(),
            )
            .await
            .is_none()
    );

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let handle = crate::ChatStateHandle::new(cmd_tx);
    let mut build = Box::pin(handle.build_request_with_binding(
        u8_with_entry(crate::NativeToolCandidates::builtins_only(Vec::new())),
        None,
        false,
        None,
        "closed-conv".into(),
        "closed-req".into(),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            command = cmd_rx.recv() => {
                assert!(matches!(&command, Some(crate::commands::ChatStateCommand::BuildConversationRequestWithBinding { .. })));
                drop(command);
            }
            _ = &mut build => panic!("bound build must wait for the actor's reply"),
        }
    }).await.expect("bound command was not queued");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), build)
            .await
            .unwrap()
            .is_none()
    );
}

fn bound_candidate_specs() -> (
    Vec<xai_grok_sampling_types::ToolSpec>,
    Vec<xai_grok_sampling_types::ToolSpec>,
) {
    use xai_grok_sampling_types::{ToolExposure, ToolSpec};

    let mut builtins = bound_build_specs();
    builtins[0].description = Some("Prepared immediate builtin".into());
    builtins[1].description = None;
    builtins[1].parameters = serde_json::json!({
        "type": "object",
        "properties": {"enabled": {"type": "boolean", "default": true}},
        "required": [],
        "additionalProperties": false,
    });
    let mcp = vec![
        ToolSpec {
            name: "alpha__lookup".into(),
            description: Some("Prepared MCP lookup".into()),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": false,
            }),
            exposure: ToolExposure::Immediate,

            namespace: None,
        },
        ToolSpec {
            name: "zeta__fetch".into(),
            description: Some("Prepared MCP fetch".into()),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"url": {"type": "string"}, "limit": {"type": "integer"}},
                "required": ["url"],
                "additionalProperties": false,
            }),
            exposure: ToolExposure::Immediate,

            namespace: None,
        },
    ];
    (builtins, mcp)
}

fn bound_candidate_rows() -> Vec<crate::RequestTransportBinding> {
    use xai_grok_sampling_types::ApiBackend;

    let (messages, other) = bound_build_rows();
    [
        (ApiBackend::Messages, true),
        (ApiBackend::Messages, false),
        (ApiBackend::Responses, true),
        (ApiBackend::Responses, false),
        (ApiBackend::ChatCompletions, true),
        (ApiBackend::ChatCompletions, false),
    ]
    .into_iter()
    .map(|(api_backend, supports_search_tool)| {
        let mut row = if api_backend == ApiBackend::Messages {
            messages.clone()
        } else {
            other.clone()
        };
        row.config.api_backend = api_backend;
        row.config.supports_search_tool = supports_search_tool;
        row
    })
    .collect()
}

fn bound_candidate_payload(
    builtins: &[xai_grok_sampling_types::ToolSpec],
    mcp: &[xai_grok_sampling_types::ToolSpec],
) -> crate::NativeToolCandidates {
    let mut specs = builtins.to_vec();
    specs.extend_from_slice(mcp);
    crate::NativeToolCandidates::with_mcp_membership(
        specs,
        mcp.iter().map(|tool| tool.name.clone()).collect(),
    )
}

fn bound_candidate_body(
    request: &xai_grok_sampling_types::ConversationRequest,
    backend: &xai_grok_sampling_types::ApiBackend,
) -> serde_json::Value {
    use xai_grok_sampling_types::{ApiBackend, ChatCompletionRequest};

    match backend {
        ApiBackend::Messages => serde_json::to_value(
            xai_grok_sampling_types::conversation::build_messages_request(request),
        )
        .unwrap(),
        ApiBackend::Responses => serialize_via_public_api(request),
        ApiBackend::ChatCompletions => {
            serde_json::to_value(ChatCompletionRequest::from(request.clone())).unwrap()
        }
        ApiBackend::GenerateContent => serde_json::to_value(
            xai_grok_sampling_types::conversation::build_generate_content_request(request),
        )
        .unwrap(),
        ApiBackend::Interactions => serde_json::to_value(
            xai_grok_sampling_types::conversation::build_interactions_request(request),
        )
        .unwrap(),
    }
}

#[test]
fn bound_candidate_body_supports_gemini_without_search() {
    use xai_grok_sampling_types::{ApiBackend, ConversationItem, ConversationRequest};
    let request = ConversationRequest::from_items(vec![ConversationItem::user("hello")])
        .with_model("gemini-3.8-flash");
    let body = bound_candidate_body(&request, &ApiBackend::GenerateContent);
    assert_eq!(body["contents"], serde_json::json!([
        {"role": "user", "parts": [{"text": "hello"}]}
    ]));
    assert!(body.get("tools").is_none());
}

#[tokio::test]
async fn bound_build_selects_candidates_on_captured_row() {
    use xai_grok_sampling_types::{ApiBackend, SearchAdmission, ToolExposure};

    let (messages, other) = bound_build_rows();
    let (builtins, mcp) = bound_candidate_specs();
    for preparation in [messages, other] {
        for current in bound_candidate_rows() {
            let h = TestHarness::with_config(bound_build_items(), preparation.config.clone());
            h.handle
                .install_transport_binding(preparation.clone())
                .await
                .unwrap();
            let candidates = bound_candidate_payload(&builtins, &mcp);
            h.handle
                .install_transport_binding(current.clone())
                .await
                .unwrap();
            let mut selected = builtins.clone();
            if current.config.api_backend == ApiBackend::Messages
                && current.config.supports_search_tool
            {
                selected.extend(mcp.iter().cloned().map(|mut tool| {
                    tool.exposure = ToolExposure::Deferred;
                    tool
                }));
            }
            let (request, binding) = h
                .handle
                .build_request_with_binding(
                    u8_with_entry(candidates),
                    None,
                    false,
                    None,
                    "candidate-conv".into(),
                    "candidate-req".into(),
                )
                .await
                .unwrap();
            assert_eq!(
                (
                    serde_json::to_value(&request.tools).unwrap(),
                    request.search_admission,
                    serde_json::to_value(&binding.config).unwrap(),
                    binding.credentials,
                ),
                (
                    serde_json::to_value(&selected).unwrap(),
                    Some(SearchAdmission {
                        supports_search_tool: current.config.supports_search_tool,
                        has_searchable_tools: true,
                    }),
                    serde_json::to_value(&current.config).unwrap(),
                    current.credentials.clone(),
                ),
                "captured build row owns candidate selection and transport: preparation={:?}, current={:?}",
                preparation.config.api_backend,
                current.config.api_backend,
            );
            let legacy = TestHarness::with_config(bound_build_items(), current.config.clone());
            legacy
                .handle
                .install_transport_binding(current.clone())
                .await
                .unwrap();
            let expected = legacy
                .handle
                .build_request(
                    selected,
                    None,
                    false,
                    None,
                    "candidate-conv".into(),
                    "candidate-req".into(),
                )
                .await
                .unwrap();
            assert_bound_request_matches_legacy(&request, &expected);
            assert_eq!(
                bound_candidate_body(&request, &current.config.api_backend),
                bound_candidate_body(&expected, &current.config.api_backend),
                "selected request body must use the current row and preserve prepared builtins",
            );
        }
    }
}

#[tokio::test]
async fn bound_build_keeps_legacy_builtin_admission_and_single_builder() {
    use xai_grok_sampling_types::{ApiBackend, SearchAdmission};

    let (builtins, mcp) = bound_candidate_specs();
    for row in bound_candidate_rows().into_iter().filter(|row| {
        row.config.api_backend != ApiBackend::Messages && row.config.supports_search_tool
    }) {
        let h = TestHarness::with_config(bound_build_items(), row.config.clone());
        h.handle
            .install_transport_binding(row.clone())
            .await
            .unwrap();
        let (request, binding) = h
            .handle
            .build_request_with_binding(
                u8_with_entry(bound_candidate_payload(&[], &mcp)),
                None,
                false,
                None,
                "candidate-conv".into(),
                "candidate-req".into(),
            )
            .await
            .unwrap();
        assert_eq!(
            request.search_admission,
            Some(SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: false,
            }),
            "admission must use the actual selected tool surface, not the nonempty candidates",
        );
        assert!(request.tools.is_empty());
        assert_eq!(
            (
                serde_json::to_value(&binding.config).unwrap(),
                binding.credentials,
            ),
            (
                serde_json::to_value(&row.config).unwrap(),
                row.credentials.clone(),
            ),
        );
    }

    for row in bound_candidate_rows() {
        for tools in [Vec::new(), builtins.clone()] {
            let mut h = TestHarness::with_config(bound_build_items(), row.config.clone());
            let mut legacy = TestHarness::with_config(bound_build_items(), row.config.clone());
            for actor in [&mut h, &mut legacy] {
                actor
                    .handle
                    .install_transport_binding(row.clone())
                    .await
                    .unwrap();
                actor.drain_events();
                actor.drain_persistence();
            }
            let (request, binding) = h
                .handle
                .build_request_with_binding(
                    u8_with_entry(crate::NativeToolCandidates::builtins_only(tools.clone())),
                    None,
                    false,
                    None,
                    "candidate-conv".into(),
                    "candidate-req".into(),
                )
                .await
                .unwrap();
            let expected = legacy
                .handle
                .build_request(
                    tools.clone(),
                    None,
                    false,
                    None,
                    "candidate-conv".into(),
                    "candidate-req".into(),
                )
                .await
                .unwrap();
            assert_eq!(
                request.search_admission,
                Some(SearchAdmission {
                    supports_search_tool: row.config.supports_search_tool,
                    has_searchable_tools: !tools.is_empty(),
                }),
                "builtin admission must remain the isolated legacy baseline",
            );
            assert_bound_request_matches_legacy(&request, &expected);
            assert_eq!(
                bound_candidate_body(&request, &row.config.api_backend),
                bound_candidate_body(&expected, &row.config.api_backend),
            );
            assert_eq!(
                (
                    serde_json::to_value(&binding.config).unwrap(),
                    binding.credentials,
                ),
                (
                    serde_json::to_value(&row.config).unwrap(),
                    row.credentials.clone(),
                ),
            );
            let events = h.drain_events();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, ChatStateEvent::ImageBudget { .. }))
                    .count(),
                1,
                "candidate build must invoke the image-budget builder exactly once",
            );
            assert_eq!(
                format!("{events:?}"),
                format!("{:?}", legacy.drain_events())
            );
            assert_eq!(
                format!("{:?}", h.drain_persistence()),
                format!("{:?}", legacy.drain_persistence()),
            );
        }
    }
}

#[tokio::test]
async fn persisted_versioned_native_record() {
    let mut h = TestHarness::new();
    let raw = serde_json::json!({
        "type":"server_tool_use","id":"srvtoolu_actor_native","name":"tool_search_tool_regex",
        "input":{"query":"account"}
    });
    let item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw).unwrap();
    let output = ConversationItem::Discovery { item };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = h
        .handle
        .begin_native_capture("mock".into(), "actor-request".into(), 1)
        .await
        .unwrap();
    let captured = NativeAttemptEvidence {
        attempt: 1, admitted: true, response_started: true,
        provider_response_id: Some(serde_json::json!("msg_actor_native")), source_stop_reason: Some("end_turn".into()),
        stream_complete: true, status: NativeResponseStatus::Accepted,
        blocks: vec![NativeCapturedBlock {
            wire_index: 0, arrival_ordinal: 0, raw: serde_json::json!({
                "type":"server_tool_use","id":"srvtoolu_actor_native","name":"tool_search_tool_regex","input":{"query":"account"}
            }).to_string(), partial_json: None, state: NativeBlockState::ClosedFaithful,
        }],
        usage: std::collections::BTreeMap::from([("input_tokens".into(), serde_json::json!(10)), ("output_tokens".into(), serde_json::json!(0))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1), http_dispatches: 1, observed_bytes: 100, failed_block: None,
        view_roles: vec![Some((0, "Discovery".into()))],
        view_digests: vec![crate::persistence::native::history_boundary(std::slice::from_ref(&output)).unwrap().digest],
    };
    h.handle
        .append_native_evidence(
            "actor-request".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(captured)),
        )
        .await
        .unwrap();
    h.handle.push_model_output(output);
    h.handle.get_conversation().await;
    let records: Vec<serde_json::Value> = h
        .drain_persistence()
        .into_iter()
        .filter_map(|record| match record {
            PersistenceRecord::Message(item) => Some(serde_json::to_value(item).unwrap()),
            PersistenceRecord::NativeGeneration(checkpoint) => {
                Some(serde_json::from_slice(&checkpoint.bytes).unwrap())
            }
            _ => None,
        })
        .collect();
    let native = records
        .iter()
        .find(|record| record.get("schema_version").is_some());
    assert!(
        native.is_some(),
        "W00: serialized actor commit must retain the versioned native record"
    );
    assert_eq!(native.unwrap()["schema_version"], 1);
    let stored = h
        .handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(stored.source.responses.len(), 1);
    assert_eq!(
        stored.source.producing_bindings[0].origin["status"],
        "Unknown"
    );
    assert!(stored.source.producing_bindings[0].generation.is_none());
    assert_eq!(stored.ledger.usage.len(), 1);
    assert_eq!(stored.ledger.usage[0].observed["output_tokens"], 0);
}

fn known_origin(backend: &str) -> serde_json::Value {
    serde_json::json!({
        "status": "Known",
        "version": 1,
        "backend": backend,
        "model": "test-model",
        "endpoint_path": "/v1/messages",
    })
}

#[tokio::test]
async fn known_producing_origin_is_retained_on_readback() {
    let mut h = TestHarness::new();
    let raw = serde_json::json!({
        "type":"server_tool_use","id":"srvtoolu_known_origin","name":"tool_search_tool_regex",
        "input":{"query":"account"}
    });
    let item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap();
    let output = ConversationItem::Discovery { item };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = h
        .handle
        .begin_native_capture("mock".into(), "known-origin".into(), 1)
        .await
        .unwrap();
    let ordinal = lease.ordinal();
    let forged = serde_json::json!({"status":"Known","version":1,"backend":"messages"});
    assert!(
        h.handle
            .admit_producing_origin("known-origin".into(), lease.clone(), forged)
            .await
            .is_err(),
        "an incomplete origin is refused"
    );
    h.handle
        .admit_producing_origin("known-origin".into(), lease.clone(), known_origin("messages"))
        .await
        .unwrap();
    assert!(matches!(
        h.handle
            .admit_producing_origin("known-origin".into(), lease.clone(), known_origin("other"))
            .await,
        Err(NativeUnavailable::ConflictingObservation)
    ));
    let captured = NativeAttemptEvidence {
        attempt: 1, admitted: true, response_started: true,
        provider_response_id: Some(serde_json::json!("msg_known_origin")), source_stop_reason: Some("end_turn".into()),
        stream_complete: true, status: NativeResponseStatus::Accepted,
        blocks: vec![NativeCapturedBlock {
            wire_index: 0, arrival_ordinal: 0, raw: raw.to_string(), partial_json: None, state: NativeBlockState::ClosedFaithful,
        }],
        usage: std::collections::BTreeMap::from([("input_tokens".into(), serde_json::json!(10)), ("output_tokens".into(), serde_json::json!(0))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1), http_dispatches: 1, observed_bytes: 100, failed_block: None,
        view_roles: vec![Some((0, "Discovery".into()))],
        view_digests: vec![crate::persistence::native::history_boundary(std::slice::from_ref(&output)).unwrap().digest],
    };
    h.handle
        .append_native_evidence(
            "known-origin".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(captured)),
        )
        .await
        .unwrap();
    h.handle.push_model_output(output);
    h.handle.get_conversation().await;
    let stored = h.handle.read_native_history().await.unwrap().checkpoint.unwrap();
    let binding = &stored.source.producing_bindings[0];
    assert_eq!(binding.origin["status"], "Known");
    assert_eq!(binding.origin["backend"], "messages");
    assert_eq!(binding.origin["version"], 1);
    assert_eq!(binding.generation, Some(ordinal));
}

#[tokio::test]
async fn approved_receipt_is_retained_on_readback() {
    let h = TestHarness::new();
    let raw = serde_json::json!({
        "type":"server_tool_use","id":"srvtoolu_receipt","name":"tool_search_tool_regex",
        "input":{"query":"account"}
    });
    let item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap();
    let output = ConversationItem::Discovery { item };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = h
        .handle
        .begin_native_capture("mock".into(), "receipt-ingress".into(), 1)
        .await
        .unwrap();
    assert!(
        h.handle
            .admit_qualification_receipt("receipt-ingress".into(), lease.clone(), "positive".into())
            .await
            .is_err(),
        "a nonempty id is not approval"
    );
    h.handle
        .admit_qualification_receipt(
            "receipt-ingress".into(),
            lease.clone(),
            "offline-approved".into(),
        )
        .await
        .unwrap();
    assert!(matches!(
        h.handle
            .admit_qualification_receipt(
                "receipt-ingress".into(),
                lease.clone(),
                "offline-approved".into(),
            )
            .await,
        Err(NativeUnavailable::ConflictingObservation)
    ));
    let captured = NativeAttemptEvidence {
        attempt: 1, admitted: true, response_started: true,
        provider_response_id: Some(serde_json::json!("msg_receipt")), source_stop_reason: Some("end_turn".into()),
        stream_complete: true, status: NativeResponseStatus::Accepted,
        blocks: vec![NativeCapturedBlock {
            wire_index: 0, arrival_ordinal: 0, raw: raw.to_string(), partial_json: None, state: NativeBlockState::ClosedFaithful,
        }],
        usage: std::collections::BTreeMap::from([("input_tokens".into(), serde_json::json!(10))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1), http_dispatches: 1, observed_bytes: 100, failed_block: None,
        view_roles: vec![Some((0, "Discovery".into()))],
        view_digests: vec![crate::persistence::native::history_boundary(std::slice::from_ref(&output)).unwrap().digest],
    };
    h.handle
        .append_native_evidence(
            "receipt-ingress".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(captured)),
        )
        .await
        .unwrap();
    h.handle.push_model_output(output);
    h.handle.get_conversation().await;
    let stored = h.handle.read_native_history().await.unwrap().checkpoint.unwrap();
    assert_eq!(
        stored.source.producing_bindings[0].receipt.as_deref(),
        Some("offline-approved")
    );
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Unknown");
}

fn keep_route() -> (
    xai_grok_sampling_types::conversation::projection::TargetRoute,
    xai_grok_sampling_types::conversation::projection::NativeReplayDomain,
) {
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, NativeReplayDialect, NativeReplayDomain, TargetRoute,
    };
    use xai_grok_sampling_types::{ApiBackend, SearchAdmission};
    let admission = SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    };
    let route = TargetRoute::new(ApiBackend::Messages, Boundary::Vertex, admission);
    let domain = NativeReplayDomain {
        backend: ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: "vertex-row".into(),
        row: "vertex-row".into(),
        provider: "offline".into(),
        deployment: "local".into(),
        deployment_revision: "1".into(),
        endpoint: "http://127.0.0.1/v1/messages".into(),
        principal: "offline".into(),
    };
    (route, domain)
}

async fn capture_completed_group(h: &TestHarness, request: &str, admit: bool) -> std::sync::Arc<crate::persistence::native::NativeCheckpoint> {
    capture_completed_group_on(&h.handle, request, admit).await
}

async fn capture_completed_group_on(handle: &crate::handle::ChatStateHandle, request: &str, admit: bool) -> std::sync::Arc<crate::persistence::native::NativeCheckpoint> {
    let call = serde_json::json!({
        "type":"server_tool_use","id":"srvtoolu_keep","name":"tool_search_tool_regex",
        "input":{"query":"account"}
    });
    let result = serde_json::json!({
        "type":"tool_search_tool_result","tool_use_id":"srvtoolu_keep",
        "content":{"type":"tool_search_tool_search_result","tool_references":[]}
    });
    let call_item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(call.clone()).unwrap();
    let result_item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(result.clone()).unwrap();
    let call_output = ConversationItem::Discovery { item: call_item };
    let result_output = ConversationItem::Discovery { item: result_item };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = handle.begin_native_capture("mock".into(), request.into(), 1).await.unwrap();
    if admit {
        handle
            .admit_producing_origin(request.into(), lease.clone(), known_origin("messages"))
            .await
            .unwrap();
        handle
            .admit_qualification_receipt(request.into(), lease.clone(), "offline-approved".into())
            .await
            .unwrap();
    }
    let captured = NativeAttemptEvidence {
        attempt: 1, admitted: true, response_started: true,
        provider_response_id: Some(serde_json::json!("msg_keep")), source_stop_reason: Some("end_turn".into()),
        stream_complete: true, status: NativeResponseStatus::Accepted,
        blocks: vec![
            NativeCapturedBlock { wire_index: 0, arrival_ordinal: 0, raw: call.to_string(), partial_json: None, state: NativeBlockState::ClosedFaithful },
            NativeCapturedBlock { wire_index: 1, arrival_ordinal: 1, raw: result.to_string(), partial_json: None, state: NativeBlockState::ClosedFaithful },
        ],
        usage: std::collections::BTreeMap::from([("input_tokens".into(), serde_json::json!(10))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1), http_dispatches: 1, observed_bytes: 180, failed_block: None,
        view_roles: vec![Some((0, "Discovery".into())), Some((1, "Discovery".into()))],
        view_digests: vec![
            crate::persistence::native::history_boundary(std::slice::from_ref(&call_output)).unwrap().digest,
            crate::persistence::native::history_boundary(std::slice::from_ref(&result_output)).unwrap().digest,
        ],
    };
    handle.append_native_evidence(request.into(), lease, NativeEvidenceEvent::Attempt(std::sync::Arc::new(captured))).await.unwrap();
    handle.push_model_output(call_output);
    handle.push_model_output(result_output);
    handle.get_conversation().await;
    handle.read_native_history().await.unwrap().checkpoint.unwrap()
}

// add35/add36/add37 (rulings on #36 blocker 2) supersede fc38548c for live
// Selected Messages: an admitted, Completed Messages group Keeps through the
// request-local live qualification (receipt id NATIVE_LIVE_MESSAGES_RECEIPT_ID)
// even with an Unknown origin or no catalog receipt. The catalog arm still
// needs a Known origin and "offline-approved"; the receipt id tells the arms
// apart. Nothing is written onto producing_bindings.
// The admit=false leg is a live same-session capture replayed from the
// in-memory checkpoint (add37), the same class as a1/c26.
#[tokio::test]
async fn admitted_completed_group_keeps_on_replay() {
    use xai_grok_sampling_types::conversation::projection::{
        NativeHistoryAction, NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let admitted = capture_completed_group(&TestHarness::new(), "keep-admitted", true).await;
    let actions = admitted.qualified_group_actions(&request, &route, &domain).unwrap();
    assert!(
        actions.contains(&NativeHistoryAction::Keep),
        "an admitted completed group keeps, actions={actions:?}"
    );
    assert_eq!(admitted.source.producing_bindings[0].origin["status"], "Known");
    assert_eq!(
        admitted.source.producing_bindings[0].receipt.as_deref(),
        Some("offline-approved")
    );
    assert_eq!(
        a1_live_receipt_id(&admitted, &route, &domain).as_deref(),
        Some("offline-approved"),
        "the catalog arm"
    );
    let plain = capture_completed_group(&TestHarness::new(), "keep-plain", false).await;
    let plain_actions = plain.qualified_group_actions(&request, &route, &domain).unwrap();
    assert_eq!(plain.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(plain.source.producing_bindings[0].receipt, None);
    assert!(
        plain_actions.contains(&NativeHistoryAction::Keep),
        "a same-session group without a catalog origin and receipt Keeps through the live mint, actions={plain_actions:?}"
    );
    assert_eq!(
        a1_live_receipt_id(&plain, &route, &domain).as_deref(),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID),
        "the live arm, not the catalog arm"
    );
    assert_eq!(plain.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(
        plain.source.producing_bindings[0].receipt, None,
        "the live receipt is request-local"
    );
}

/// Stores native generations so `ReloadNativeHistoryFromDisk` can install them.
struct C29StoredHistory {
    checkpoint: std::sync::Arc<
        std::sync::Mutex<Option<std::sync::Arc<crate::persistence::native::NativeCheckpoint>>>,
    >,
}

impl crate::ChatPersistence for C29StoredHistory {
    fn persist_message(&mut self, _: &ConversationItem) {}
    fn persist_working_directory_switch_and_ack(
        &mut self,
        _: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(crate::StrictAppendAck::Appended));
        rx
    }
    fn replace_history(&mut self, _: &[ConversationItem]) {}
    fn replace_history_for_strip_and_ack(
        &mut self,
        _: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(()));
        rx
    }
    fn flush(&mut self) {}
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let checkpoint = self.checkpoint.lock().expect("c29 store").clone();
        let _ = tx.send(Ok(crate::persistence::native::NativeRead {
            lineage: "mock".into(),
            checkpoint,
        }));
        rx
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        *self.checkpoint.lock().expect("c29 store") = Some(write.checkpoint.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(crate::persistence::native::NativeAppendAck::Applied {
            generation: write.checkpoint.record.generation,
            digest: crate::persistence::native::digest(&write.checkpoint.bytes),
        }));
        rx
    }
}

// c29: Selected (admitted Messages) row, completed Messages group,
// ReloadNativeHistoryFromDisk, then plan. Asserts Keep via the add35 mint
// (`persistence.rs:363-366`). Ruled by øp on 2026-12-07: merge-as-is at
// 4adb4a24, so resume-after-restart counts and the Keep assertion stands.
// §15 of swarm/native-playback/HANDOFF-apex-harness-mac.md is context for
// that merge (Mac live check, no product finding); it is not itself the
// resume-after-restart ruling. No live-capture marker.
#[tokio::test]
async fn c29_reloaded_completed_messages_group_keeps_via_live_mint() {
    use xai_grok_sampling_types::conversation::projection::{
        NativeHistoryAction, NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    let store = std::sync::Arc::new(std::sync::Mutex::new(None));
    let (events, _) = mpsc::unbounded_channel();
    let stop = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn(
        Vec::new(),
        test_config(),
        Box::new(C29StoredHistory {
            checkpoint: store.clone(),
        }),
        events,
        stop,
    );
    let _captured = capture_completed_group_on(&handle, "c29-reload", false).await;
    assert!(
        store.lock().expect("c29 store").is_some(),
        "the live capture was written so a reload can install it"
    );
    assert!(
        handle.reload_native_history_from_disk().await.unwrap(),
        "ReloadNativeHistoryFromDisk installs the stored checkpoint"
    );
    let reloaded = handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .expect("reloaded checkpoint");
    assert_eq!(reloaded.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(reloaded.source.producing_bindings[0].receipt, None);
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let actions = reloaded
        .qualified_group_actions(&request, &route, &domain)
        .unwrap();
    assert!(
        actions.contains(&NativeHistoryAction::Keep),
        "current behavior after reload is Keep via the live mint, actions={actions:?}"
    );
    assert_eq!(
        a1_live_receipt_id(&reloaded, &route, &domain).as_deref(),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID),
        "the live arm, not the catalog arm"
    );
    assert_eq!(reloaded.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(
        reloaded.source.producing_bindings[0].receipt, None,
        "the live receipt is request-local; nothing is written onto producing_bindings"
    );
}

fn accepted_55_discovery_blocks() -> Vec<serde_json::Value> {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../xai-grok-sampler/tests/fixtures/messages-order/claude-opus-5.5.json"
    ))
    .unwrap();
    fixture["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| {
            matches!(
                block["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            )
        })
        .cloned()
        .collect()
}

async fn append_accepted_55(
    admit_origin: bool,
    admit_receipt: bool,
    fidelity: bool,
) -> std::sync::Arc<crate::persistence::native::NativeCheckpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let h = TestHarness::new();
    let mut raws = accepted_55_discovery_blocks();
    assert_eq!(raws.len(), 4, "opus 5.5 has two complete discovery groups");
    // The 5.5 result blocks name tools this unit harness does not install.
    // `prepare_native_history_reproject` overwrites `referenced_members` from the
    // raw and sets `current_backing` from `native_policy_backing`
    // (`projection.rs:1691-1701`). A non-empty reference list with an empty
    // inventory fails that backing check, so an admitted group Demotes even when
    // the origin is Known and the receipt is `offline-approved`. a1–a3 pin those
    // two admission predicates, which do not read the reference list. Empty
    // `tool_references` is the same backing shape as `capture_completed_group`.
    for raw in &mut raws {
        if raw["type"] == "tool_search_tool_result"
            && let Some(references) = raw.pointer_mut("/content/tool_references")
        {
            *references = serde_json::json!([]);
        }
    }
    let outputs: Vec<_> = raws
        .iter()
        .map(|raw| ConversationItem::Discovery {
            item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone())
                .unwrap(),
        })
        .collect();
    let request = "accepted-5-5";
    let lease = h
        .handle
        .begin_native_capture("mock".into(), request.into(), 1)
        .await
        .unwrap();
    if admit_origin {
        h.handle
            .admit_producing_origin(request.into(), lease.clone(), known_origin("messages"))
            .await
            .unwrap();
    }
    if admit_receipt {
        h.handle
            .admit_qualification_receipt(request.into(), lease.clone(), "offline-approved".into())
            .await
            .unwrap();
    }
    let status = if fidelity {
        NativeResponseStatus::PartialTerminal(NativeUnavailable::Fidelity)
    } else {
        NativeResponseStatus::Accepted
    };
    let view_roles = if fidelity {
        Vec::new()
    } else {
        outputs
            .iter()
            .enumerate()
            .map(|(index, _)| Some((index as u64, "Discovery".into())))
            .collect()
    };
    let view_digests = if fidelity {
        Vec::new()
    } else {
        outputs
            .iter()
            .map(|output| {
                crate::persistence::native::history_boundary(std::slice::from_ref(output))
                    .unwrap()
                    .digest
            })
            .collect()
    };
    let blocks = if fidelity {
        Vec::new()
    } else {
        raws.iter()
            .enumerate()
            .map(|(index, raw)| NativeCapturedBlock {
                wire_index: index as u32,
                arrival_ordinal: index as u64,
                raw: raw.to_string(),
                partial_json: None,
                state: NativeBlockState::ClosedFaithful,
            })
            .collect()
    };
    let captured = NativeAttemptEvidence {
        attempt: 1,
        admitted: true,
        response_started: true,
        provider_response_id: Some(serde_json::json!("msg_accepted_55")),
        source_stop_reason: Some("tool_use".into()),
        stream_complete: !fidelity,
        status,
        blocks,
        usage: std::collections::BTreeMap::from([("input_tokens".into(), serde_json::json!(10))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 400,
        failed_block: None,
        view_roles,
        view_digests,
    };
    let admitted_flag = captured.admitted;
    let block_count = captured.blocks.len();
    let ack = h
        .handle
        .append_native_evidence(
            request.into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(captured)),
        )
        .await
        .unwrap();
    assert!(
        matches!(ack, crate::persistence::native::NativeAppendAck::Applied { .. }),
        "the 5.5 attempt is Applied, admitted={admitted_flag} blocks={block_count} ack={ack:?}"
    );
    if !fidelity {
        for output in outputs {
            h.handle.push_model_output(output);
        }
    }
    h.handle.get_conversation().await;
    h.handle.read_native_history().await.unwrap().checkpoint.unwrap()
}

fn a1_live_receipt_id(
    stored: &crate::persistence::native::NativeCheckpoint,
    route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
    domain: &xai_grok_sampling_types::conversation::projection::NativeReplayDomain,
) -> Option<String> {
    let group = stored
        .ledger
        .groups
        .iter()
        .find(|group| group.family == "Messages" && group.state == "Completed")
        .expect("a Completed Messages group");
    stored
        .qualification_for(group, route, domain, route.boundary())
        .1
        .receipt
        .map(|receipt| receipt.receipt_id)
}

// add35/add36 (rulings on #36 blocker 2) supersede fc38548c for live Selected
// Messages: an admitted, Completed Messages group Keeps through the
// request-local live qualification (receipt id NATIVE_LIVE_MESSAGES_RECEIPT_ID)
// even with an Unknown origin or no catalog receipt. The catalog arm still
// needs a Known origin and "offline-approved"; the receipt id tells the arms
// apart. Nothing is written onto producing_bindings.
// Formerly a1_unadmitted_accepted_5_5_group_is_f (renamed to match Keep).
#[tokio::test]
async fn a1_unadmitted_accepted_5_5_group_keeps() {
    use xai_grok_sampling_types::conversation::projection::{
        NativeHistoryAction, NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let stored = append_accepted_55(false, false, false).await;
    assert_eq!(stored.source.producing_bindings.len(), 1);
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(stored.source.producing_bindings[0].receipt, None);
    let actions = stored
        .qualified_group_actions(&request, &route, &domain)
        .unwrap();
    assert!(
        actions.contains(&NativeHistoryAction::Keep),
        "catalog-unadmitted 5.5 discovery Keeps through the live mint on an admitted route, actions={actions:?}"
    );
    assert_eq!(
        a1_live_receipt_id(&stored, &route, &domain).as_deref(),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID),
        "the live arm, not the catalog arm"
    );
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(stored.source.producing_bindings[0].receipt, None, "the live receipt is request-local");
    let mut receipt_only = (*stored).clone();
    receipt_only.source.producing_bindings[0].receipt = Some("offline-approved".into());
    let (links, accounting) = match &receipt_only.identity {
        xai_grok_sampling_types::conversation::native_search_history::NativeIdentityExtension::Revision2 {
            eligible_member_links,
            eligible_member_accounting,
        } => (eligible_member_links.clone(), eligible_member_accounting.clone()),
        xai_grok_sampling_types::conversation::native_search_history::NativeIdentityExtension::Revision1Unknown => {
            (Vec::new(), Vec::new())
        }
    };
    let source_bytes = match receipt_only.record.schema_version {
        1 => serde_json::to_vec(&receipt_only.source).unwrap(),
        2 => serde_json::to_vec(
            &xai_grok_sampling_types::conversation::native_search_history::NativeSourceV2::from_parts(
                receipt_only.source.clone(),
                links.clone(),
            ),
        )
        .unwrap(),
        3 => serde_json::to_vec(
            &xai_grok_sampling_types::conversation::native_search_history::NativeSourceV3::from_parts(
                receipt_only.source.clone(),
                links,
            ),
        )
        .unwrap(),
        other => panic!("unexpected native schema {other}"),
    };
    let source_digest = crate::persistence::native::digest(&source_bytes);
    let source_ref = xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
        kind: "source".into(),
        byte_len: source_bytes.len() as u64,
        digest: source_digest.clone(),
    };
    receipt_only
        .blobs
        .insert(source_digest.clone(), std::sync::Arc::<[u8]>::from(source_bytes));
    receipt_only.record.source = source_ref.clone();
    receipt_only.record.lineage.source_digest = source_digest.clone();
    receipt_only.ledger.source_digest = source_digest;
    let ledger_bytes = match receipt_only.record.schema_version {
        1 => serde_json::to_vec(&receipt_only.ledger).unwrap(),
        2 => serde_json::to_vec(
            &xai_grok_sampling_types::conversation::native_search_history::NativeLedgerV2::from_parts(
                receipt_only.ledger.clone(),
                accounting,
            ),
        )
        .unwrap(),
        3 => serde_json::to_vec(
            &xai_grok_sampling_types::conversation::native_search_history::NativeLedgerV3::from_parts(
                receipt_only.ledger.clone(),
                accounting,
                Vec::new(),
            ),
        )
        .unwrap(),
        _ => unreachable!(),
    };
    let ledger_digest = crate::persistence::native::digest(&ledger_bytes);
    receipt_only.record.ledger = xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
        kind: "ledger".into(),
        byte_len: ledger_bytes.len() as u64,
        digest: ledger_digest.clone(),
    };
    receipt_only
        .blobs
        .insert(ledger_digest, std::sync::Arc::<[u8]>::from(ledger_bytes));
    assert_eq!(
        receipt_only.source.producing_bindings[0].origin["status"],
        "Unknown"
    );
    let receipt_only_actions = receipt_only
        .qualified_group_actions(&request, &route, &domain)
        .unwrap_or_else(|error| panic!("receipt-only direct binding plans, {error:?}"));
    assert_eq!(
        a1_live_receipt_id(&receipt_only, &route, &domain).as_deref(),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID),
        "a receipt without a Known origin does not take the catalog arm"
    );
    assert!(
        receipt_only_actions.contains(&NativeHistoryAction::Keep),
        "the group still Keeps through the live mint, actions={receipt_only_actions:?}"
    );
    let fidelity = append_accepted_55(false, false, true).await;
    let fidelity_actions = fidelity
        .qualified_group_actions(&request, &route, &domain)
        .unwrap();
    assert!(
        fidelity_actions.is_empty(),
        "Fidelity has no discovery view role, so no qualifiable group: {fidelity_actions:?}"
    );
}

#[tokio::test]
async fn a2_test_admitted_accepted_5_5_group_keeps() {
    use xai_grok_sampling_types::conversation::projection::NativeHistoryAction;
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let stored = append_accepted_55(true, true, false).await;
    let actions = stored
        .qualified_group_actions(&request, &route, &domain)
        .unwrap();
    assert!(
        actions.contains(&NativeHistoryAction::Keep),
        "test-only known origin plus offline-approved keeps, actions={actions:?} states={:?} origin={} receipt={:?}",
        stored.ledger.groups.iter().map(|group| group.state.as_str()).collect::<Vec<_>>(),
        stored.source.producing_bindings[0].origin,
        stored.source.producing_bindings[0].receipt
    );
}

// add35/add36 (rulings on #36 blocker 2) supersede fc38548c for live Selected
// Messages: an admitted, Completed Messages group Keeps through the
// request-local live qualification (receipt id NATIVE_LIVE_MESSAGES_RECEIPT_ID)
// even with an Unknown origin or no catalog receipt. The catalog arm still
// needs a Known origin and "offline-approved"; the receipt id tells the arms
// apart. Nothing is written onto producing_bindings.
// Formerly a3_known_without_receipt_is_f (renamed to match Keep).
#[tokio::test]
async fn a3_known_without_receipt_keeps() {
    use xai_grok_sampling_types::conversation::projection::{
        NativeHistoryAction, NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let stored = append_accepted_55(true, false, false).await;
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Known");
    assert_eq!(stored.source.producing_bindings[0].receipt, None);
    let actions = stored
        .qualified_group_actions(&request, &route, &domain)
        .unwrap();
    assert_eq!(
        a1_live_receipt_id(&stored, &route, &domain).as_deref(),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID),
        "Known without a catalog receipt does not take the catalog arm"
    );
    assert!(
        actions.contains(&NativeHistoryAction::Keep),
        "Known without a catalog receipt Keeps through the live mint, actions={actions:?}"
    );
    assert_eq!(stored.source.producing_bindings[0].receipt, None, "the live receipt is request-local");
}

// add35 c26 (ruling on #36 blocker 2): an admitted, Completed Messages server
// group whose binding is Unknown with no receipt gets a request-local live
// qualification (source, owner, live receipt), and the reprojected tier Keeps.
// Nothing is written onto producing_bindings.
#[tokio::test]
async fn c26_live_admitted_completed_messages_group_mints_source_and_keeps() {
    use xai_grok_sampling_types::conversation::projection::{
        NativeHistoryAction, NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let stored = append_accepted_55(false, false, false).await;
    let group = stored
        .ledger
        .groups
        .iter()
        .find(|group| group.family == "Messages" && group.state == "Completed")
        .expect("a Completed Messages group");
    let (origin, qualification) =
        stored.qualification_for(group, &route, &domain, route.boundary());
    assert_eq!(qualification.source.as_ref(), Some(&domain), "live source is the request domain");
    assert_eq!(origin.owner_model_id.as_deref(), Some(domain.model.as_str()));
    assert_eq!(origin.boundary, route.boundary());
    let receipt = qualification.receipt.as_ref().expect("a live receipt");
    assert_eq!(receipt.receipt_id, NATIVE_LIVE_MESSAGES_RECEIPT_ID);
    assert_ne!(receipt.receipt_id, "offline-approved");
    assert_eq!(receipt.target, domain);
    let actions = stored
        .qualified_group_actions(&request, &route, &domain)
        .unwrap();
    assert!(
        actions.contains(&NativeHistoryAction::Keep),
        "an admitted Completed Messages group Keeps on the live qualification, actions={actions:?}"
    );
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(
        stored.source.producing_bindings[0].receipt, None,
        "the live receipt is request-local and never lands on producing_bindings"
    );
}

// add35 c27: the same group with either admission flag off gets no live
// qualification and stays F. This pins the mint's admission gate only. It is
// not why Inactive is safe: Inactive is safe because no native plan is built,
// so nothing reads a qualification at all, whatever the admission flags say.
#[tokio::test]
async fn c27_unadmitted_route_mints_no_live_source_and_is_f() {
    use xai_grok_sampling_types::conversation::projection::{NativeHistoryAction, TargetRoute};
    let (admitted_route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let stored = append_accepted_55(false, false, false).await;
    let group = stored
        .ledger
        .groups
        .iter()
        .find(|group| group.family == "Messages" && group.state == "Completed")
        .expect("a Completed Messages group");
    for (supports_search_tool, has_searchable_tools) in [(false, true), (true, false), (false, false)] {
        let admission = xai_grok_sampling_types::SearchAdmission {
            supports_search_tool,
            has_searchable_tools,
        };
        let route = TargetRoute::new(
            xai_grok_sampling_types::ApiBackend::Messages,
            admitted_route.boundary(),
            admission,
        );
        let (origin, qualification) =
            stored.qualification_for(group, &route, &domain, route.boundary());
        assert_eq!(qualification.source, None, "no live source when not admitted: {admission:?}");
        assert_eq!(qualification.receipt, None, "no live receipt when not admitted: {admission:?}");
        assert_eq!(origin.owner_model_id, None);
        let actions = stored
            .qualified_group_actions(&request, &route, &domain)
            .unwrap();
        assert!(
            !actions.contains(&NativeHistoryAction::Keep),
            "an unadmitted route does not Keep, admission={admission:?} actions={actions:?}"
        );
    }
}

// F4a (review of #36): the live mint reads the group's family and state and the
// route's admission, not the route's backend (persistence.rs:363-366). An
// admitted Responses route that holds a Messages group therefore mints a
// request-local source and live receipt, and the tier still Demotes: the
// Messages Keep route needs backend Messages (projection.rs:902-905), and a
// Responses dialect does not support a MessagesServer shape
// (projection.rs:929-932). The group is flattened (F), never Kept, and not refused.
#[tokio::test]
async fn f4_admitted_responses_route_with_messages_group_mints_but_demotes() {
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, NativeHistoryAction, NativeReplayDialect, NativeReplayDomain, TargetRoute,
        NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    use xai_grok_sampling_types::{ApiBackend, ResponsesReplayDialect, SearchAdmission};
    let stored = append_accepted_55(false, false, false).await;
    let group = stored
        .ledger
        .groups
        .iter()
        .find(|group| group.family == "Messages" && group.state == "Completed")
        .expect("a Completed Messages group");
    let route = TargetRoute::new(
        ApiBackend::Responses,
        Boundary::AzStrict,
        SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        },
    );
    assert!(route.admission().admitted());
    let domain = NativeReplayDomain {
        backend: ApiBackend::Responses,
        dialect: NativeReplayDialect::Responses(ResponsesReplayDialect::Codex),
        model: "responses-row".into(),
        row: "responses-row".into(),
        provider: "offline".into(),
        deployment: "local".into(),
        deployment_revision: "1".into(),
        endpoint: "http://127.0.0.1/v1/responses".into(),
        principal: "offline".into(),
    };
    let (origin, qualification) = stored.qualification_for(group, &route, &domain, route.boundary());
    assert_eq!(
        qualification.source.as_ref(),
        Some(&domain),
        "the mint does not look at the route backend"
    );
    assert_eq!(origin.owner_model_id.as_deref(), Some(domain.model.as_str()));
    assert_eq!(
        qualification.receipt.as_ref().map(|receipt| receipt.receipt_id.as_str()),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID)
    );
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let actions = stored
        .qualified_group_actions(&request, &route, &domain)
        .expect("a minted group Demotes; it is not refused");
    assert!(
        !actions.is_empty() && actions.iter().all(|action| *action == NativeHistoryAction::F),
        "a Messages group on a Responses route is flattened, actions={actions:?}"
    );
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(stored.source.producing_bindings[0].receipt, None);
}

async fn f4_call_only_group(
    request: &str,
    stop_reason: &str,
) -> std::sync::Arc<crate::persistence::native::NativeCheckpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let h = TestHarness::new();
    let mut attempt = u2_native_attempt(1, "call only".into());
    attempt.source_stop_reason = Some(stop_reason.into());
    let output = u2_native_output(&attempt);
    let lease = h
        .handle
        .begin_native_capture("mock".into(), request.into(), 1)
        .await
        .unwrap();
    h.handle
        .append_native_evidence(
            request.into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await
        .unwrap();
    h.handle.push_model_output(output);
    h.handle.get_conversation().await;
    h.handle.read_native_history().await.unwrap().checkpoint.unwrap()
}

// F4b (review of #36): the live mint needs a Completed group
// (persistence.rs:363-366). A server_tool_use with no result is LivePending
// when the response stopped for tool_use and AbandonedPending otherwise; on an
// admitted Messages route neither mints a source or receipt and neither Keeps.
#[tokio::test]
async fn f4_non_completed_messages_group_mints_no_live_source() {
    use xai_grok_sampling_types::conversation::projection::NativeHistoryAction;
    let (route, domain) = keep_route();
    assert!(route.admission().admitted());
    let request = xai_grok_sampling_types::ConversationRequest::default();
    for (stop_reason, expected_state) in [("tool_use", "LivePending"), ("end_turn", "AbandonedPending")] {
        let stored = f4_call_only_group(&format!("f4-{stop_reason}"), stop_reason).await;
        let group = stored
            .ledger
            .groups
            .iter()
            .find(|group| group.family == "Messages")
            .expect("a Messages group");
        assert_eq!(group.state, expected_state, "fixture for stop_reason={stop_reason}");
        let (origin, qualification) =
            stored.qualification_for(group, &route, &domain, route.boundary());
        assert_eq!(qualification.source, None, "no live source for {expected_state}");
        assert_eq!(qualification.receipt, None, "no live receipt for {expected_state}");
        assert_eq!(origin.owner_model_id, None);
        let kept = stored
            .qualified_group_actions(&request, &route, &domain)
            .is_ok_and(|actions| actions.contains(&NativeHistoryAction::Keep));
        assert!(!kept, "a {expected_state} group does not Keep");
    }
}

// N2 close (follow-up on #36 / #41): F4a Demotes on a Responses/AzStrict route
// for two independent reasons, so dropping `backend == Messages` from
// messages_keep_route (projection.rs:902-905) leaves F4a green. This fixture
// makes that clause decide the outcome. Both arms use a Messages dialect, so
// `supported` (projection.rs:923-932) passes and keep_route alone decides.
// The same Completed Messages group is planned on an admitted Messages
// backend (Keep) and on an admitted ChatCompletions backend (Demote; that
// backend is in the early Demote set at projection.rs:906-910). The mint
// still fires on the ChatCompletions arm. A mutant that drops
// `backend == Messages` from the Keep route Keeps the ChatCompletions arm,
// and this test goes red.
#[tokio::test]
async fn n2_admitted_chat_completions_route_demotes_because_keep_route_requires_messages_backend() {
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, NativeHistoryAction, NativeReplayDialect, NativeReplayDomain, TargetRoute,
        NATIVE_LIVE_MESSAGES_RECEIPT_ID,
    };
    use xai_grok_sampling_types::{ApiBackend, SearchAdmission};
    let stored = append_accepted_55(false, false, false).await;
    let group = stored
        .ledger
        .groups
        .iter()
        .find(|group| group.family == "Messages" && group.state == "Completed")
        .expect("a Completed Messages group");
    let route = TargetRoute::new(
        ApiBackend::ChatCompletions,
        Boundary::AzStrict,
        SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        },
    );
    assert!(route.admission().admitted());
    assert_ne!(
        route.backend(),
        ApiBackend::Messages,
        "production keep_route must be false because of the backend clause"
    );
    let domain = NativeReplayDomain {
        backend: ApiBackend::ChatCompletions,
        dialect: NativeReplayDialect::Messages,
        model: "chat-completions-row".into(),
        row: "chat-completions-row".into(),
        provider: "offline".into(),
        deployment: "local".into(),
        deployment_revision: "1".into(),
        endpoint: "http://127.0.0.1/v1/chat/completions".into(),
        principal: "offline".into(),
    };
    let (origin, qualification) = stored.qualification_for(group, &route, &domain, route.boundary());
    assert_eq!(
        qualification.source.as_ref(),
        Some(&domain),
        "the mint does not look at the route backend"
    );
    assert_eq!(origin.owner_model_id.as_deref(), Some(domain.model.as_str()));
    assert_eq!(
        qualification.receipt.as_ref().map(|receipt| receipt.receipt_id.as_str()),
        Some(NATIVE_LIVE_MESSAGES_RECEIPT_ID)
    );
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let (messages_route, messages_domain) = keep_route();
    assert_eq!(messages_route.backend(), ApiBackend::Messages);
    assert!(messages_route.admission().admitted());
    assert_eq!(messages_domain.dialect, NativeReplayDialect::Messages);
    let messages_actions = stored
        .qualified_group_actions(&request, &messages_route, &messages_domain)
        .expect("the Messages backend arm Keeps; it is not refused");
    assert!(
        messages_actions.contains(&NativeHistoryAction::Keep),
        "the same group on a Messages backend Keeps because keep_route is true, actions={messages_actions:?}"
    );
    let actions = stored
        .qualified_group_actions(&request, &route, &domain)
        .expect("a minted group Demotes; it is not refused");
    assert!(
        !actions.is_empty() && actions.iter().all(|action| *action == NativeHistoryAction::F),
        "a Messages group on a ChatCompletions route is flattened because keep_route requires backend Messages, actions={actions:?}"
    );
    assert_eq!(stored.source.producing_bindings[0].origin["status"], "Unknown");
    assert_eq!(stored.source.producing_bindings[0].receipt, None);
}

fn u2_native_attempt(
    attempt: u64,
    payload: String,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let raw = serde_json::json!({"type":"server_tool_use","id":format!("srv_u2_{attempt}"),"name":"tool_search_tool_regex","input":{"query":payload}});
    let output = ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap(),
    };
    NativeAttemptEvidence {
        attempt,
        admitted: true,
        response_started: true,
        provider_response_id: Some(serde_json::json!("msg_u2")),
        source_stop_reason: Some("end_turn".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: vec![NativeCapturedBlock {
            wire_index: 0,
            arrival_ordinal: 0,
            raw: raw.to_string(),
            partial_json: None,
            state: NativeBlockState::ClosedFaithful,
        }],
        usage: std::collections::BTreeMap::from([("input_tokens".into(), serde_json::json!(1))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 200,
        failed_block: None,
        view_roles: vec![Some((0, "Discovery".into()))],
        view_digests: vec![
            crate::persistence::native::history_boundary(std::slice::from_ref(&output))
                .unwrap()
                .digest,
        ],
    }
}

fn u2_native_output(
    evidence: &xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence,
) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
            serde_json::from_str(&evidence.blocks[0].raw).unwrap(),
        )
        .unwrap(),
    }
}

struct U2ControlledPersistence {
    native: mpsc::UnboundedSender<(
        crate::persistence::native::NativeWrite,
        tokio::sync::oneshot::Sender<
            Result<
                crate::persistence::native::NativeAppendAck,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    )>,
}

impl crate::ChatPersistence for U2ControlledPersistence {
    fn persist_message(&mut self, _: &ConversationItem) {}
    fn persist_working_directory_switch_and_ack(
        &mut self,
        _: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        let (_, rx) = tokio::sync::oneshot::channel();
        rx
    }
    fn replace_history(&mut self, _: &[ConversationItem]) {}
    fn replace_history_for_strip_and_ack(
        &mut self,
        _: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        let (_, rx) = tokio::sync::oneshot::channel();
        rx
    }
    fn flush(&mut self) {}
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Ok(crate::persistence::native::NativeRead {
            lineage: "mock".into(),
            checkpoint: None,
        }))
        .unwrap();
        rx
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.native.send((write, tx)).unwrap();
        rx
    }
}

#[tokio::test]
async fn native_history_compound_ack_is_atomic() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (native, mut writes) = mpsc::unbounded_channel();
    let (events, _) = mpsc::unbounded_channel();
    let stop = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn(
        Vec::new(),
        test_config(),
        Box::new(U2ControlledPersistence { native }),
        events,
        stop.clone(),
    );
    let lease = handle
        .begin_native_capture("mock".into(), "u2-atomic".into(), 1)
        .await
        .unwrap();
    let send = handle.clone();
    let capability = lease.clone();
    let first = tokio::spawn(async move {
        send.append_native_evidence(
            "u2-atomic".into(),
            capability,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(u2_native_attempt(1, "first".into()))),
        )
        .await
    });
    let (write, reply) = writes.recv().await.unwrap();
    assert!(
        write
            .checkpoint
            .record
            .capacity
            .get("reserved_staging_bytes")
            .copied()
            .unwrap_or(0)
            > 0,
        "U2: the compound candidate must carry its pre-write role reservation"
    );
    assert!(
        !first.is_finished(),
        "actor publication waits for the persistence acknowledgement"
    );
    reply
        .send(Ok(crate::persistence::native::NativeAppendAck::Applied {
            generation: write.checkpoint.record.generation,
            digest: crate::persistence::native::digest(&write.checkpoint.bytes),
        }))
        .unwrap();
    first.await.unwrap().unwrap();
    handle.push_model_output(u2_native_output(&u2_native_attempt(1, "first".into())));
    let before = handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let mut usage_only = u2_native_attempt(2, String::new());
    usage_only.blocks.clear();
    usage_only.view_roles.clear();
    usage_only.response_started = false;
    usage_only.provider_response_id = None;
    usage_only.status = NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed);
    let send = handle.clone();
    let second = tokio::spawn(async move {
        send.append_native_evidence(
            "u2-atomic".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(usage_only)),
        )
        .await
    });
    let (write, reply) = writes.recv().await.unwrap();
    assert_eq!(write.previous_generation, before.record.generation);
    assert_eq!(
        write.checkpoint.source.responses.len(),
        before.source.responses.len()
    );
    assert_eq!(write.checkpoint.ledger.usage.len(), 2);
    assert!(
        !second.is_finished(),
        "metadata/usage-only changes also require a real acknowledgement"
    );
    drop(reply);
    assert_eq!(second.await.unwrap(), Err(NativeUnavailable::Indeterminate));
    assert!(handle.read_native_history().await.is_err());
    stop.cancel();
}

#[tokio::test]
async fn native_history_retention_and_reader_limits() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let h = TestHarness::new();
    let mut refused = false;
    for ordinal in 1..=NATIVE_SOURCE_RESPONSES {
        let request = format!("u2-source-{ordinal}");
        let lease = match h
            .handle
            .begin_native_capture("mock".into(), request.clone(), ordinal)
            .await
        {
            Ok(lease) => lease,
            Err(NativeUnavailable::Capacity) => {
                refused = true;
                break;
            }
            Err(reason) => panic!("unexpected admission refusal: {reason:?}"),
        };
        let available = lease
            .ceiling()
            .unwrap()
            .checked_sub(lease.charged().unwrap())
            .unwrap();
        let payload = 490_000usize.min((available / 4).saturating_sub(4096) as usize);
        let attempt = u2_native_attempt(1, format!("{ordinal}:{}", "x".repeat(payload)));
        let encoded = native_encoded_len(&attempt, NATIVE_RESPONSE_BYTES).unwrap();
        lease.reserve_generation().unwrap();
        lease
            .reserve(encoded)
            .expect("the witness evidence is inside the issued lease");
        let output = u2_native_output(&attempt);
        let result = h
            .handle
            .append_native_evidence(
                request.clone(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
            )
            .await;
        assert!(
            result.is_ok(),
            "R21: an issued lease must retain its admitted evidence; append returned {result:?}; ordinal={ordinal}, ceiling={:?}, charged={:?}",
            lease.ceiling(),
            lease.charged()
        );
        h.handle.push_model_output(output);
        let stored = h
            .handle
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert!(
            stored.record.capacity["source_bytes"] <= NATIVE_SOURCE_BYTES,
            "U2: reserve retained source bytes before admitting an occurrence"
        );
        assert_eq!(
            stored.source.responses.len() as u64,
            ordinal,
            "U2: every admitted occurrence is retained without silent truncation"
        );
        h.handle
            .append_native_evidence(request, lease, NativeEvidenceEvent::End)
            .await
            .unwrap();
    }
    assert!(
        refused,
        "U2: retained raw payload and source metadata must stop at the real source byte ceiling"
    );
    u2_nonqueue_capacity_matrix();
    u2_reader_count_boundaries();
    u2_reader_metadata_and_snapshots();
    u2_group_exchange_and_terminal_reservations();
    let h = TestHarness::new();
    let first = h
        .handle
        .begin_native_capture("mock".into(), "u2-owner-a".into(), 1)
        .await
        .unwrap();
    assert!(
        matches!(
            h.handle
                .begin_native_capture("mock".into(), "u2-owner-b".into(), 2)
                .await,
            Err(NativeUnavailable::Capacity)
        ),
        "U2: concurrent leases cannot overbook the same allowance"
    );
    h.handle
        .append_native_evidence("u2-owner-a".into(), first, NativeEvidenceEvent::End)
        .await
        .unwrap();
    assert!(
        h.handle
            .begin_native_capture("mock".into(), "u2-owner-b".into(), 2)
            .await
            .is_ok(),
        "U2: the end control releases its finite allowance once"
    );
}

fn u2_nonqueue_capacity_matrix() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let resources = [
        NativeResource::BlockBytes,
        NativeResource::ResponseBytes,
        NativeResource::ResponseBlocks,
        NativeResource::GroupBytes,
        NativeResource::GroupMembers,
        NativeResource::ExchangeBytes,
        NativeResource::SnapshotPayloadBytes,
        NativeResource::SnapshotBytes,
        NativeResource::SourceBytes,
        NativeResource::SourceResponses,
        NativeResource::SourceBlocks,
        NativeResource::SourceGroups,
        NativeResource::ActiveBytes,
        NativeResource::LedgerBytes,
        NativeResource::LedgerMembers,
        NativeResource::LedgerGroups,
        NativeResource::CurrentBytes,
        NativeResource::StagingBytes,
        NativeResource::BackupBytes,
        NativeResource::ControlBytes,
        NativeResource::LineageBytes,
    ];
    let ceilings = [
        NATIVE_BLOCK_BYTES,
        NATIVE_RESPONSE_BYTES,
        NATIVE_RESPONSE_BLOCKS,
        NATIVE_GROUP_BYTES,
        NATIVE_GROUP_MEMBERS,
        NATIVE_EXCHANGE_BYTES,
        NATIVE_SNAPSHOT_PAYLOAD_BYTES,
        NATIVE_SNAPSHOT_BYTES,
        NATIVE_SOURCE_BYTES,
        NATIVE_SOURCE_RESPONSES,
        NATIVE_SOURCE_BLOCKS,
        NATIVE_SOURCE_GROUPS,
        NATIVE_ACTIVE_BYTES,
        NATIVE_LEDGER_BYTES,
        NATIVE_LEDGER_MEMBERS,
        NATIVE_LEDGER_GROUPS,
        NATIVE_ROLE_BYTES,
        NATIVE_ROLE_BYTES,
        NATIVE_ROLE_BYTES,
        NATIVE_CONTROL_BYTES,
        NATIVE_LINEAGE_BYTES,
    ];
    for (resource, limit) in resources.into_iter().zip(ceilings) {
        assert_eq!(
            resource.admit(limit, 0),
            Ok(limit),
            "U2: {resource:?} is inclusive"
        );
        assert_eq!(
            resource.admit(limit - 1, 1),
            Ok(limit),
            "U2: {resource:?} reserves the final unit"
        );
        assert_eq!(
            resource.admit(limit, 1),
            Err(NativeUnavailable::Capacity),
            "U2: {resource:?} refuses before growth"
        );
        assert_eq!(
            resource.admit(u64::MAX, 1),
            Err(NativeUnavailable::Capacity),
            "U2: checked {resource:?} overflow"
        );
    }
    let mut encoded_limits = std::collections::BTreeSet::new();
    for resource in [
        NativeResource::BlockBytes,
        NativeResource::ResponseBytes,
        NativeResource::GroupBytes,
        NativeResource::ExchangeBytes,
        NativeResource::SnapshotPayloadBytes,
        NativeResource::SnapshotBytes,
        NativeResource::SourceBytes,
        NativeResource::ActiveBytes,
        NativeResource::LedgerBytes,
        NativeResource::CurrentBytes,
        NativeResource::ControlBytes,
        NativeResource::LineageBytes,
    ] {
        let limit = resource.ceiling();
        if !encoded_limits.insert(limit) {
            continue;
        }
        let mut text = "\u{1}".repeat(((limit - 2) / 6) as usize);
        text.push_str(&"x".repeat(((limit - 2) % 6) as usize));
        let measured = native_encoded_len(&text, limit).unwrap();
        assert_eq!(
            measured, limit,
            "U2: compact UTF-8 escaping is charged at {resource:?}"
        );
        assert_eq!(resource.admit(measured, 0), Ok(limit));
        text.push('x');
        assert_eq!(
            native_encoded_len(&text, limit),
            Err(NativeUnavailable::Capacity),
            "U2: serialization refuses the first excess byte"
        );
    }
    let full = NativeRoleReservation {
        snapshot_bytes: NATIVE_SNAPSHOT_BYTES,
        source_bytes: NATIVE_SOURCE_BYTES,
        active_bytes: NATIVE_ACTIVE_BYTES,
        ledger_bytes: NATIVE_LEDGER_BYTES,
    };
    let reservation = NativeGenerationReservation {
        current: full.clone(),
        staging: full.clone(),
        backup: full,
        control_bytes: NATIVE_CONTROL_BYTES,
    };
    assert_eq!(
        reservation.validate(),
        Ok(NATIVE_LINEAGE_BYTES),
        "U2: three complete roles and shared control fit together"
    );
    for role in 0..3 {
        for partition in 0..4 {
            let mut over = reservation.clone();
            let target = match role {
                0 => &mut over.current,
                1 => &mut over.staging,
                _ => &mut over.backup,
            };
            match partition {
                0 => target.snapshot_bytes += 1,
                1 => target.source_bytes += 1,
                2 => target.active_bytes += 1,
                _ => target.ledger_bytes += 1,
            }
            assert_eq!(
                over.validate(),
                Err(NativeUnavailable::Capacity),
                "U2: role {role} partition {partition} cannot borrow another envelope"
            );
        }
    }
    let mut control = reservation;
    control.control_bytes += 1;
    assert_eq!(control.validate(), Err(NativeUnavailable::Capacity));
}

fn u2_partial_blocks(
    attempt: u64,
    blocks: usize,
    all_native: bool,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut evidence = u2_native_attempt(attempt, String::new());
    evidence.status = NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed);
    evidence.stream_complete = false;
    evidence.view_roles.clear();
    evidence.blocks = (0..blocks).map(|index| NativeCapturedBlock {
        wire_index: index as u32, arrival_ordinal: index as u64,
        raw: if all_native || index == 0 { serde_json::json!({"type":"server_tool_use","id":format!("srv_count_{attempt}_{index}"),
            "name":"tool_search_tool_regex","input":{}}).to_string() }
            else { serde_json::json!({"type":"text","text":"x"}).to_string() },
        partial_json: None, state: NativeBlockState::ClosedFaithful,
    }).collect();
    evidence
}

fn u2_reader_count_boundaries() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease =
        NativeCaptureLease::issue("mock".into(), "u2-counts".into(), 1, 1, NATIVE_SOURCE_BYTES);
    let build = |attempts: Vec<NativeAttemptEvidence>| {
        NativeCheckpoint::append(
            None,
            &lease,
            &attempts
                .into_iter()
                .map(std::sync::Arc::new)
                .collect::<Vec<_>>(),
            &[],
        )
    };
    let one = build(vec![u2_partial_blocks(
        1,
        NATIVE_RESPONSE_BLOCKS as usize,
        false,
    )])
    .unwrap();
    assert_eq!(
        one.source.ordered_blocks.len() as u64,
        NATIVE_RESPONSE_BLOCKS
    );
    assert!(matches!(
        build(vec![u2_partial_blocks(
            1,
            NATIVE_RESPONSE_BLOCKS as usize + 1,
            false
        )]),
        Err(NativeUnavailable::Capacity)
    ));
    let responses: Vec<_> = (1..=NATIVE_SOURCE_RESPONSES)
        .map(|ordinal| u2_partial_blocks(ordinal, 0, false))
        .collect();
    let fit = build(responses.clone()).unwrap();
    assert_eq!(
        fit.source.responses.len() as u64,
        NATIVE_SOURCE_RESPONSES,
        "U2: partial zero-block responses consume real slots"
    );
    let mut over = responses;
    over.push(u2_partial_blocks(NATIVE_SOURCE_RESPONSES + 1, 0, false));
    assert!(matches!(build(over), Err(NativeUnavailable::Capacity)));
    let blocks: Vec<_> = (1..=NATIVE_SOURCE_BLOCKS / NATIVE_RESPONSE_BLOCKS)
        .map(|ordinal| u2_partial_blocks(ordinal, NATIVE_RESPONSE_BLOCKS as usize, false))
        .collect();
    let fit = build(blocks.clone()).unwrap();
    assert_eq!(
        fit.source.ordered_blocks.len() as u64,
        NATIVE_SOURCE_BLOCKS,
        "U2: repeated text still consumes source occurrences"
    );
    let mut over = blocks;
    over.push(u2_partial_blocks(65, 1, false));
    assert!(matches!(build(over), Err(NativeUnavailable::Capacity)));
    let groups: Vec<_> = (1..=NATIVE_SOURCE_GROUPS / NATIVE_RESPONSE_BLOCKS)
        .map(|ordinal| u2_partial_blocks(ordinal, NATIVE_RESPONSE_BLOCKS as usize, true))
        .collect();
    let fit = build(groups.clone()).unwrap();
    assert_eq!(fit.ledger.groups.len() as u64, NATIVE_SOURCE_GROUPS);
    assert_eq!(fit.record.capacity["ledger_groups"], NATIVE_LEDGER_GROUPS);
    let mut over = groups;
    over.push(u2_partial_blocks(17, 1, true));
    assert!(matches!(build(over), Err(NativeUnavailable::Capacity)));
}

fn u2_reseal_reader_fixture(
    mut checkpoint: crate::persistence::native::NativeCheckpoint,
) -> Result<
    crate::persistence::native::NativeCheckpoint,
    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    // This is a fresh standalone fixture, not a rewrite of any persisted generation.
    checkpoint.blobs.retain(|key, _| {
        !matches!(
            checkpoint.blob_kinds[key].as_str(),
            "source" | "active" | "ledger" | "checkpoint"
        )
    });
    checkpoint
        .blob_kinds
        .retain(|key, _| checkpoint.blobs.contains_key(key));
    fn put<T: serde::Serialize>(
        checkpoint: &mut crate::persistence::native::NativeCheckpoint,
        kind: &str,
        payload: &T,
    ) -> NativeBlobRef {
        let bytes = serde_json::to_vec(payload).unwrap();
        let digest = crate::persistence::native::digest(&bytes);
        checkpoint
            .blobs
            .insert(digest.clone(), bytes.clone().into());
        checkpoint.blob_kinds.insert(digest.clone(), kind.into());
        NativeBlobRef {
            kind: kind.into(),
            byte_len: bytes.len() as u64,
            digest,
        }
    }
    checkpoint.record.previous_checkpoint = None;
    checkpoint.source.source_revision = 1;
    checkpoint.source.older_sources.clear();
    checkpoint.record.lineage.source_revision = 1;
    checkpoint.record.generation = 1;
    checkpoint.record.high_water = 1;
    let source = checkpoint.source.clone();
    checkpoint.record.source = put(&mut checkpoint, "source", &source);
    checkpoint.record.lineage.source_digest = checkpoint.record.source.digest.clone();
    for link in &mut checkpoint.ledger.accounting {
        link.source_digest = checkpoint.record.source.digest.clone();
    }
    for link in &mut checkpoint.active.view_links {
        link.source_digest = checkpoint.record.source.digest.clone();
    }
    let active = checkpoint.active.clone();
    checkpoint.record.active = put(&mut checkpoint, "active", &active);
    checkpoint.ledger.source_digest = checkpoint.record.source.digest.clone();
    checkpoint.ledger.active_digest = checkpoint.record.active.digest.clone();
    let ledger = checkpoint.ledger.clone();
    checkpoint.record.ledger = put(&mut checkpoint, "ledger", &ledger);
    checkpoint.seal_capacity()?;
    Ok(checkpoint)
}

fn u2_reader_metadata_and_snapshots() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease =
        NativeCaptureLease::issue("mock".into(), "u2-reader".into(), 1, 1, NATIVE_SOURCE_BYTES);
    let base = NativeCheckpoint::append(
        None,
        &lease,
        &[std::sync::Arc::new(u2_partial_blocks(1, 1, true))],
        &[],
    )
    .expect("U2: partial evidence preserves mandatory terminal state");
    let decode = |checkpoint: &NativeCheckpoint| {
        NativeCheckpoint::decode(checkpoint.bytes.to_vec(), |reference| {
            checkpoint
                .blobs
                .get(&reference.digest)
                .map(|bytes| bytes.to_vec())
                .ok_or(NativeUnavailable::InvalidReference)
        })
    };
    let loaded = decode(&base).expect("U2: compatible records remain independently readable");
    assert_eq!(
        loaded.source.producing_bindings[0].origin["status"], "Unknown",
        "U2: legacy provenance must not be inferred"
    );
    for field in [
        "schema_version",
        "policy_revision",
        "reader_floor",
        "limits_revision",
    ] {
        let mut record: serde_json::Value = serde_json::from_slice(&base.bytes).unwrap();
        record[field] = serde_json::json!(2);
        let result = NativeCheckpoint::decode(serde_json::to_vec(&record).unwrap(), |reference| {
            Ok(base.blobs[&reference.digest].to_vec())
        });
        assert!(
            matches!(result, Err(NativeUnavailable::UnsupportedVersion)),
            "U2: unsupported {field} must refuse"
        );
    }
    let mut damaged = base.clone();
    damaged
        .blobs
        .insert(damaged.record.ledger.digest.clone(), b"{}".to_vec().into());
    assert!(
        decode(&damaged).is_err(),
        "U2: a missing or changed ledger is not an empty success"
    );
    let after = NativeCheckpoint::append(
        Some(&base),
        &lease,
        &[std::sync::Arc::new(u2_partial_blocks(2, 1, true))],
        &[],
    )
    .expect("U2: a later attempt preserves the first terminal tombstone");
    let after =
        decode(&after).expect("U2: terminal tombstones survive independent generation reload");
    assert!(
        base.ledger.lifecycle.terminal.contains_key("u2-reader:1"),
        "U2: the first terminal tombstone is retained"
    );
    assert_eq!(
        after.ledger.lifecycle.terminal.get("u2-reader:1"),
        base.ledger.lifecycle.terminal.get("u2-reader:1"),
        "U2: terminal tombstones survive later generations"
    );
    assert!(after.source.responses.starts_with(&base.source.responses));
    assert_eq!(
        after.source.responses.len(),
        2,
        "U2: identical provider IDs are distinct host occurrences"
    );
    let mut no_ledger = base.clone();
    no_ledger.ledger.accounting.clear();
    assert!(
        decode(&u2_reseal_reader_fixture(no_ledger).unwrap()).is_err(),
        "U2: ledger conservation cannot disappear"
    );

    let mut members = base.clone();
    let occupied = members.ledger.accounting.len()
        + members.ledger.usage.len()
        + members.ledger.observations.len()
        + members.ledger.lifecycle.waiting_clients.len()
        + members.ledger.lifecycle.terminal.len();
    members.ledger.transitions.resize(
        NATIVE_LEDGER_MEMBERS as usize - occupied,
        serde_json::Value::Null,
    );
    let fit = u2_reseal_reader_fixture(members.clone()).unwrap();
    assert!(
        decode(&fit).is_ok(),
        "U2: all actual serialized ledger records fit at the member boundary"
    );
    members.ledger.transitions.push(serde_json::Value::Null);
    assert!(
        matches!(
            u2_reseal_reader_fixture(members),
            Err(NativeUnavailable::Capacity)
        ),
        "U2: extra accounting records cannot evade the member cap"
    );

    let mut group = NativeCheckpoint::append(
        None,
        &lease,
        &[
            std::sync::Arc::new(u2_partial_blocks(1, 128, true)),
            std::sync::Arc::new(u2_partial_blocks(2, 128, true)),
            std::sync::Arc::new(u2_partial_blocks(3, 1, true)),
        ],
        &[],
    )
    .unwrap();
    let mut joined = group.ledger.groups[0].clone();
    joined.validated_join = None;
    joined.members = group.source.ordered_blocks[..256]
        .iter()
        .map(|block| block.coordinates.clone())
        .collect();
    group.ledger.groups = vec![joined.clone()];
    group.ledger.lifecycle.groups =
        std::collections::BTreeMap::from([(joined.key.clone(), joined.state.clone())]);
    assert!(
        decode(&u2_reseal_reader_fixture(group.clone()).unwrap()).is_ok(),
        "U2: a group may span response boundaries at 256 members"
    );
    group.ledger.groups[0]
        .members
        .push(group.source.ordered_blocks[256].coordinates.clone());
    assert!(
        decode(&u2_reseal_reader_fixture(group).unwrap()).is_err(),
        "U2: a group cannot split to evade its member cap"
    );

    let binding = base.source.producing_bindings[0].origin_ref.clone();
    for tools in [
        "",
        ",\"tools\":null",
        ",\"tools\":[]",
        ",\"tools\":[{\"name\":\"x\"}]",
    ] {
        let body = format!("{{\"messages\":[]{tools}}}");
        let snapshot = base
            .with_snapshot(body.as_bytes(), binding.clone())
            .unwrap();
        let loaded = decode(&snapshot).unwrap();
        let descriptor = loaded.record.exchange_snapshot.as_ref().unwrap();
        let descriptor: NativeSnapshot =
            serde_json::from_slice(&loaded.blobs[&descriptor.digest]).unwrap();
        assert_eq!(
            loaded.blobs[&descriptor.body.digest].as_ref(),
            body.as_bytes(),
            "U2: snapshot payload is the exact encoded body"
        );
        assert_eq!(
            descriptor.tools.is_some(),
            !tools.is_empty(),
            "U2: tools absence differs from null and empty"
        );
        if let Some(tools) = &descriptor.tools {
            let start = tools.offset as usize;
            assert_eq!(
                crate::persistence::native::digest(
                    &body.as_bytes()[start..start + tools.byte_len as usize]
                ),
                tools.digest
            );
        }
    }
    let prefix = "{\"messages\":[],\"padding\":\"";
    let suffix = "\"}";
    let mut body = prefix.to_owned();
    body.push_str(
        &"x".repeat(NATIVE_SNAPSHOT_PAYLOAD_BYTES as usize - prefix.len() - suffix.len()),
    );
    body.push_str(suffix);
    let snapshot = base
        .with_snapshot(body.as_bytes(), binding.clone())
        .unwrap();
    assert!(
        decode(&snapshot).is_ok(),
        "U2: a maximum-N2 payload has descriptor headroom"
    );
    body.insert(body.len() - 2, 'x');
    assert!(matches!(
        base.with_snapshot(body.as_bytes(), binding.clone()),
        Err(NativeUnavailable::Capacity)
    ));
    let other = serde_json::json!({"padding":"y".repeat(2 * 1024 * 1024)}).to_string();
    assert!(
        matches!(
            snapshot.with_snapshot(other.as_bytes(), binding),
            Err(NativeUnavailable::Capacity)
        ),
        "U2: retained snapshot copies cannot reset their physical envelope"
    );
}

fn u2_group_exchange_and_terminal_reservations() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mock".into(),
        "u2-payloads".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let attempts = |count: usize, accepted: bool| -> Vec<std::sync::Arc<NativeAttemptEvidence>> {
        (0..count)
            .map(|index| {
                let mut attempt = u2_native_attempt(index as u64 + 1, "x".repeat(390_000));
                attempt.view_roles.clear();
                attempt.source_stop_reason = Some("tool_use".into());
                if !accepted {
                    attempt.status =
                        NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed);
                    attempt.stream_complete = false;
                }
                std::sync::Arc::new(attempt)
            })
            .collect()
    };
    let merged_group = |count| {
        let mut checkpoint =
            NativeCheckpoint::append(None, &lease, &attempts(count, false), &[]).unwrap();
        let mut group = checkpoint.ledger.groups[0].clone();
        group.validated_join = None;
        group.members = checkpoint
            .source
            .ordered_blocks
            .iter()
            .map(|block| block.coordinates.clone())
            .collect();
        checkpoint.ledger.groups = vec![group.clone()];
        checkpoint.ledger.lifecycle.groups =
            std::collections::BTreeMap::from([(group.key.clone(), group.state.clone())]);
        u2_reseal_reader_fixture(checkpoint).unwrap()
    };
    assert!(
        merged_group(5).validate().is_ok(),
        "U2: multi-response group bytes fit independently of response and block caps"
    );
    assert!(
        matches!(merged_group(6).validate(), Err(NativeUnavailable::Capacity)),
        "U2: group byte growth cannot evade the retained-group limit"
    );
    assert!(
        NativeCheckpoint::append(None, &lease, &attempts(10, true), &[]).is_ok(),
        "U2: accepted exchange counts all response content"
    );
    assert!(
        matches!(
            NativeCheckpoint::append(None, &lease, &attempts(11, true), &[]),
            Err(NativeUnavailable::Capacity)
        ),
        "U2: exchange accepted bytes do not reset at a response boundary"
    );
    let pending = NativeCheckpoint::append(None, &lease, &attempts(3, true), &[]).unwrap();
    let reservation = pending.reservation().unwrap();
    assert!(
        reservation.current.ledger_bytes > pending.record.capacity["ledger_bytes"],
        "U2: every pending group and usage entry has encoded terminal capacity"
    );
    assert!(
        reservation.current.active_bytes > pending.record.capacity["active_bytes"],
        "U2: terminal invalidations also reserve the active partition"
    );
    assert_eq!(reservation.current, reservation.staging);
    assert_eq!(reservation.staging, reservation.backup);
    assert_eq!(pending.ledger.groups.len(), 3);
}

#[test]
fn native_history_retained_identity_reservations() {
    use crate::persistence::native::{NativeCheckpoint, digest};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mock".into(),
        "u2-identity".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let base = NativeCheckpoint::append(
        None,
        &lease,
        &[std::sync::Arc::new(u2_partial_blocks(1, 1, true))],
        &[],
    )
    .unwrap();
    let with_identity = |description: &str| {
        let mut checkpoint = base.clone();
        let schema = serde_json::to_vec(&serde_json::json!({"type":"object","properties":{
            "account":{"type":"string","description":description,"default":"exact default"}},"required":["account"]})).unwrap();
        let schema_ref = NativeBlobRef {
            kind: "eligible_schema".into(),
            byte_len: schema.len() as u64,
            digest: digest(&schema),
        };
        checkpoint
            .blobs
            .insert(schema_ref.digest.clone(), schema.into());
        checkpoint
            .blob_kinds
            .insert(schema_ref.digest.clone(), schema_ref.kind.clone());
        let identity = NativeEligibleSnapshot {
            version: 1,
            namespace_kind: NativeNamespaceKind::Mcp,
            qualified_namespace: "mcp.accounts".into(),
            child_name: "lookup".into(),
            schema: schema_ref.clone(),
            binding: checkpoint.source.producing_bindings[0].origin_ref.clone(),
        };
        let payload = serde_json::to_vec(&identity).unwrap();
        let identity_ref = NativeBlobRef {
            kind: "eligible_snapshot".into(),
            byte_len: payload.len() as u64,
            digest: digest(&payload),
        };
        checkpoint
            .blobs
            .insert(identity_ref.digest.clone(), payload.into());
        checkpoint
            .blob_kinds
            .insert(identity_ref.digest.clone(), identity_ref.kind.clone());
        checkpoint
            .source
            .eligible_snapshots
            .push(identity_ref.clone());
        checkpoint.source.ordered_blocks[0].eligible_ref = Some(identity_ref);
        (checkpoint, identity, schema_ref)
    };
    let description = "é\n\"quoted\"\\schema".repeat(4096);
    let (checkpoint, identity, schema_ref) = with_identity(&description);
    let fixture = u2_reseal_reader_fixture(checkpoint).unwrap();
    let loaded = NativeCheckpoint::decode(fixture.bytes.to_vec(), |reference| {
        fixture
            .blobs
            .get(&reference.digest)
            .map(|bytes| bytes.to_vec())
            .ok_or(NativeUnavailable::InvalidReference)
    })
    .unwrap();
    let retained = &loaded.source.eligible_snapshots[0];
    assert_eq!(
        serde_json::from_slice::<NativeEligibleSnapshot>(&loaded.blobs[&retained.digest]).unwrap(),
        identity,
        "U2: typed namespace, exact child name and the complete schema reference survive the real reader"
    );
    let schema: serde_json::Value =
        serde_json::from_slice(&loaded.blobs[&schema_ref.digest]).unwrap();
    assert_eq!(schema["properties"]["account"]["description"], description);
    assert_eq!(schema["properties"]["account"]["default"], "exact default");
    assert_eq!(
        loaded.source.ordered_blocks[0].eligible_ref.as_ref(),
        Some(retained)
    );
    assert!(
        loaded.record.capacity["source_bytes"]
            > base.record.capacity["source_bytes"] + schema_ref.byte_len,
        "U2: identity descriptors, references, metadata and escaped schema bytes all consume source capacity"
    );
    let mut repeated = fixture.clone();
    repeated.source.eligible_snapshots.push(retained.clone());
    let repeated = u2_reseal_reader_fixture(repeated).unwrap();
    assert!(repeated.record.capacity["source_bytes"] > fixture.record.capacity["source_bytes"]);
    assert!(
        repeated.record.capacity["source_bytes"] - fixture.record.capacity["source_bytes"]
            < schema_ref.byte_len,
        "U2: repeated identity references are charged without duplicating the shared immutable schema payload"
    );
    let (too_large, _, _) = with_identity(&"x".repeat(NATIVE_SOURCE_BYTES as usize));
    assert!(
        matches!(
            u2_reseal_reader_fixture(too_large),
            Err(NativeUnavailable::Capacity)
        ),
        "U2: retained eligible schemas cannot bypass the source envelope"
    );
    let mut missing = fixture.clone();
    missing.blobs.remove(&schema_ref.digest);
    assert!(
        NativeCheckpoint::decode(missing.bytes.to_vec(), |reference| {
            missing
                .blobs
                .get(&reference.digest)
                .map(|bytes| bytes.to_vec())
                .ok_or(NativeUnavailable::InvalidReference)
        })
        .is_err(),
        "U2: a digest without its retained schema is unavailable, not backing"
    );
}

#[derive(Clone, Copy)]
enum NativeLeaseReplyLoss {
    Cancelled,
    TimedOut,
    DeliveredThenCancelled,
}

async fn native_capture_reply_loss(loss: NativeLeaseReplyLoss) {
    use std::future::Future;
    use std::task::Poll;

    let mut h = TestHarness::with_manual_persistence_ack(vec![]);
    let blocked_handle = h.handle.clone();
    let blocked = tokio::spawn(async move {
        blocked_handle
            .append_working_directory_switch_and_ack(
                "queue barrier".into(),
                NonZeroU64::new(1).unwrap(),
            )
            .await
    });
    let barrier = h.persistence_rx.next_persistence_ack().await.unwrap();
    let mut begin = Box::pin(
        h.handle
            .begin_native_capture("mock".into(), "abandoned".into(), 1),
    );
    std::future::poll_fn(|cx| {
        assert!(
            begin.as_mut().poll(cx).is_pending(),
            "the real actor is blocked before lease issuance"
        );
        Poll::Ready(())
    })
    .await;
    match loss {
        NativeLeaseReplyLoss::Cancelled => drop(begin),
        NativeLeaseReplyLoss::TimedOut => {
            assert!(tokio::time::timeout(Duration::ZERO, begin).await.is_err());
        }
        NativeLeaseReplyLoss::DeliveredThenCancelled => {
            barrier.send(Ok(StrictAppendAck::Appended)).unwrap();
            blocked.await.unwrap().unwrap();
            h.handle.get_conversation_len().await;
            drop(begin);
            native_capture_after_reply_loss(&h).await;
            return;
        }
    }
    barrier.send(Ok(StrictAppendAck::Appended)).unwrap();
    blocked.await.unwrap().unwrap();
    h.handle.get_conversation_len().await;
    native_capture_after_reply_loss(&h).await;
}

async fn native_capture_after_reply_loss(h: &TestHarness) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let later = h
        .handle
        .begin_native_capture("mock".into(), "later".into(), 2)
        .await;
    assert!(
        later.is_ok(),
        "R10 F2: an abandoned reply must not reserve later capture capacity: {later:?}"
    );
    let later = later.unwrap();
    let metadata = serde_json::json!({"lineage":"mock","request":"later","turn":2});
    assert_eq!(later.ceiling().unwrap(), {
        let fresh = TestHarness::with_manual_persistence_ack(vec![]);
        fresh
            .handle
            .begin_native_capture("mock".into(), "later".into(), 2)
            .await
            .unwrap()
            .ceiling()
            .unwrap()
    });
    assert_eq!(
        later.charged().unwrap(),
        encode_native(&metadata, NATIVE_CONTROL_BYTES)
            .unwrap()
            .len() as u64
    );
    assert_eq!(
        h.handle
            .append_native_evidence("later".into(), later.clone(), NativeEvidenceEvent::End)
            .await
            .unwrap(),
        crate::persistence::native::NativeAppendAck::Released
    );
    assert!(later.is_finished());
    let same_request = h
        .handle
        .begin_native_capture("mock".into(), "abandoned".into(), 3)
        .await;
    assert!(
        same_request.is_ok(),
        "R10 F2: abandoned capability and control entry must both be reclaimed"
    );
    let same_request = same_request.unwrap();
    h.handle
        .append_native_evidence("abandoned".into(), same_request, NativeEvidenceEvent::End)
        .await
        .unwrap();
    assert!(
        h.handle
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
}

#[tokio::test]
async fn native_history_cancelled_lease_reply_reclaims_reservation() {
    native_capture_reply_loss(NativeLeaseReplyLoss::Cancelled).await;
}

#[tokio::test]
async fn native_history_timed_out_lease_reply_reclaims_reservation() {
    native_capture_reply_loss(NativeLeaseReplyLoss::TimedOut).await;
}

#[tokio::test]
async fn native_history_delivered_lease_reply_drop_reclaims_reservation() {
    native_capture_reply_loss(NativeLeaseReplyLoss::DeliveredThenCancelled).await;
}

#[tokio::test]
async fn native_history_lost_reply_reclaims_in_actor_step() {
    use std::future::Future;
    use std::task::Poll;
    let (commands, received) = mpsc::unbounded_channel();
    let handle = crate::handle::ChatStateHandle::new(commands);
    let (events, _received_events) = mpsc::unbounded_channel();
    let (persistence, _records) = MockChatPersistence::new();
    let mut actor = ChatStateActor {
        state: crate::actor::state::ChatState::new(vec![], test_config()),
        pruning_config: crate::types::PruningConfig::default(),
        persistence: Box::new(persistence),
        cmd_rx: received,
        event_tx: events,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts::PRODUCTION,
    };
    actor.bootstrap_native_history().await;
    let mut begin = Box::pin(handle.begin_native_capture("mock".into(), "unreceived".into(), 1));
    std::future::poll_fn(|cx| {
        assert!(begin.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(begin);
    let queued = actor.cmd_rx.recv().await.unwrap();
    actor.handle_command(queued).await;
    assert!(
        actor.state.native.leases.is_empty(),
        "R10 F2: failed reply delivery reclaims in the allocating actor step"
    );
    assert_eq!(
        actor
            .state
            .native
            .leases
            .values()
            .map(|owner| owner.reserved_bytes)
            .sum::<u64>(),
        0
    );
}

use crate as r10_chat_state;

type R10Checkpoint = r10_chat_state::persistence::native::NativeCheckpoint;

fn r10_blob_ref(
    kind: &str,
    bytes: &[u8],
) -> xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
    xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
        kind: kind.into(),
        byte_len: bytes.len() as u64,
        digest: r10_chat_state::persistence::native::digest(bytes),
    }
}

fn r10_put_blob(
    checkpoint: &mut R10Checkpoint,
    kind: &str,
    bytes: Vec<u8>,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
    let reference = r10_blob_ref(kind, &bytes);
    checkpoint
        .blob_kinds
        .insert(reference.digest.clone(), kind.into());
    checkpoint
        .blobs
        .insert(reference.digest.clone(), bytes.into());
    reference
}

fn r10_partition_bytes(checkpoint: &R10Checkpoint, partition: &str) -> u64 {
    checkpoint
        .blobs
        .iter()
        .filter(|(key, _)| {
            let kind = checkpoint.blob_kinds[*key].as_str();
            match partition {
                "source" => matches!(
                    kind,
                    "raw_block"
                        | "partial_input_json"
                        | "producing_binding"
                        | "eligible_schema"
                        | "eligible_snapshot"
                        | "source"
                ),
                "snapshot" => matches!(kind, "snapshot" | "snapshot_body"),
                _ => kind == partition,
            }
        })
        .map(|(_, bytes)| bytes.len() as u64)
        .sum()
}

fn r10_snapshot_body(bytes: usize) -> Vec<u8> {
    let mut body = serde_json::json!({"messages":[],"tools":[],"padding":""});
    let overhead = serde_json::to_vec(&body).unwrap().len();
    body["padding"] = serde_json::json!("x".repeat(bytes - overhead));
    let encoded = serde_json::to_vec(&body).unwrap();
    assert_eq!(encoded.len(), bytes);
    encoded
}

fn r10_snapshot_pair(seed: &R10Checkpoint) -> Vec<R10Checkpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let binding = seed.source.producing_bindings[0].origin_ref.clone();
    let big = r10_snapshot_body(NATIVE_SNAPSHOT_PAYLOAD_BYTES as usize);
    let big_descriptor = NativeSnapshot {
        body: r10_blob_ref("snapshot_body", &big),
        tools: Some(NativeToolsRange {
            offset: 0,
            byte_len: 2,
            digest: r10_chat_state::persistence::native::digest(b"[]"),
        }),
        binding: binding.clone(),
    };
    let mut small_len = (NATIVE_SNAPSHOT_BYTES - NATIVE_SNAPSHOT_PAYLOAD_BYTES - 1024) as usize;
    for _ in 0..8 {
        let small = r10_snapshot_body(small_len);
        let first = seed.with_snapshot(&small, binding.clone()).unwrap();
        let mut second_descriptor = big_descriptor.clone();
        let tools_start = big
            .windows(b"\"tools\":[]".len())
            .position(|window| window == b"\"tools\":[]")
            .unwrap()
            + b"\"tools\":".len();
        second_descriptor.tools.as_mut().unwrap().offset = tools_start as u64;
        let predicted = r10_partition_bytes(&first, "snapshot")
            + big.len() as u64
            + serde_json::to_vec(&second_descriptor).unwrap().len() as u64;
        if predicted == NATIVE_SNAPSHOT_BYTES {
            let second = first.with_snapshot(&big, binding).unwrap();
            assert_eq!(
                r10_partition_bytes(&second, "snapshot"),
                NATIVE_SNAPSHOT_BYTES
            );
            return vec![first, second];
        }
        small_len =
            usize::try_from(small_len as i64 + NATIVE_SNAPSHOT_BYTES as i64 - predicted as i64)
                .unwrap();
    }
    panic!("snapshot fixture sizing did not converge");
}

fn r10_expand_source(checkpoint: &mut R10Checkpoint, target: u64) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let existing = r10_partition_bytes(checkpoint, "source");
    let mut padding = usize::try_from(target - existing - 4096).unwrap();
    for _ in 0..8 {
        let schema = serde_json::to_vec(&serde_json::json!({"type":"object","description":format!("é\n\"\\schema:{}", "x".repeat(padding)),"properties":{}})).unwrap();
        let identity = NativeEligibleSnapshot {
            version: 1,
            namespace_kind: NativeNamespaceKind::Mcp,
            qualified_namespace: "mcp.capacity".into(),
            child_name: "boundary".into(),
            schema: r10_blob_ref("eligible_schema", &schema),
            binding: checkpoint.source.producing_bindings[0].origin_ref.clone(),
        };
        let identity_bytes = serde_json::to_vec(&identity).unwrap();
        let mut source = checkpoint.source.clone();
        source.source_revision += 1;
        source.older_sources.push(checkpoint.record.source.clone());
        source
            .eligible_snapshots
            .push(r10_blob_ref("eligible_snapshot", &identity_bytes));
        let source_bytes = serde_json::to_vec(&source).unwrap();
        let measured = existing
            + schema.len() as u64
            + identity_bytes.len() as u64
            + source_bytes.len() as u64;
        if measured == target {
            r10_put_blob(checkpoint, "eligible_schema", schema);
            r10_put_blob(checkpoint, "eligible_snapshot", identity_bytes);
            checkpoint.record.source = r10_put_blob(checkpoint, "source", source_bytes);
            checkpoint.record.lineage.source_digest = checkpoint.record.source.digest.clone();
            checkpoint.record.lineage.source_revision = source.source_revision;
            checkpoint.source = source;
            return;
        }
        padding = usize::try_from(padding as i64 + target as i64 - measured as i64).unwrap();
    }
    panic!("source fixture sizing did not converge");
}

fn r10_quota_candidate(
    seed: &R10Checkpoint,
    source_bytes: Option<u64>,
    active_bytes: Option<u64>,
    ledger_bytes: Option<u64>,
) -> R10Checkpoint {
    let mut checkpoint = seed.clone();
    checkpoint.record.previous_checkpoint = Some(r10_put_blob(
        &mut checkpoint,
        "checkpoint",
        seed.bytes.to_vec(),
    ));
    checkpoint.record.generation += 1;
    checkpoint.record.high_water = checkpoint.record.generation;
    if let Some(target) = source_bytes {
        r10_expand_source(&mut checkpoint, target);
    }
    if let Some(target) = active_bytes {
        let existing = r10_partition_bytes(&checkpoint, "active");
        checkpoint
            .active
            .loaded_invalidations
            .push("é\n\"\\invalidated:".into());
        let overhead = serde_json::to_vec(&checkpoint.active).unwrap().len() as u64;
        checkpoint
            .active
            .loaded_invalidations
            .last_mut()
            .unwrap()
            .push_str(&"x".repeat((target - existing - overhead) as usize));
        let bytes = serde_json::to_vec(&checkpoint.active).unwrap();
        checkpoint.record.active = r10_put_blob(&mut checkpoint, "active", bytes);
        assert_eq!(r10_partition_bytes(&checkpoint, "active"), target);
    }
    checkpoint.ledger.source_digest = checkpoint.record.source.digest.clone();
    checkpoint.ledger.active_digest = checkpoint.record.active.digest.clone();
    if let Some(target) = ledger_bytes {
        let existing = r10_partition_bytes(&checkpoint, "ledger");
        checkpoint
            .ledger
            .transitions
            .push(serde_json::json!({"reason":"capacity fixture","detail":"é\n\"\\transition:"}));
        let overhead = serde_json::to_vec(&checkpoint.ledger).unwrap().len() as u64;
        checkpoint.ledger.transitions.last_mut().unwrap()["detail"] = serde_json::json!(format!(
            "é\n\"\\transition:{}",
            "x".repeat((target - existing - overhead) as usize)
        ));
    }
    let ledger = serde_json::to_vec(&checkpoint.ledger).unwrap();
    checkpoint.record.ledger = r10_put_blob(&mut checkpoint, "ledger", ledger);
    if let Some(target) = ledger_bytes {
        assert_eq!(r10_partition_bytes(&checkpoint, "ledger"), target);
    }
    checkpoint.record.capacity.clear();
    checkpoint.bytes = serde_json::to_vec(&checkpoint.record).unwrap().into();
    checkpoint
}

fn r10_decode_checkpoint(
    checkpoint: &R10Checkpoint,
) -> Result<
    R10Checkpoint,
    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
> {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    R10Checkpoint::decode(checkpoint.bytes.to_vec(), |reference| {
        checkpoint
            .blobs
            .get(&reference.digest)
            .map(|bytes| bytes.to_vec())
            .ok_or(NativeUnavailable::InvalidReference)
    })
}

fn r10_assert_partition_charges(checkpoint: &R10Checkpoint) {
    for name in ["source", "active", "ledger", "snapshot"] {
        assert_eq!(
            checkpoint.record.capacity[&format!("{name}_bytes")],
            r10_partition_bytes(checkpoint, name),
            "R10 F3: production charges the actual serialized {name} partition"
        );
    }
    let actual_role: u64 = ["source", "active", "ledger", "snapshot"]
        .into_iter()
        .map(|name| r10_partition_bytes(checkpoint, name))
        .sum();
    let reserved = checkpoint.reservation().unwrap();
    for (name, role) in [
        ("current", &reserved.current),
        ("staging", &reserved.staging),
        ("backup", &reserved.backup),
    ] {
        assert_eq!(
            role.bytes().unwrap(),
            actual_role,
            "R10 F3: {name} reserves every actual encoded partition"
        );
        assert_eq!(
            checkpoint.record.capacity[&format!("reserved_{name}_bytes")],
            actual_role
        );
    }
    assert_eq!(
        reserved.validate().unwrap(),
        actual_role * 3
            + xai_grok_sampling_types::conversation::native_search_history::NATIVE_CONTROL_BYTES
    );
}

fn r10_actor_quota_seed() -> R10Checkpoint {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease =
        NativeCaptureLease::issue("mock".into(), "r10-quota".into(), 1, 1, NATIVE_SOURCE_BYTES);
    R10Checkpoint::append(
        None,
        &lease,
        &[std::sync::Arc::new(u2_partial_blocks(1, 1, true))],
        &[],
    )
    .unwrap()
}

fn r10_partition_boundary(partition: &str) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let seed = r10_actor_quota_seed();
    let ceiling = if partition == "active" {
        NATIVE_ACTIVE_BYTES
    } else {
        NATIVE_LEDGER_BYTES
    };
    let build = |extra| {
        r10_quota_candidate(
            &seed,
            None,
            (partition == "active").then_some(ceiling + extra),
            (partition == "ledger").then_some(ceiling + extra),
        )
    };
    let mut fit = build(0);
    fit.seal_capacity()
        .expect("R10 F3: exact serialized partition ceiling fits");
    fit.validate().unwrap();
    let loaded = r10_decode_checkpoint(&fit).unwrap();
    assert_eq!(r10_partition_bytes(&loaded, partition), ceiling);
    r10_assert_partition_charges(&loaded);
    let mut over = build(1);
    assert_eq!(
        over.seal_capacity(),
        Err(NativeUnavailable::Capacity),
        "R10 F3: first serialized byte beyond the {partition} ceiling refuses"
    );
    assert!(
        matches!(
            r10_decode_checkpoint(&over),
            Err(NativeUnavailable::Capacity)
        ),
        "R10 F3: reader independently enforces the {partition} byte ceiling"
    );
}

#[test]
fn native_history_serialized_active_partition_boundary() {
    r10_partition_boundary("active");
}

#[test]
fn native_history_serialized_ledger_partition_boundary() {
    r10_partition_boundary("ledger");
}

#[test]
fn native_history_serialized_three_role_boundary() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let seed = r10_actor_quota_seed();
    let snapshots = r10_snapshot_pair(&seed);
    let seed = snapshots.last().unwrap();
    let mut fit = r10_quota_candidate(
        seed,
        Some(NATIVE_SOURCE_BYTES),
        Some(NATIVE_ACTIVE_BYTES),
        Some(NATIVE_LEDGER_BYTES),
    );
    fit.seal_capacity()
        .expect("R10 F3: simultaneous encoded partition maxima fit their three roles");
    fit.validate().unwrap();
    let loaded = r10_decode_checkpoint(&fit).unwrap();
    r10_assert_partition_charges(&loaded);
    assert_eq!(
        loaded.record.capacity["reserved_lineage_bytes"], NATIVE_LINEAGE_BYTES,
        "R10 F3: real encoded maximum partitions reserve all three roles plus control"
    );
    assert_eq!(
        loaded.reservation().unwrap().current.bytes().unwrap(),
        NATIVE_ROLE_BYTES
    );
    let mut over = r10_quota_candidate(
        seed,
        Some(NATIVE_SOURCE_BYTES),
        Some(NATIVE_ACTIVE_BYTES),
        Some(NATIVE_LEDGER_BYTES + 1),
    );
    assert_eq!(
        over.seal_capacity(),
        Err(NativeUnavailable::Capacity),
        "R10 F3: the first extra serialized byte cannot enter any of the three full roles"
    );
    assert!(matches!(
        r10_decode_checkpoint(&over),
        Err(NativeUnavailable::Capacity)
    ));
}

fn u3_specs_and_inputs() -> (
    Vec<xai_grok_sampling_types::ToolSpec>,
    std::sync::Arc<
        xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
    >,
) {
    use crate::persistence::native::digest;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let schemas = [
        serde_json::json!({"type":"object","description":"Lookup schema retained verbatim","properties":{"query":{"type":"string","default":"account","description":"Exact query"}},"required":["query"],"additionalProperties":false}),
        serde_json::json!({"type":"object","properties":{"url":{"type":"string"},"limit":{"type":"integer","default":7}},"required":["url"],"additionalProperties":false}),
    ];
    let specs: Vec<_> = [
        ("alpha__lookup", "Typed lookup declaration"),
        ("zeta__fetch", "Typed fetch declaration"),
    ]
    .into_iter()
    .zip(schemas)
    .map(
        |((name, description), parameters)| xai_grok_sampling_types::ToolSpec {
            name: name.into(),
            description: Some(description.into()),
            parameters,
            exposure: xai_grok_sampling_types::ToolExposure::Immediate,

            namespace: None,
        },
    )
    .collect();
    let entries = specs
        .iter()
        .enumerate()
        .map(|(position, spec)| {
            let schema = encode_native(&spec.parameters, NATIVE_SOURCE_BYTES).unwrap();
            let (namespace, child) = spec.name.split_once("__").unwrap();
            NativeEligibleEntry::checked(
                position,
                NativeNamespaceKind::Mcp,
                namespace.into(),
                child.into(),
                spec.clone(),
                schema.clone().into(),
                digest(&schema),
            )
            .unwrap()
        })
        .collect();
    let inputs = NativeEligibleInputs::checked(entries, specs.len()).unwrap();
    (specs, std::sync::Arc::new(inputs))
}

fn u3_reference_attempt(
    names: &[&str],
) -> xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let references: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({"type":"tool_reference","tool_name":name}))
        .collect();
    let raw = [
        serde_json::json!({"type":"server_tool_use","id":"srvtoolu_u3","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
        serde_json::json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_u3","content":{"type":"tool_search_tool_search_result","tool_references":references}}),
    ];
    NativeAttemptEvidence {
        attempt: 1,
        admitted: true,
        response_started: true,
        provider_response_id: Some(serde_json::json!("msg_u3")),
        source_stop_reason: Some("end_turn".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: raw
            .into_iter()
            .enumerate()
            .map(|(index, raw)| NativeCapturedBlock {
                wire_index: index as u32,
                arrival_ordinal: index as u64,
                raw: raw.to_string(),
                partial_json: None,
                state: NativeBlockState::ClosedFaithful,
            })
            .collect(),
        usage: std::collections::BTreeMap::from([
            ("input_tokens".into(), serde_json::json!(11)),
            ("output_tokens".into(), serde_json::json!(7)),
        ]),
        messages_metadata: xai_grok_sampling_types::conversation::native_search_history::NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 100,
        failed_block: None,
        view_roles: vec![None, None],
        view_digests: Vec::new(),
    }
}

fn u3_checkpoint(names: &[&str]) -> crate::persistence::native::NativeCheckpoint {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (_, inputs) = u3_specs_and_inputs();
    let lease = NativeCaptureLease::issue(
        "mock".into(),
        "u3-deterministic".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    NativeCheckpoint::append_with_identity(
        None,
        &lease,
        &[std::sync::Arc::new(u3_reference_attempt(names))],
        &[],
        Some(&inputs),
    )
    .unwrap()
}

fn u3_put_value(
    checkpoint: &mut crate::persistence::native::NativeCheckpoint,
    kind: &str,
    value: &serde_json::Value,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
    use crate::persistence::native::digest;
    let bytes = serde_json::to_vec(value).unwrap();
    let reference = xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
        kind: kind.into(),
        byte_len: bytes.len() as u64,
        digest: digest(&bytes),
    };
    checkpoint
        .blobs
        .insert(reference.digest.clone(), bytes.into());
    checkpoint
        .blob_kinds
        .insert(reference.digest.clone(), kind.into());
    reference
}

fn u3_reseal_fixture(
    mut checkpoint: crate::persistence::native::NativeCheckpoint,
) -> crate::persistence::native::NativeCheckpoint {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    assert!(checkpoint.record.previous_checkpoint.is_none());
    checkpoint.blobs.retain(|key, _| {
        !matches!(
            checkpoint.blob_kinds[key].as_str(),
            "source" | "active" | "ledger"
        )
    });
    checkpoint
        .blob_kinds
        .retain(|key, _| checkpoint.blobs.contains_key(key));
    let source = match &checkpoint.identity {
        NativeIdentityExtension::Revision1Unknown => {
            serde_json::to_value(&checkpoint.source).unwrap()
        }
        NativeIdentityExtension::Revision2 {
            eligible_member_links,
            ..
        } => serde_json::to_value(NativeSourceV2::from_parts(
            checkpoint.source.clone(),
            eligible_member_links.clone(),
        ))
        .unwrap(),
    };
    checkpoint.record.source = u3_put_value(&mut checkpoint, "source", &source);
    checkpoint.record.lineage.source_digest = checkpoint.record.source.digest.clone();
    for link in checkpoint
        .ledger
        .accounting
        .iter_mut()
        .chain(&mut checkpoint.active.view_links)
    {
        link.source_digest = checkpoint.record.source.digest.clone();
    }
    if let NativeIdentityExtension::Revision2 {
        eligible_member_accounting,
        ..
    } = &mut checkpoint.identity
    {
        for witness in eligible_member_accounting {
            witness.source_digest = checkpoint.record.source.digest.clone();
        }
    }
    let active = serde_json::to_value(&checkpoint.active).unwrap();
    checkpoint.record.active = u3_put_value(&mut checkpoint, "active", &active);
    checkpoint.ledger.source_digest = checkpoint.record.source.digest.clone();
    checkpoint.ledger.active_digest = checkpoint.record.active.digest.clone();
    let ledger = match &checkpoint.identity {
        NativeIdentityExtension::Revision1Unknown => {
            serde_json::to_value(&checkpoint.ledger).unwrap()
        }
        NativeIdentityExtension::Revision2 {
            eligible_member_accounting,
            ..
        } => serde_json::to_value(NativeLedgerV2::from_parts(
            checkpoint.ledger.clone(),
            eligible_member_accounting.clone(),
        ))
        .unwrap(),
    };
    checkpoint.record.ledger = u3_put_value(&mut checkpoint, "ledger", &ledger);
    checkpoint.bytes = serde_json::to_vec(&checkpoint.record).unwrap().into();
    checkpoint.seal_capacity().unwrap();
    checkpoint
}

fn u3_decode(
    checkpoint: &crate::persistence::native::NativeCheckpoint,
) -> Result<
    crate::persistence::native::NativeCheckpoint,
    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
> {
    crate::persistence::native::NativeCheckpoint::decode(checkpoint.bytes.to_vec(), |reference| {
        checkpoint.blobs.get(&reference.digest).map(|bytes| bytes.to_vec())
            .ok_or(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::InvalidReference)
    })
}

#[tokio::test]
async fn native_identity_companion_reaches_persisted_slot() {
    use crate::persistence::native::NativeAppendAck;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (specs, inputs) = u3_specs_and_inputs();
    let mut config = test_config();
    config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    config.supports_search_tool = true;
    let h = TestHarness::with_config(Vec::new(), config);
    let candidates = crate::NativeToolCandidates::with_mcp_membership(
        specs.clone(),
        specs.iter().map(|spec| spec.name.clone()).collect(),
    )
    .with_native_inputs(Some(inputs.clone()));
    let (request, _) = h
        .handle
        .build_request_with_binding(
            u8_with_entry(candidates),
            None,
            false,
            None,
            "u3-conversation".into(),
            "u3-build".into(),
        )
        .await
        .unwrap();
    let submitted = request.native_eligible_inputs.as_ref().unwrap();
    assert!(submitted.matches_specs(&request.tools));
    assert_eq!(
        submitted
            .entries()
            .iter()
            .map(|entry| (
                entry.namespace_kind(),
                entry.qualified_namespace(),
                entry.child_name(),
                entry.schema_digest()
            ))
            .collect::<Vec<_>>(),
        inputs
            .entries()
            .iter()
            .map(|entry| (
                entry.namespace_kind(),
                entry.qualified_namespace(),
                entry.child_name(),
                entry.schema_digest()
            ))
            .collect::<Vec<_>>()
    );
    let lease = h
        .handle
        .begin_native_capture_with_identity(
            "mock".into(),
            "u3-actor".into(),
            1,
            request.native_eligible_inputs.clone(),
        )
        .await
        .unwrap();
    let attempt = std::sync::Arc::new(u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]));
    assert!(matches!(
        h.handle
            .append_native_evidence(
                "u3-actor".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(attempt.clone())
            )
            .await
            .unwrap(),
        NativeAppendAck::Applied { .. }
    ));
    let checkpoint = h
        .handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let loaded = u3_decode(&checkpoint).unwrap();
    assert_eq!(
        loaded.eligible_members().unwrap(),
        checkpoint.eligible_members().unwrap()
    );
    assert_eq!(loaded.source.eligible_snapshots.len(), 2);
    for (ordinal, link) in loaded.eligible_members().unwrap().iter().enumerate() {
        let NativeEligibleMemberIdentity::Backed { eligible_ref } = &link.identity else {
            panic!("U3 actor must preserve every identity");
        };
        let snapshot: NativeEligibleSnapshot =
            serde_json::from_slice(&loaded.blobs[&eligible_ref.digest]).unwrap();
        assert_eq!(
            (
                snapshot.namespace_kind,
                snapshot.qualified_namespace.as_str(),
                snapshot.child_name.as_str()
            ),
            (
                NativeNamespaceKind::Mcp,
                ["alpha", "zeta"][ordinal],
                ["lookup", "fetch"][ordinal]
            )
        );
        assert_eq!(
            loaded.blobs[&snapshot.schema.digest].as_ref(),
            inputs.entries()[ordinal].schema_bytes()
        );
        assert_eq!(
            snapshot.binding,
            loaded.source.producing_bindings[0].origin_ref
        );
    }
    assert_eq!(
        h.handle
            .append_native_evidence(
                "u3-actor".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(attempt)
            )
            .await
            .unwrap(),
        NativeAppendAck::Unchanged
    );
    h.handle
        .append_native_evidence("u3-actor".into(), lease, NativeEvidenceEvent::End)
        .await
        .unwrap();
    assert_eq!(
        h.handle
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .bytes,
        checkpoint.bytes
    );
    for (request_id, retry) in [("u3-retry-owner", true), ("u3-terminal-owner", false)] {
        let candidates = crate::NativeToolCandidates::with_mcp_membership(
            specs.clone(),
            specs.iter().map(|spec| spec.name.clone()).collect(),
        )
        .with_native_inputs(Some(inputs.clone()));
        let (request, _) = h
            .handle
            .build_request_with_binding(
                u8_with_entry(candidates),
                None,
                false,
                None,
                "u3-owner".into(),
                request_id.into(),
            )
            .await
            .unwrap();
        let weak = std::sync::Arc::downgrade(request.native_eligible_inputs.as_ref().unwrap());
        let lease = h
            .handle
            .begin_native_capture_with_identity(
                "mock".into(),
                request_id.into(),
                1,
                request.native_eligible_inputs.clone(),
            )
            .await
            .unwrap();
        drop(request);
        assert_eq!(
            weak.strong_count(),
            1,
            "the issued actor lease owns the only remaining request envelope"
        );
        let mut partial = u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]);
        partial.status = NativeResponseStatus::PartialTerminal(NativeUnavailable::Fidelity);
        partial.stream_complete = false;
        assert!(matches!(
            h.handle
                .append_native_evidence(
                    request_id.into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(partial))
                )
                .await
                .unwrap(),
            NativeAppendAck::Applied { .. }
        ));
        assert_eq!(
            weak.strong_count(),
            1,
            "a still-live lease must retain identity for another attempt"
        );
        if retry {
            let mut accepted = u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]);
            accepted.attempt = 2;
            assert!(matches!(
                h.handle
                    .append_native_evidence(
                        request_id.into(),
                        lease.clone(),
                        NativeEvidenceEvent::Attempt(std::sync::Arc::new(accepted))
                    )
                    .await
                    .unwrap(),
                NativeAppendAck::Applied { .. }
            ));
            let stored = h
                .handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert!(
                stored
                    .eligible_members()
                    .unwrap()
                    .iter()
                    .rev()
                    .take(2)
                    .all(|link| matches!(
                        link.identity,
                        NativeEligibleMemberIdentity::Backed { .. }
                    ))
            );
        }
        assert_eq!(
            h.handle
                .append_native_evidence(request_id.into(), lease.clone(), NativeEvidenceEvent::End)
                .await
                .unwrap(),
            NativeAppendAck::Released
        );
        h.handle.get_conversation().await;
        assert!(lease.is_finished());
        assert_eq!(
            weak.strong_count(),
            0,
            "U3 End must release the transient envelope after acknowledged terminal evidence without pruning the admitted lease"
        );
    }
}

#[test]
fn native_identity_links_reject_invalid_coordinates_and_charge_each_member() {
    use crate::persistence::native::{NativeCheckpoint, digest};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let base = u3_checkpoint(&["alpha__lookup", "zeta__fetch"]);
    assert_eq!(
        u3_decode(&base).unwrap().eligible_members().unwrap(),
        base.eligible_members().unwrap()
    );
    for fault in [
        "missing",
        "duplicate",
        "swapped",
        "ordinal",
        "occurrence",
        "response",
        "alias",
        "kind",
        "length",
        "digest",
        "binding",
        "schema",
    ] {
        let mut bad = base.clone();
        if matches!(fault, "binding" | "schema") {
            let original = bad.source.eligible_snapshots[1].clone();
            let mut snapshot: serde_json::Value =
                serde_json::from_slice(&bad.blobs[&original.digest]).unwrap();
            if fault == "schema" {
                let other: serde_json::Value =
                    serde_json::from_slice(&bad.blobs[&bad.source.eligible_snapshots[0].digest])
                        .unwrap();
                snapshot["schema"] = other["schema"].clone();
            } else {
                let descriptor = serde_json::json!({"request":"foreign-request","generation":null,"origin":{"status":"Unknown","reason":"offline wrong binding"}});
                let reference = u3_put_value(&mut bad, "producing_binding", &descriptor);
                bad.source.producing_bindings.push(NativeProducingBinding {
                    request: "foreign-request".into(),
                    generation: None,
                    origin: descriptor["origin"].clone(),
                    receipt: None,
                    origin_ref: reference.clone(),
                });
                snapshot["binding"] = serde_json::to_value(reference).unwrap();
            }
            let reference = u3_put_value(&mut bad, "eligible_snapshot", &snapshot);
            bad.source.eligible_snapshots.push(reference.clone());
            let NativeIdentityExtension::Revision2 {
                eligible_member_links,
                ..
            } = &mut bad.identity
            else {
                unreachable!()
            };
            eligible_member_links[1].identity = NativeEligibleMemberIdentity::Backed {
                eligible_ref: reference,
            };
        } else {
            let NativeIdentityExtension::Revision2 {
                eligible_member_links: links,
                ..
            } = &mut bad.identity
            else {
                unreachable!()
            };
            match fault {
                "missing" => {
                    links.pop();
                }
                "duplicate" => links.push(links[1].clone()),
                "swapped" => links.swap(0, 1),
                "ordinal" => links[1].source.submember = Some(2),
                "occurrence" => links[1].source.occurrence = 0,
                "response" => links[1].source.response = 1,
                "alias" => links[1].identity = links[0].identity.clone(),
                "kind" | "length" | "digest" => {
                    let NativeEligibleMemberIdentity::Backed { eligible_ref } =
                        &mut links[1].identity
                    else {
                        unreachable!()
                    };
                    match fault {
                        "kind" => eligible_ref.kind = "raw_block".into(),
                        "length" => eligible_ref.byte_len += 1,
                        _ => eligible_ref.digest = "a".repeat(64),
                    }
                }
                _ => unreachable!(),
            }
        }
        let bad = u3_reseal_fixture(bad);
        assert_eq!(
            digest(&bad.bytes),
            digest(&serde_json::to_vec(&bad.record).unwrap())
        );
        assert!(
            u3_decode(&bad).is_err(),
            "A1 hash-consistent inner fault must refuse: {fault}"
        );
    }
    let mut unknown = base.clone();
    let NativeIdentityExtension::Revision2 {
        eligible_member_links,
        ..
    } = &mut unknown.identity
    else {
        unreachable!()
    };
    eligible_member_links[1].identity = NativeEligibleMemberIdentity::Unavailable {
        reason: NativeUnavailable::UnknownIdentity,
    };
    unknown.source.ordered_blocks[1].eligible_unavailable =
        Some(NativeUnavailable::UnknownIdentity);
    let unknown = u3_reseal_fixture(unknown);
    assert!(matches!(
        u3_decode(&unknown).unwrap().eligible_members().unwrap()[1].identity,
        NativeEligibleMemberIdentity::Unavailable {
            reason: NativeUnavailable::UnknownIdentity
        }
    ));
    for field in [
        "reader_floor",
        "policy_revision",
        "limits_revision",
        "schema_version",
    ] {
        let mut record = serde_json::to_value(&base.record).unwrap();
        record[field] = serde_json::json!(if field == "reader_floor" { 1 } else { 99 });
        assert!(matches!(
            NativeCheckpoint::decode(serde_json::to_vec(&record).unwrap(), |reference| Ok(base
                .blobs[&reference.digest]
                .to_vec())),
            Err(NativeUnavailable::UnsupportedVersion)
        ));
    }
    for partition in ["source", "ledger"] {
        let mut bad = base.clone();
        let reference = if partition == "source" {
            bad.record.source.clone()
        } else {
            bad.record.ledger.clone()
        };
        let mut value: serde_json::Value =
            serde_json::from_slice(&bad.blobs[&reference.digest]).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove(if partition == "source" {
                "eligible_member_links"
            } else {
                "eligible_member_accounting"
            });
        let reference = u3_put_value(&mut bad, partition, &value);
        if partition == "source" {
            bad.record.source = reference;
            bad.record.lineage.source_digest = bad.record.source.digest.clone();
        } else {
            bad.record.ledger = reference;
        }
        bad.bytes = serde_json::to_vec(&bad.record).unwrap().into();
        assert!(
            u3_decode(&bad).is_err(),
            "required v2 {partition} vector cannot default"
        );
    }
    let mut disguise = base.clone();
    let mut source: serde_json::Value =
        serde_json::from_slice(&disguise.blobs[&disguise.record.source.digest]).unwrap();
    source["schema_version"] = serde_json::json!(1);
    disguise.record.schema_version = 1;
    disguise.record.reader_floor = 1;
    disguise.record.source = u3_put_value(&mut disguise, "source", &source);
    disguise.record.lineage.source_digest = disguise.record.source.digest.clone();
    disguise.bytes = serde_json::to_vec(&disguise.record).unwrap().into();
    assert!(
        u3_decode(&disguise).is_err(),
        "v1 cannot disguise v2 fields"
    );
    let (_, inputs) = u3_specs_and_inputs();
    let lease = NativeCaptureLease::issue(
        "mock".into(),
        "u3-deterministic".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let mut legacy = NativeCheckpoint::append(
        None,
        &lease,
        &[std::sync::Arc::new(u3_reference_attempt(&[
            "alpha__lookup",
            "zeta__fetch",
        ]))],
        &[],
    )
    .unwrap();
    for (key, value) in &base.blobs {
        if matches!(
            base.blob_kinds[key].as_str(),
            "eligible_schema" | "eligible_snapshot"
        ) {
            legacy.blobs.insert(key.clone(), value.clone());
            legacy
                .blob_kinds
                .insert(key.clone(), base.blob_kinds[key].clone());
        }
    }
    legacy.source.eligible_snapshots = base.source.eligible_snapshots.clone();
    legacy.source.ordered_blocks[1].eligible_ref = Some(base.source.eligible_snapshots[0].clone());
    let legacy = u3_reseal_fixture(legacy);
    let loaded = u3_decode(&legacy).unwrap();
    assert!(
        loaded
            .eligible_members()
            .unwrap()
            .iter()
            .all(|link| matches!(
                link.identity,
                NativeEligibleMemberIdentity::Unavailable {
                    reason: NativeUnavailable::UnknownIdentity
                }
            ))
    );
    let mut next = u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]);
    next.attempt = 2;
    let migrated = NativeCheckpoint::append_with_identity(
        Some(&loaded),
        &lease,
        &[std::sync::Arc::new(next)],
        &[],
        Some(&inputs),
    )
    .unwrap();
    assert_eq!(
        &migrated.source.ordered_blocks[..2],
        loaded.source.ordered_blocks.as_slice()
    );
    assert_eq!(
        &migrated.ledger.accounting[..2],
        loaded.ledger.accounting.as_slice()
    );
    assert!(
        migrated.eligible_members().unwrap()[..2]
            .iter()
            .all(|link| matches!(
                link.identity,
                NativeEligibleMemberIdentity::Unavailable {
                    reason: NativeUnavailable::UnknownIdentity
                }
            ))
    );
    assert!(
        migrated.eligible_members().unwrap()[2..]
            .iter()
            .all(|link| matches!(link.identity, NativeEligibleMemberIdentity::Backed { .. }))
    );
    assert!(u3_decode(&migrated).is_ok());
    for names in [
        vec![],
        vec!["alpha__lookup"],
        vec!["alpha__lookup", "zeta__fetch"],
        vec!["alpha__lookup", "alpha__lookup"],
    ] {
        let checkpoint = u3_checkpoint(&names);
        assert_eq!(checkpoint.source.ordered_blocks.len(), 2);
        assert_eq!(checkpoint.eligible_members().unwrap().len(), names.len());
        assert_eq!(
            checkpoint.record.capacity["ledger_members"],
            4 + names.len() as u64
        );
        assert_eq!(
            checkpoint.reservation().unwrap().current,
            checkpoint.reservation().unwrap().staging
        );
        assert_eq!(
            checkpoint.reservation().unwrap().staging,
            checkpoint.reservation().unwrap().backup
        );
    }
    let fit = u3_checkpoint(&vec!["alpha__lookup"; 254]);
    assert_eq!(
        fit.ledger.groups[0].members.len() + fit.eligible_members().unwrap().len(),
        NATIVE_GROUP_MEMBERS as usize
    );
    assert!(fit.record.capacity["source_bytes"] < NATIVE_SOURCE_BYTES);
    assert!(fit.record.capacity["ledger_bytes"] < NATIVE_LEDGER_BYTES);
    assert!(matches!(
        NativeCheckpoint::append_with_identity(
            None,
            &lease,
            &[std::sync::Arc::new(u3_reference_attempt(&vec![
                "alpha__lookup";
                255
            ]))],
            &[],
            Some(&inputs)
        ),
        Err(NativeUnavailable::Capacity)
    ));
    let mut ledger_fit = base.clone();
    ledger_fit.ledger.transitions = vec![
        serde_json::json!({});
        (NATIVE_LEDGER_MEMBERS - base.record.capacity["ledger_members"])
            as usize
    ];
    let ledger_fit = u3_reseal_fixture(ledger_fit);
    assert_eq!(
        ledger_fit.record.capacity["ledger_members"],
        NATIVE_LEDGER_MEMBERS
    );
    assert!(u3_decode(&ledger_fit).is_ok());
    let mut over = ledger_fit.clone();
    over.ledger.transitions.push(serde_json::json!({}));
    assert_eq!(over.seal_capacity(), Err(NativeUnavailable::Capacity));
    let links = base.eligible_members().unwrap();
    let NativeIdentityExtension::Revision2 {
        eligible_member_accounting: witnesses,
        ..
    } = &base.identity
    else {
        unreachable!()
    };
    let source_delta = serde_json::to_vec(&links).unwrap().len() as u64 - 2;
    let witness_delta = serde_json::to_vec(witnesses).unwrap().len() as u64 - 2;
    let additional = source_delta + 2 * witness_delta;
    for (budget, fits) in [(additional, true), (additional - 1, false)] {
        let lease =
            NativeCaptureLease::issue("mock".into(), "u3-deterministic".into(), 1, 1, budget);
        let result = NativeCheckpoint::append_with_identity(
            None,
            &lease,
            &[std::sync::Arc::new(u3_reference_attempt(&[
                "alpha__lookup",
                "zeta__fetch",
            ]))],
            &[],
            Some(&inputs),
        );
        assert_eq!(
            result.is_ok(),
            fits,
            "actual link and terminal-copy preflight must respect the issued budget"
        );
        if fits {
            assert_eq!(
                lease.charged().unwrap(),
                additional,
                "each encoded identity link and ledger copy is reserved before growth"
            );
        } else {
            assert!(matches!(result, Err(NativeUnavailable::Capacity)));
        }
    }
    let (specs, inputs) = u3_specs_and_inputs();
    let function = |index: usize, name: &str| serde_json::json!({"type":"function","name":name,"description":specs[index].description,"parameters":specs[index].parameters});
    for (tools, expected) in [
        (
            vec![function(0, "alpha__lookup"), function(1, "zeta__fetch")],
            vec!["lookup", "fetch"],
        ),
        (
            vec![
                serde_json::json!({"type":"namespace","name":"alpha","tools":[function(0, "lookup"),function(0, "lookup")]}),
                serde_json::json!({"type":"namespace","name":"zeta","tools":[function(1, "fetch")]}),
            ],
            vec!["lookup", "lookup", "fetch"],
        ),
        (vec![], vec![]),
    ] {
        let raw = serde_json::json!({"type":"tool_search_output","execution":"server","status":"completed","tools":tools});
        let mut attempt = u3_reference_attempt(&[]);
        attempt.blocks = vec![NativeCapturedBlock {
            wire_index: 0,
            arrival_ordinal: 0,
            raw: raw.to_string(),
            partial_json: None,
            state: NativeBlockState::ClosedFaithful,
        }];
        let lease = NativeCaptureLease::issue(
            "mock".into(),
            "u3-response-shapes".into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let checkpoint = NativeCheckpoint::append_with_identity(
            None,
            &lease,
            &[std::sync::Arc::new(attempt)],
            &[],
            Some(&inputs),
        )
        .unwrap();
        let loaded = u3_decode(&checkpoint).unwrap();
        let names: Vec<_> = loaded
            .eligible_members()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(ordinal, link)| {
                assert_eq!(link.source.submember, Some(ordinal as u64));
                let NativeEligibleMemberIdentity::Backed { eligible_ref } = &link.identity else {
                    panic!("namespace children retain exact typed identity");
                };
                let snapshot: NativeEligibleSnapshot =
                    serde_json::from_slice(&loaded.blobs[&eligible_ref.digest]).unwrap();
                snapshot.child_name
            })
            .collect();
        assert_eq!(names, expected);
        assert_eq!(
            loaded.source.ordered_blocks.len(),
            1,
            "reference expansion never duplicates the raw result"
        );
    }
}

#[tokio::test]
async fn native_primary_resolution_is_owned_idempotent_and_source_preserving() {
    u5a_primary_capacity_controls();
    use crate::persistence::native::{NativeAppendAck, NativePrimaryDecision};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for with_identity in [false, true] {
        let h = TestHarness::with_config(Vec::new(), test_config());
        let (_, inputs) = u3_specs_and_inputs();
        let inputs = with_identity.then_some(inputs);
        for decision in [
            NativePrimaryDecision::Rejected,
            NativePrimaryDecision::Committed,
        ] {
            let request = if decision == NativePrimaryDecision::Rejected {
                "u5a-reject"
            } else {
                "u5a-commit"
            };
            let lease = h
                .handle
                .begin_native_primary_capture("mock".into(), request.into(), 1, inputs.clone())
                .await
                .unwrap();
            let mut attempt = u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]);
            let items: Vec<_> = attempt
                .blocks
                .iter()
                .map(
                    |block| xai_grok_sampling_types::ConversationItem::Discovery {
                        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                            serde_json::from_str(&block.raw).unwrap(),
                        )
                        .unwrap(),
                    },
                )
                .collect();
            attempt.view_roles = vec![Some((0, "Discovery".into())), Some((1, "Discovery".into()))];
            attempt.view_digests = items
                .iter()
                .map(|item| {
                    crate::persistence::native::history_boundary(std::slice::from_ref(item))
                        .unwrap()
                        .digest
                })
                .collect();
            h.handle
                .append_native_evidence(
                    request.into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
                )
                .await
                .unwrap();
            let source_only = h
                .handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert!(
                source_only
                    .active
                    .view_links
                    .iter()
                    .all(|entry| entry.source.producing_binding != request)
            );
            let foreign = NativeCaptureLease::issue(
                "mock".into(),
                request.into(),
                1,
                lease.ordinal(),
                NATIVE_SOURCE_BYTES,
            );
            assert!(
                h.handle
                    .resolve_native_primary(foreign, decision)
                    .await
                    .is_err(),
                "foreign capability cannot resolve another lease"
            );
            h.handle
                .append_native_evidence(request.into(), lease.clone(), NativeEvidenceEvent::End)
                .await
                .unwrap();
            lease.revoke_view();
            if decision == NativePrimaryDecision::Committed {
                for item in &items {
                    h.handle.push_model_output(item.clone());
                }
                h.handle.get_conversation().await;
            }
            assert!(
                matches!(
                    h.handle
                        .resolve_native_primary(lease.clone(), decision)
                        .await
                        .unwrap(),
                    NativeAppendAck::Applied { .. }
                ),
                "normal End is not rejection authority"
            );
            let resolved = h
                .handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert_eq!(resolved.source, source_only.source);
            assert_eq!(resolved.identity, source_only.identity);
            assert_eq!(resolved.record.source, source_only.record.source);
            assert_eq!(resolved.ledger.usage, source_only.ledger.usage);
            assert_eq!(
                resolved.ledger.observations,
                source_only.ledger.observations
            );
            assert_eq!(
                h.handle
                    .resolve_native_primary(lease.clone(), decision)
                    .await
                    .unwrap(),
                NativeAppendAck::Unchanged
            );
            let opposite = if decision == NativePrimaryDecision::Committed {
                NativePrimaryDecision::Rejected
            } else {
                NativePrimaryDecision::Committed
            };
            assert!(
                h.handle
                    .resolve_native_primary(lease, opposite)
                    .await
                    .is_err(),
                "opposite resolution cannot rewrite a completed decision"
            );
            let own: Vec<_> = resolved
                .active
                .view_links
                .iter()
                .filter(|entry| entry.source.producing_binding == request)
                .collect();
            assert_eq!(
                own.len(),
                if decision == NativePrimaryDecision::Committed {
                    2
                } else {
                    0
                },
                "only a committed primary publishes its complete intended mapping"
            );
            assert!(
                resolved
                    .ledger
                    .groups
                    .iter()
                    .all(|group| group.state == "Completed")
            );
            u3_decode(&resolved).unwrap();
            let mut bad = (*resolved).clone();
            bad.ledger.accounting[0].role = "unowned-change".into();
            assert!(
                bad.extends(&source_only).is_err(),
                "non-owned accounting change is rejected by the predecessor validator"
            );
        }
    }
}

fn u5a_primary_capacity_controls() {
    use crate::persistence::native::{
        NativeCheckpoint, NativePrimaryDecision, NativePrimaryPublication, history_boundary,
    };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for with_identity in [false, true] {
        let (_, inputs) = u3_specs_and_inputs();
        let inputs = with_identity.then_some(inputs);
        for empty in [false, true] {
            let mut attempt = u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]);
            if empty {
                attempt.blocks.clear();
            }
            let items: Vec<_> = attempt
                .blocks
                .iter()
                .map(|block| ConversationItem::Discovery {
                    item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                        serde_json::from_str(&block.raw).unwrap(),
                    )
                    .unwrap(),
                })
                .collect();
            attempt.view_roles = items
                .iter()
                .enumerate()
                .map(|(index, _)| Some((index as u64, "Discovery".into())))
                .collect();
            attempt.view_digests = items
                .iter()
                .map(|item| history_boundary(std::slice::from_ref(item)).unwrap().digest)
                .collect();
            let attempt = std::sync::Arc::new(attempt);
            let issue = |budget| {
                NativeCaptureLease::issue("mock".into(), "u5a-capacity".into(), 1, 1, budget)
            };
            let lease = issue(NATIVE_SOURCE_BYTES);
            let legacy = NativeCheckpoint::capture_allocation_with_identity(
                None,
                &lease,
                &[],
                inputs.as_deref(),
            )
            .unwrap();
            let primary =
                NativeCheckpoint::capture_allocation_primary(None, &lease, &[], inputs.as_deref())
                    .unwrap();
            assert!(
                primary.0 < legacy.0 && primary.1 >= legacy.1 && primary.2 > legacy.2,
                "primary probe includes its real pending and both decision encodings without removing old terms"
            );
            let pending = NativeCheckpoint::append_with_publication(
                None,
                &lease,
                std::slice::from_ref(&attempt),
                &[],
                inputs.as_deref(),
                NativePrimaryPublication::Deferred,
                None,
                None,
            )
            .unwrap();
            assert!(pending.active.view_links.is_empty());
            assert!(
                pending
                    .ledger
                    .groups
                    .iter()
                    .all(|group| group.state == "Completed")
            );
            assert!(pending.ledger.lifecycle.waiting_clients.is_empty());
            assert_eq!(pending.ledger.transitions.len(), 1);
            assert_eq!(
                pending.ledger.transitions[0]["primary_resolution"],
                "Pending"
            );
            let reserved = pending.reservation().unwrap();
            assert!(
                pending.record.capacity["terminal_active_bytes"] > 0
                    && pending.record.capacity["terminal_ledger_bytes"] > 0,
                "Pending primary reserves decision copies without LivePending groups, including zero blocks"
            );
            assert_eq!(reserved.current, reserved.staging);
            assert_eq!(reserved.staging, reserved.backup);
            assert_eq!(
                reserved.validate().unwrap(),
                reserved.current.bytes().unwrap() * 3 + NATIVE_CONTROL_BYTES
            );
            let intended = pending
                .pending_primary(&lease, std::slice::from_ref(&attempt), &[])
                .unwrap()
                .unwrap();
            if !empty {
                let wrong = vec![ConversationItem::user("wrong committed response"); items.len()];
                assert!(matches!(
                    pending.resolve_primary(&intended, NativePrimaryDecision::Committed, &wrong),
                    Err(NativeUnavailable::StaleHistory)
                ));
            }
            for decision in [
                NativePrimaryDecision::Committed,
                NativePrimaryDecision::Rejected,
            ] {
                let resolved = pending
                    .resolve_primary(
                        &intended,
                        decision,
                        if decision == NativePrimaryDecision::Committed {
                            &items
                        } else {
                            &[]
                        },
                    )
                    .unwrap();
                assert_eq!(resolved.source, pending.source);
                assert_eq!(resolved.identity, pending.identity);
                assert_eq!(resolved.record.source, pending.record.source);
                assert_eq!(
                    resolved.ledger.accounting.len(),
                    pending.ledger.accounting.len()
                );
                assert_eq!(resolved.ledger.transitions.len(), 1);
                u3_decode(&resolved).unwrap();
                assert!(
                    resolved.record.capacity["active_bytes"] <= reserved.current.active_bytes,
                    "actual primary active partitions fit the predecision reservation"
                );
                assert!(
                    resolved.record.capacity["ledger_bytes"] <= reserved.current.ledger_bytes,
                    "actual primary ledger partitions fit the predecision reservation"
                );
            }
            let exact_charge = lease.charged().unwrap();
            assert!(exact_charge > 0);
            for (budget, fits) in [(exact_charge, true), (exact_charge - 1, false)] {
                let bounded = issue(budget);
                let result = NativeCheckpoint::append_with_publication(
                    None,
                    &bounded,
                    std::slice::from_ref(&attempt),
                    &[],
                    inputs.as_deref(),
                    NativePrimaryPublication::Deferred,
                    None,
                    None,
                );
                assert_eq!(
                    result.is_ok(),
                    fits,
                    "actual primary control and A1 member preflight has an exact last-fit boundary"
                );
                if !fits {
                    assert!(matches!(result, Err(NativeUnavailable::Capacity)));
                }
            }
            if empty {
                let mut full = pending.clone();
                let remaining = NATIVE_LEDGER_MEMBERS - full.record.capacity["ledger_members"];
                full.ledger.transitions.extend(std::iter::repeat_n(
                    serde_json::json!({}),
                    remaining as usize,
                ));
                let full = u3_reseal_fixture(full);
                assert_eq!(
                    full.record.capacity["ledger_members"],
                    NATIVE_LEDGER_MEMBERS
                );
                assert!(full.record.capacity["ledger_bytes"] < NATIVE_LEDGER_BYTES);
                u3_decode(&full).unwrap();
                let mut over = full;
                over.ledger.transitions.push(serde_json::json!({}));
                assert_eq!(
                    over.seal_capacity(),
                    Err(NativeUnavailable::Capacity),
                    "primary-resolution terminal member is charged at the real ledger-member ceiling"
                );
            }
        }
    }
}

/// waj2-U8 transport precondition: a bound build now needs an explicitly
/// captured entry. These fixtures drive the legacy-equivalent route, so they
/// attach Inactive/SendOnly; every assertion stays as written.
fn u8_inactive_entry() -> crate::NativeHistoryEntry {
    crate::NativeHistoryEntry::send_only(
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive,
    )
}

fn u8_with_entry(candidates: crate::NativeToolCandidates) -> crate::NativeToolCandidates {
    candidates
        .with_history_entry(u8_inactive_entry())
        .expect("freshly built candidates carry no entry")
}

#[tokio::test]
async fn native_history_bound_builder_maps_retained_and_request_only_effects() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for persist_reminder in [false, true] {
        let mut items = bound_build_items();
        items.push(ConversationItem::assistant_tool_calls(vec![
            xai_grok_sampling_types::ToolCall {
                namespace: None,
                id: "durable-sentinel-call".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        ]));
        items.push(ConversationItem::tool_result(
            "durable-sentinel-call",
            "DURABLE_SENTINEL".repeat(1000),
        ));
        for index in 0..14 {
            items.push(ConversationItem::user(format!(
                "later ordinary turn {index}"
            )));
        }
        let mut harness = TestHarness::with_config(items, bound_build_rows().0.config);
        harness.handle.record_token_usage(100_000);
        harness.handle.get_conversation().await;
        harness.drain_events();
        harness.drain_persistence();
        let (request, _) = harness
            .handle
            .build_request_with_binding(
                crate::NativeToolCandidates::builtins_only(bound_build_specs())
                    .with_history_entry(crate::NativeHistoryEntry::send_only(
                        NativeHistoryRequirement::Selected,
                    ))
                    .unwrap(),
                Some("request-reminder-input".into()),
                persist_reminder,
                None,
                "mapping-lineage".into(),
                "mapping-request".into(),
            )
            .await
            .unwrap();
        let durable = harness.handle.get_conversation().await;
        let preparation = request.native_bound_preparation.as_ref().unwrap();
        assert_eq!(
            preparation.history(),
            &crate::persistence::native::history_boundary(&durable).unwrap()
        );
        assert_eq!(preparation.mapping().durable(), preparation.history());
        assert_eq!(
            preparation.mapping().send(),
            &crate::persistence::native::history_boundary(&request.items).unwrap()
        );
        assert_ne!(
            preparation.mapping().durable(),
            preparation.mapping().send()
        );
        let sentinel_index = durable.iter().position(|item| matches!(item,
            ConversationItem::ToolResult(result) if result.content.contains("DURABLE_SENTINEL")
        )).unwrap();
        let send_index = preparation
            .mapping()
            .send_for_durable(sentinel_index as u32)
            .unwrap() as usize;
        assert!(
            matches!(&request.items[send_index], ConversationItem::ToolResult(result)
            if result.content.as_ref() == super::request_builder::HARD_CLEAR_PLACEHOLDER)
        );
        let relation = &preparation.mapping().entries()[send_index];
        assert_eq!(relation.durable_index(), Some(sentinel_index as u32));
        assert!(
            relation
                .transforms()
                .contains(&NativeHistoryTransform::PrunedHardClear)
        );
        assert_eq!(
            durable[0].text_content().contains("request-reminder-input"),
            persist_reminder
        );
        assert!(
            request.items[0]
                .text_content()
                .contains("request-reminder-input")
        );
        assert_eq!(
            harness
                .drain_events()
                .iter()
                .filter(|event| matches!(event, ChatStateEvent::ImageBudget { .. }))
                .count(),
            1
        );
        let records = harness.drain_persistence();
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record, PersistenceRecord::ReplaceHistory(_)))
                .count(),
            usize::from(persist_reminder)
        );
        let mut missing = preparation.mapping().entries().to_vec();
        missing.pop();
        assert!(
            NativeHistoryTransformMapping::checked(
                preparation.mapping().durable().clone(),
                preparation.mapping().send().clone(),
                missing,
            )
            .is_err()
        );
        let mut duplicate = preparation.mapping().entries().to_vec();
        duplicate[1] = duplicate[0].clone();
        assert!(
            NativeHistoryTransformMapping::checked(
                preparation.mapping().durable().clone(),
                preparation.mapping().send().clone(),
                duplicate,
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn native_history_actor_missing_entry_refuses_before_integrity_effects() {
    let (mock, mut persistence) = MockChatPersistence::new();
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(Vec::new(), test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(mock),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts::PRODUCTION,
    };
    actor.state.conversation = vec![ConversationItem::assistant_tool_calls(vec![
        xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: "unpaired-before-refusal".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        },
    ])];
    let before = serde_json::to_value(&actor.state.conversation).unwrap();
    let (reply, response) = tokio::sync::oneshot::channel();
    actor
        .handle_command(
            crate::commands::ChatStateCommand::BuildConversationRequestWithBinding {
                tool_candidates: crate::NativeToolCandidates::builtins_only(Vec::new()),
                memory_reminder: Some("must-not-persist".into()),
                persist_memory_reminder: true,
                trace: None,
                conv_id: "missing-entry-lineage".into(),
                req_id: "missing-entry-request".into(),
                reply,
            },
        )
        .await;
    assert!(response.await.is_err());
    assert_eq!(
        serde_json::to_value(&actor.state.conversation).unwrap(),
        before
    );
    assert!(persistence.drain().is_empty());
    assert_eq!(actor.native_build_sequence, 0);
}

/// Base-shaped Inactive twin of
/// `native_history_primary_authority_and_revision_are_checked` (ruling B2 on
/// #36). An Inactive primary is issued no native preparation, so an
/// intervening history change has no commit to go stale: the next Inactive
/// build succeeds with no preparation and no refusal, as at base.
#[tokio::test]
async fn native_history_primary_inactive_twin_has_no_commit_to_go_stale() {
    let mut config = test_config();
    config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    let mut h = TestHarness::with_config(bound_build_items(), config);
    h.handle.get_conversation().await;
    h.drain_events();
    h.drain_persistence();
    let candidates = u8_with_entry(crate::NativeToolCandidates::builtins_only(bound_build_specs()));
    let (request, _) = h
        .handle
        .build_request_with_binding(
            candidates.clone(),
            Some("owning reminder".into()),
            true,
            None,
            "mock".into(),
            "inactive-A".into(),
        )
        .await
        .expect("an Inactive primary builds");
    assert!(request.native_bound_preparation.is_none(), "INACTIVE_ISSUES_NO_PREPARATION");
    h.handle
        .push_user_message_and_ack(ConversationItem::user(
            "intervening complete history change",
        ))
        .await;
    let (rebuilt, _) = h
        .handle
        .build_request_with_binding(
            candidates,
            None,
            false,
            None,
            "mock".into(),
            "inactive-B".into(),
        )
        .await
        .expect("INACTIVE_REBUILD_AFTER_HISTORY_CHANGE_IS_NOT_REFUSED");
    assert!(rebuilt.native_bound_preparation.is_none(), "INACTIVE_REBUILD_ISSUES_NO_PREPARATION");
    assert!(
        serde_json::to_string(&rebuilt.items).unwrap().contains("intervening complete history change"),
        "INACTIVE_REBUILD_SENDS_THE_CURRENT_HISTORY"
    );
}

#[tokio::test]
async fn native_history_primary_authority_and_revision_are_checked() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut config = test_config();
    config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    let mut h = TestHarness::with_config(bound_build_items(), config.clone());
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let domain = NativeReplayDomain {
        backend: config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: config.model.clone(),
        row: config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", config.base_url),
        principal: "nonsecret-unit".into(),
    };
    let guard = h
        .handle
        .register_native_history_owner(
            "mock".into(),
            "owner-run".into(),
            domain.clone(),
            NativeProjectionOwner::OwningPrimary,
            active.clone(),
        )
        .await
        .unwrap();
    assert!(
        h.handle
            .register_native_history_owner(
                "mock".into(),
                "overlap".into(),
                domain.clone(),
                NativeProjectionOwner::OwningPrimary,
                active.clone()
            )
            .await
            .is_err()
    );
    let owner = guard.token();
    let candidates = crate::NativeToolCandidates::builtins_only(bound_build_specs())
        .with_history_entry(crate::NativeHistoryEntry::captured(
            NativeHistoryRequirement::Selected,
            crate::NativeHistoryEntryIntent::OwningPrimary(owner.clone()),
        ))
        .unwrap();
    h.handle.get_conversation().await;
    h.drain_events();
    h.drain_persistence();
    let (request, binding) = h
        .handle
        .build_request_with_binding(
            candidates.clone(),
            Some("owning reminder".into()),
            true,
            None,
            "mock".into(),
            "owned-bound-A".into(),
        )
        .await
        .unwrap();
    let preparation = request.native_bound_preparation.as_ref().unwrap();
    assert!(preparation.seal().unwrap().is_live());
    assert_eq!(preparation.context().unwrap().capture().target, domain);
    assert_eq!(
        preparation.context().unwrap().capture().issued_request,
        "owned-bound-A"
    );
    assert_eq!(
        preparation.history(),
        &crate::persistence::native::history_boundary(&h.handle.get_conversation().await).unwrap()
    );
    assert!(preparation.history_revision().is_some() && preparation.install_generation().is_some());
    assert_eq!(
        h.drain_events()
            .iter()
            .filter(|event| matches!(event, ChatStateEvent::ImageBudget { .. }))
            .count(),
        1
    );
    assert_eq!(
        h.drain_persistence()
            .iter()
            .filter(|record| matches!(record, PersistenceRecord::ReplaceHistory(_)))
            .count(),
        1
    );
    let foreign_issuer = NativeHistoryAuthorityIssuer::default();
    let foreign = crate::NativeHistoryOwnerToken::new(
        foreign_issuer
            .issue_owner(
                NativeHistorySealPurpose::OwningPrimary,
                owner.actor_instance(),
                owner.lineage().into(),
                owner.run(),
            )
            .unwrap(),
    );
    let before = h.handle.get_conversation().await;
    let bad = crate::NativeToolCandidates::builtins_only(Vec::new())
        .with_history_entry(crate::NativeHistoryEntry::captured(
            NativeHistoryRequirement::Selected,
            crate::NativeHistoryEntryIntent::OwningPrimary(foreign),
        ))
        .unwrap();
    assert!(
        h.handle
            .build_request_with_binding(
                bad,
                Some("must not persist".into()),
                true,
                None,
                "mock".into(),
                "foreign-owner".into()
            )
            .await
            .is_none()
    );
    assert_eq!(
        serde_json::to_value(h.handle.get_conversation().await).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    assert!(h.drain_persistence().is_empty());
    let mut b = binding.clone();
    b.config.model = "installed-B".into();
    h.handle.install_transport_binding(b).await.unwrap();
    assert_eq!(
        preparation.context().unwrap().capture().target.model,
        config.model,
        "install B never retargets issued A"
    );
    let route = TargetRoute::new(
        binding.config.api_backend.clone(),
        Boundary::Vertex,
        request.search_admission.unwrap(),
    );
    let refused = h
        .handle
        .commit_native_history_projection(preparation.clone(), request.clone(), route.clone())
        .await;
    assert!(
        matches!(refused, Err(NativeUnavailable::Persistence)),
        "mock/unsupported store never provides a durable readiness certificate"
    );
    let borrowed = h.handle.clone();
    let (send_only, _) = borrowed
        .build_request_with_binding(
            crate::NativeToolCandidates::builtins_only(Vec::new())
                .with_history_entry(crate::NativeHistoryEntry::send_only(
                    NativeHistoryRequirement::Selected,
                ))
                .unwrap(),
            None,
            false,
            None,
            "mock".into(),
            "borrowed-send-only".into(),
        )
        .await
        .unwrap();
    assert!(
        borrowed
            .commit_native_history_projection(
                send_only.native_bound_preparation.unwrap(),
                request.clone(),
                route.clone()
            )
            .await
            .is_err()
    );
    h.handle
        .push_user_message_and_ack(ConversationItem::user(
            "intervening complete history change",
        ))
        .await;
    // Ruling B2 on #36: this commit runs only for a Selected primary
    // (shell turn.rs `native_requirement == Selected` gate before
    // `finalize_native_history_primary`), so r2's split applies. 4771c9f1
    // ("class stale retries": "A race rebuilds from actor memory") returns
    // StaleHistoryRace for a moved history revision. The Inactive twin is
    // native_history_primary_inactive_twin_has_no_commit_to_go_stale.
    assert_eq!(
        h.handle
            .commit_native_history_projection(preparation.clone(), request.clone(), route)
            .await
            .unwrap_err(),
        NativeUnavailable::StaleHistoryRace
    );
    drop(guard);
    assert!(!preparation.seal().unwrap().is_live());
    active.store(false, std::sync::atomic::Ordering::Release);
    assert!(
        h.handle
            .build_request_with_binding(
                candidates,
                None,
                false,
                None,
                "mock".into(),
                "cancelled-owner".into()
            )
            .await
            .is_none()
    );
}

#[tokio::test]
async fn native_history_borrowed_handle_cannot_register_owner() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut config = test_config();
    config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    let h = TestHarness::with_config(Vec::new(), config.clone());
    let borrowed = h.handle.clone();
    let domain = NativeReplayDomain {
        backend: config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: config.model.clone(),
        row: config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", config.base_url),
        principal: "nonsecret-unit".into(),
    };
    let claimed_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let result = borrowed
        .register_native_history_owner(
            "mock".into(),
            "borrowed-not-owning-run".into(),
            domain,
            NativeProjectionOwner::OwningPrimary,
            claimed_active,
        )
        .await;
    assert!(
        result.is_err(),
        "a borrowed handle and caller-authored active flag must never mint this actor's owner capability"
    );
    assert!(h.handle.get_conversation().await.is_empty());
}

fn mss_u3_response_fixture(
    query: usize,
    metadata: usize,
) -> crate::persistence::native::NativeCheckpoint {
    use crate::persistence::native::{NativeCheckpoint, digest};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mss-u3-response".into(),
        "response".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let mut attempt = mss_u3_observed_attempt(1, 2);
    let mut checkpoint =
        NativeCheckpoint::append(None, &lease, &[std::sync::Arc::new(attempt.clone())], &[])
            .unwrap();
    let mut raw: serde_json::Value = serde_json::from_str(&attempt.blocks[0].raw).unwrap();
    raw["input"]["query"] = serde_json::json!("x".repeat(query));
    attempt.blocks[0].raw = raw.to_string();
    attempt
        .usage
        .insert("opaque".into(), serde_json::json!("x".repeat(metadata)));
    let NativeMessagesCapture::Observed {
        observations,
        finalized,
        ..
    } = &mut attempt.messages_metadata
    else {
        unreachable!()
    };
    let NativeMessagesPresence::Value(serde_json::Value::Object(usage)) =
        &mut observations[1].usage
    else {
        unreachable!()
    };
    usage.insert("opaque".into(), serde_json::json!("x".repeat(metadata)));
    let NativeMessagesPresence::Value(serde_json::Value::Object(usage)) = &mut finalized.usage
    else {
        unreachable!()
    };
    usage.insert("opaque".into(), serde_json::json!("x".repeat(metadata)));
    let old = checkpoint.source.ordered_blocks[0].block.clone();
    checkpoint.blobs.remove(&old.digest);
    checkpoint.blob_kinds.remove(&old.digest);
    let bytes = serde_json::to_vec(&raw).unwrap();
    let reference = NativeBlobRef {
        kind: "raw_block".into(),
        byte_len: bytes.len() as u64,
        digest: digest(&bytes),
    };
    checkpoint
        .blobs
        .insert(reference.digest.clone(), bytes.into());
    checkpoint
        .blob_kinds
        .insert(reference.digest.clone(), reference.kind.clone());
    checkpoint.source.ordered_blocks[0].block = reference;
    let old = checkpoint.record.source.clone();
    checkpoint.blobs.remove(&old.digest);
    checkpoint.blob_kinds.remove(&old.digest);
    let bytes = serde_json::to_vec(&NativeSourceV3::from_parts(
        checkpoint.source.clone(),
        Vec::new(),
    ))
    .unwrap();
    checkpoint.record.source = NativeBlobRef {
        kind: "source".into(),
        byte_len: bytes.len() as u64,
        digest: digest(&bytes),
    };
    checkpoint.record.lineage.source_digest = checkpoint.record.source.digest.clone();
    checkpoint
        .blobs
        .insert(checkpoint.record.source.digest.clone(), bytes.into());
    checkpoint
        .blob_kinds
        .insert(checkpoint.record.source.digest.clone(), "source".into());
    checkpoint.ledger.source_digest = checkpoint.record.source.digest.clone();
    checkpoint.ledger.accounting[0].source_digest = checkpoint.record.source.digest.clone();
    checkpoint.ledger.usage[0].observed = attempt.usage.clone();
    checkpoint.ledger.observations[0].digest = digest(&serde_json::to_vec(&attempt).unwrap());
    let NativeMessagesMetadataState::Revision3 {
        messages_response_metadata,
    } = &mut checkpoint.messages_metadata
    else {
        unreachable!()
    };
    messages_response_metadata[0].capture = attempt.messages_metadata;
    let old = checkpoint.record.ledger.clone();
    checkpoint.blobs.remove(&old.digest);
    checkpoint.blob_kinds.remove(&old.digest);
    let bytes = serde_json::to_vec(&NativeLedgerV3::from_parts(
        checkpoint.ledger.clone(),
        Vec::new(),
        messages_response_metadata.clone(),
    ))
    .unwrap();
    checkpoint.record.ledger = NativeBlobRef {
        kind: "ledger".into(),
        byte_len: bytes.len() as u64,
        digest: digest(&bytes),
    };
    checkpoint
        .blobs
        .insert(checkpoint.record.ledger.digest.clone(), bytes.into());
    checkpoint
        .blob_kinds
        .insert(checkpoint.record.ledger.digest.clone(), "ledger".into());
    mss_u3_reseal_response_fixture(&mut checkpoint);
    checkpoint
}

fn mss_u3_reseal_response_fixture(checkpoint: &mut crate::persistence::native::NativeCheckpoint) {
    for _ in 0..8 {
        let reservation = checkpoint.reservation().unwrap();
        let capacity = &mut checkpoint.record.capacity;
        capacity.insert("source_bytes".into(), reservation.current.source_bytes);
        capacity.insert("ledger_bytes".into(), reservation.current.ledger_bytes);
        capacity.insert("control_bytes".into(), checkpoint.bytes.len() as u64);
        capacity.insert(
            "reserved_current_bytes".into(),
            reservation.current.bytes().unwrap(),
        );
        capacity.insert(
            "reserved_staging_bytes".into(),
            reservation.staging.bytes().unwrap(),
        );
        capacity.insert(
            "reserved_backup_bytes".into(),
            reservation.backup.bytes().unwrap(),
        );
        capacity.insert(
            "reserved_lineage_bytes".into(),
            reservation.validate().unwrap(),
        );
        let bytes = serde_json::to_vec(&checkpoint.record).unwrap();
        if bytes.as_slice() == checkpoint.bytes.as_ref() {
            return;
        }
        checkpoint.bytes = bytes.into();
    }
    panic!("MSS response fixture capacity must converge");
}

fn mss_u3_response_encoded_bytes(checkpoint: &crate::persistence::native::NativeCheckpoint) -> u64 {
    use xai_grok_sampling_types::conversation::native_search_history::NativeMessagesMetadataState;
    let NativeMessagesMetadataState::Revision3 {
        messages_response_metadata,
    } = &checkpoint.messages_metadata
    else {
        unreachable!()
    };
    serde_json::to_vec(&checkpoint.source.responses[0])
        .unwrap()
        .len() as u64
        + serde_json::to_vec(&checkpoint.source.ordered_blocks[0])
            .unwrap()
            .len() as u64
        + checkpoint.source.ordered_blocks[0].block.byte_len
        + serde_json::to_vec(&messages_response_metadata[0])
            .unwrap()
            .len() as u64
}

#[test]
fn mss_u3_metadata_response_bytes_are_inclusive_and_charged() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut query = 0usize;
    let mut fit = None;
    for _ in 0..8 {
        let candidate = mss_u3_response_fixture(query, 270_000);
        let used = mss_u3_response_encoded_bytes(&candidate);
        if used == NATIVE_RESPONSE_BYTES {
            fit = Some(candidate);
            break;
        }
        query = usize::try_from(query as i64 + NATIVE_RESPONSE_BYTES as i64 - used as i64).unwrap();
    }
    let fit = fit.expect("MSS_U3_RESPONSE_BYTE_FIXTURE_FITS_EXACTLY");
    assert!(
        mss_u3_decode(&fit).is_ok(),
        "MSS_U3_RESPONSE_METADATA_EXACT_BYTE_CAP"
    );
    let overflow = mss_u3_response_fixture(query + 1, 270_000);
    assert_eq!(
        mss_u3_response_encoded_bytes(&overflow),
        NATIVE_RESPONSE_BYTES + 1
    );
    assert!(
        matches!(mss_u3_decode(&overflow), Err(NativeUnavailable::Capacity)),
        "MSS_U3_RESPONSE_METADATA_PLUS_ONE_BYTE"
    );
}

#[test]
fn mss_u3_metadata_v2_migration_keeps_a1_and_unrecorded_prefix() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (_, inputs) = u3_specs_and_inputs();
    let lease =
        NativeCaptureLease::issue("mss-u3-v2".into(), "old".into(), 1, 1, NATIVE_SOURCE_BYTES);
    let old = NativeCheckpoint::append_with_identity(
        None,
        &lease,
        &[std::sync::Arc::new(u3_reference_attempt(&[
            "alpha__lookup",
            "zeta__fetch",
        ]))],
        &[],
        Some(&inputs),
    )
    .unwrap();
    assert_eq!(
        (
            old.record.schema_version,
            old.record.policy_revision,
            old.record.reader_floor,
            old.record.limits_revision
        ),
        (2, 1, 2, 1)
    );
    let old_read = mss_u3_decode(&old).unwrap();
    assert!(
        matches!(
            old_read.messages_metadata,
            NativeMessagesMetadataState::LegacyUnrecorded
        ),
        "MSS_U3_V2_HAS_NO_METADATA_PROOF"
    );
    let lease = NativeCaptureLease::issue(
        "mss-u3-v2".into(),
        "fresh".into(),
        2,
        2,
        NATIVE_SOURCE_BYTES,
    );
    let next = NativeCheckpoint::append(
        Some(&old),
        &lease,
        &[std::sync::Arc::new(mss_u3_observed_attempt(2, 2))],
        &[],
    )
    .unwrap();
    let wire = mss_u3_ledger_json(&next);
    assert_eq!(
        wire["messages_response_metadata"][0]["capture"],
        serde_json::json!({"LegacyUnrecorded":{"source_schema":2}}),
        "MSS_U3_V2_METADATA_REMAINS_UNRECORDED"
    );
    assert_eq!(
        &next.eligible_members().unwrap()[..2],
        old.eligible_members().unwrap().as_slice()
    );
    for (digest, bytes) in &old.blobs {
        assert_eq!(next.blobs[digest].as_ref(), bytes.as_ref());
    }
    assert_eq!(next.ledger.usage[0], old.ledger.usage[0]);
    assert_eq!(
        (
            next.record.schema_version,
            next.record.policy_revision,
            next.record.reader_floor,
            next.record.limits_revision
        ),
        (3, 1, 3, 2)
    );
    assert!(mss_u3_decode(&next).is_ok());
}

#[test]
fn mss_u3_metadata_preflight_refuses_before_copy_and_prefix_is_immutable() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mss-u3-preflight".into(),
        "base".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let attempts: Vec<_> = (1..=4)
        .map(|attempt| std::sync::Arc::new(mss_u3_observed_attempt(attempt, 4000)))
        .collect();
    let previous = NativeCheckpoint::append(None, &lease, &attempts, &[]).unwrap();
    let original = mss_u3_ledger_json(&previous);
    let used = mss_u3_independent_members(&original);
    let observations = (NATIVE_LEDGER_MEMBERS - used - 5 + 1) as usize;
    let incoming = NativeCaptureLease::issue(
        "mss-u3-preflight".into(),
        "overflow".into(),
        2,
        2,
        NATIVE_SOURCE_BYTES,
    );
    let before = incoming.charged().unwrap();
    assert!(matches!(
        NativeCheckpoint::append(
            Some(&previous),
            &incoming,
            &[std::sync::Arc::new(mss_u3_observed_attempt(
                5,
                observations
            ))],
            &[]
        ),
        Err(NativeUnavailable::Capacity)
    ));
    assert_eq!(
        incoming.charged().unwrap(),
        before,
        "MSS_U3_METADATA_PREFLIGHT_BEFORE_COPY"
    );
    assert_eq!(mss_u3_ledger_json(&previous), original);
    let incoming = NativeCaptureLease::issue(
        "mss-u3-preflight".into(),
        "prefix".into(),
        2,
        2,
        NATIVE_SOURCE_BYTES,
    );
    let mut next = NativeCheckpoint::append(
        Some(&previous),
        &incoming,
        &[std::sync::Arc::new(mss_u3_observed_attempt(5, 2))],
        &[],
    )
    .unwrap();
    let NativeMessagesMetadataState::Revision3 {
        messages_response_metadata,
    } = &mut next.messages_metadata
    else {
        unreachable!()
    };
    messages_response_metadata[0].capture = NativeMessagesCapture::CompatibilityUnrecorded;
    assert!(
        matches!(
            next.extends(&previous),
            Err(NativeUnavailable::InvalidReference)
        ),
        "MSS_U3_IMMUTABLE_METADATA_PREFIX"
    );
}

#[test]
fn mss_u3_metadata_terminal_copy_prices_the_complete_ledger() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mss-u3-copies".into(),
        "pending".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let mut attempt = mss_u3_observed_attempt(1, 2);
    attempt.source_stop_reason = Some("tool_use".into());
    let NativeMessagesCapture::Observed {
        observations,
        finalized,
        ..
    } = &mut attempt.messages_metadata
    else {
        unreachable!()
    };
    observations.last_mut().unwrap().stop_reason =
        NativeMessagesPresence::Value(serde_json::json!("tool_use"));
    finalized.stop_reason = NativeMessagesPresence::Value(serde_json::json!("tool_use"));
    let checkpoint =
        NativeCheckpoint::append(None, &lease, &[std::sync::Arc::new(attempt)], &[]).unwrap();
    let original = mss_u3_ledger_json(&checkpoint);
    let mut terminal = original.clone();
    let group = terminal["groups"][0]["key"].as_str().unwrap().to_owned();
    terminal["groups"][0]["state"] = serde_json::json!("AbandonedPending");
    terminal["lifecycle"]["groups"][&group] = serde_json::json!("AbandonedPending");
    terminal["lifecycle"]["exchanges"]["pending"] = serde_json::json!("Terminal");
    for name in [
        "input_tokens",
        "output_tokens",
        "reasoning_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        terminal["usage"][0]["observed"][name] = serde_json::json!(u64::MAX);
    }
    terminal["usage"][0]["observed"]["cache_creation"] = serde_json::json!({"ephemeral_5m_input_tokens":u64::MAX,"ephemeral_1h_input_tokens":u64::MAX});
    terminal["usage"][0]["outcome"] = serde_json::json!({"PartialTerminal":"Indeterminate"});
    terminal["lifecycle"]["terminal"]["pending:1"] = serde_json::json!({"outcome":"Indeterminate",
        "last_accepted_response":u64::MAX,"observed_bytes":u64::MAX,"failed_block":u32::MAX});
    let expected = serde_json::to_vec(&terminal).unwrap().len() as u64;
    assert_eq!(
        checkpoint.record.capacity["terminal_ledger_bytes"], expected,
        "MSS_U3_TERMINAL_METADATA_COPY_BYTES"
    );
    let reservation = checkpoint.reservation().unwrap();
    for role in [
        &reservation.current,
        &reservation.staging,
        &reservation.backup,
    ] {
        assert_eq!(
            role.ledger_bytes,
            checkpoint.record.capacity["ledger_bytes"] + expected,
            "MSS_U3_ALL_METADATA_PHYSICAL_COPIES"
        );
    }
    assert_eq!(
        checkpoint.record.capacity["ledger_members"],
        mss_u3_independent_members(&terminal),
        "MSS_U3_READER_METADATA_MEMBER_COUNT"
    );
    assert_eq!(
        terminal["messages_response_metadata"],
        original["messages_response_metadata"]
    );
}

fn mss_u3_observed_attempt(
    attempt: u64,
    observations: usize,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut legacy = u2_native_attempt(attempt, format!("mss-u3-{attempt}"));
    legacy.view_roles.clear();
    legacy.view_digests.clear();
    legacy
        .usage
        .insert("output_tokens".into(), serde_json::json!(0));
    let mut wire = serde_json::to_value(legacy).unwrap();
    if wire.get("messages_metadata").is_some() {
        let mut series = Vec::new();
        for ordinal in 0..observations {
            let terminal = ordinal + 1 == observations;
            series.push(serde_json::json!({"ordinal":ordinal,
                "kind":if ordinal == 0 { "MessageStart" } else { "MessageDelta" },
                "terminal":terminal,"usage":{"Value":{"input_tokens":1,"output_tokens":0}},
                "stop_reason":if terminal { serde_json::json!({"Value":"end_turn"}) }
                    else if ordinal == 0 { serde_json::json!("Null") } else { serde_json::json!("Missing") },
                "stop_sequence":"Missing","stop_details":"Missing"}));
        }
        wire["messages_metadata"] = serde_json::json!({"Observed":{"observations":series,
            "finalized":{"usage":{"Value":{"input_tokens":1,"output_tokens":0}},
                "stop_reason":{"Value":"end_turn"},"stop_sequence":"Missing","stop_details":"Missing",
                "terminal_observation":observations-1},"coverage":"Complete"}});
    }
    serde_json::from_value::<NativeAttemptEvidence>(wire).unwrap()
}

fn mss_u3_ledger_json(
    checkpoint: &crate::persistence::native::NativeCheckpoint,
) -> serde_json::Value {
    serde_json::from_slice(&checkpoint.blobs[&checkpoint.record.ledger.digest]).unwrap()
}

fn mss_u3_independent_members(ledger: &serde_json::Value) -> u64 {
    let mut count = 0u64;
    for field in [
        "accounting",
        "usage",
        "observations",
        "transitions",
        "eligible_member_accounting",
    ] {
        count += ledger[field].as_array().map_or(0, Vec::len) as u64;
    }
    count += ledger["lifecycle"]["waiting_clients"]
        .as_array()
        .unwrap()
        .len() as u64;
    count += ledger["lifecycle"]["terminal"].as_object().unwrap().len() as u64;
    for group in ledger["groups"].as_array().unwrap() {
        count += group["duplicate_observations"].as_array().unwrap().len() as u64;
    }
    for entry in ledger
        .get("messages_response_metadata")
        .and_then(serde_json::Value::as_array)
        .expect("MSS_U3_MEMBER_METADATA_REQUIRED")
    {
        count += 1;
        count += entry["capture"]["Observed"]["observations"]
            .as_array()
            .map_or(0, Vec::len) as u64;
    }
    count
}

fn mss_u3_decode(
    checkpoint: &crate::persistence::native::NativeCheckpoint,
) -> Result<
    crate::persistence::native::NativeCheckpoint,
    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
> {
    crate::persistence::native::NativeCheckpoint::decode(checkpoint.bytes.to_vec(), |reference| {
        checkpoint.blobs.get(&reference.digest).map(|bytes| bytes.to_vec())
            .ok_or(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::InvalidReference)
    })
}

#[test]
fn mss_u3_metadata_schema3_migration_is_explicit_and_fail_closed() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mss-u3-migrate".into(),
        "old".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let mut old_attempt = u2_native_attempt(1, "old".into());
    old_attempt.view_roles.clear();
    old_attempt.view_digests.clear();
    let old =
        NativeCheckpoint::append(None, &lease, &[std::sync::Arc::new(old_attempt)], &[]).unwrap();
    let old_bytes = old.bytes.clone();
    assert_eq!(
        (
            old.record.schema_version,
            old.record.policy_revision,
            old.record.reader_floor,
            old.record.limits_revision
        ),
        (1, 1, 1, 1)
    );
    let next_lease = NativeCaptureLease::issue(
        "mss-u3-migrate".into(),
        "fresh".into(),
        2,
        2,
        NATIVE_SOURCE_BYTES,
    );
    let next = NativeCheckpoint::append(
        Some(&old),
        &next_lease,
        &[std::sync::Arc::new(mss_u3_observed_attempt(2, 2))],
        &[],
    )
    .unwrap();
    let ledger = mss_u3_ledger_json(&next);
    let metadata = ledger
        .get("messages_response_metadata")
        .and_then(serde_json::Value::as_array)
        .expect("MSS_U3_LEGACY_MIGRATION_METADATA");
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata[0]["capture"],
        serde_json::json!({"LegacyUnrecorded":{"source_schema":1}})
    );
    assert!(metadata[1]["capture"]["Observed"].is_object());
    assert_eq!(
        (
            next.record.schema_version,
            next.record.policy_revision,
            next.record.reader_floor,
            next.record.limits_revision
        ),
        (3, 1, 3, 2)
    );
    assert_eq!(old.bytes, old_bytes);
    for (digest, bytes) in &old.blobs {
        assert_eq!(next.blobs[digest].as_ref(), bytes.as_ref());
    }
    assert!(mss_u3_decode(&old).is_ok());
    assert!(mss_u3_decode(&next).is_ok());
    for tuple in [(3, 1, 2, 1), (3, 1, 3, 1), (2, 1, 3, 2)] {
        let mut bad = next.clone();
        bad.record.schema_version = tuple.0;
        bad.record.policy_revision = tuple.1;
        bad.record.reader_floor = tuple.2;
        bad.record.limits_revision = tuple.3;
        bad.bytes = serde_json::to_vec(&bad.record).unwrap().into();
        assert!(matches!(
            mss_u3_decode(&bad),
            Err(NativeUnavailable::UnsupportedVersion)
        ));
    }
    for fault in ["missing", "swapped", "foreign-key", "bad-presence"] {
        let mut bad = next.clone();
        let mut ledger = mss_u3_ledger_json(&bad);
        match fault {
            "missing" => {
                ledger
                    .as_object_mut()
                    .unwrap()
                    .remove("messages_response_metadata");
            }
            "swapped" => {
                ledger["messages_response_metadata"]
                    .as_array_mut()
                    .unwrap()
                    .swap(0, 1);
            }
            "foreign-key" => {
                ledger["messages_response_metadata"][1]["key"]["lease"] = serde_json::json!(999);
            }
            "bad-presence" => {
                ledger["messages_response_metadata"][1]["capture"]["Observed"]["observations"][0]
                    ["usage"] = serde_json::json!({"Value":null});
            }
            _ => unreachable!(),
        }
        let bytes = serde_json::to_vec(&ledger).unwrap();
        let digest = crate::persistence::native::digest(&bytes);
        bad.record.ledger.digest = digest.clone();
        bad.record.ledger.byte_len = bytes.len() as u64;
        bad.blobs.insert(digest.clone(), bytes.into());
        bad.blob_kinds.insert(digest, "ledger".into());
        bad.bytes = serde_json::to_vec(&bad.record).unwrap().into();
        assert!(mss_u3_decode(&bad).is_err(), "MSS_U3_STRICT_METADATA_CODEC");
    }
}

#[test]
fn mss_u3_metadata_charges_each_observation_and_preserves_prefix() {
    use crate::persistence::native::NativeCheckpoint;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mss-u3-members".into(),
        "base".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let attempts: Vec<_> = (1..=4)
        .map(|attempt| std::sync::Arc::new(mss_u3_observed_attempt(attempt, 4000)))
        .collect();
    let before = NativeCheckpoint::append(None, &lease, &attempts, &[]).unwrap();
    let original = mss_u3_ledger_json(&before);
    let count = mss_u3_independent_members(&original);
    assert_eq!(
        original["messages_response_metadata"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert!(count < NATIVE_LEDGER_MEMBERS);
    let duplicate = NativeCheckpoint::append(Some(&before), &lease, &attempts, &[]).unwrap();
    assert_eq!(
        mss_u3_ledger_json(&duplicate)["messages_response_metadata"],
        original["messages_response_metadata"]
    );
    let next_lease = NativeCaptureLease::issue(
        "mss-u3-members".into(),
        "fit".into(),
        2,
        2,
        NATIVE_SOURCE_BYTES,
    );
    let observations = usize::try_from(NATIVE_LEDGER_MEMBERS - count - 5).unwrap();
    assert!(observations >= 2);
    let fit = NativeCheckpoint::append(
        Some(&before),
        &next_lease,
        &[std::sync::Arc::new(mss_u3_observed_attempt(
            5,
            observations,
        ))],
        &[],
    )
    .expect("MSS_U3_METADATA_EXACT_FIT");
    let fit_ledger = mss_u3_ledger_json(&fit);
    assert_eq!(
        mss_u3_independent_members(&fit_ledger),
        NATIVE_LEDGER_MEMBERS
    );
    assert_eq!(
        fit_ledger["messages_response_metadata"].as_array().unwrap()[..4],
        original["messages_response_metadata"].as_array().unwrap()[..]
    );
    assert!(
        matches!(
            NativeCheckpoint::append(
                Some(&before),
                &next_lease,
                &[std::sync::Arc::new(mss_u3_observed_attempt(
                    5,
                    observations + 1
                ))],
                &[]
            ),
            Err(NativeUnavailable::Capacity)
        ),
        "MSS_U3_METADATA_PLUS_ONE_REFUSES"
    );
    assert_eq!(mss_u3_ledger_json(&before), original);
}

#[test]
fn mss_u3_metadata_foreign_key_refuses_at_exact_identity_boundary() {
    use crate::persistence::native::{NativeCheckpoint, digest};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = NativeCaptureLease::issue(
        "mss-u3-key".into(),
        "mss-u3-key".into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let checkpoint = NativeCheckpoint::append(
        None,
        &lease,
        &[std::sync::Arc::new(mss_u3_observed_attempt(1, 2))],
        &[],
    )
    .unwrap();
    assert!(mss_u3_decode(&checkpoint).is_ok());
    for field in [
        "request",
        "lease",
        "attempt",
        "response_occurrence",
        "continuation",
    ] {
        let mut bad = checkpoint.clone();
        let mut ledger = mss_u3_ledger_json(&bad);
        let value = &mut ledger["messages_response_metadata"][0]["key"][field];
        *value = if field == "request" {
            serde_json::json!("x".repeat(value.as_str().unwrap().len()))
        } else {
            serde_json::json!(9)
        };
        let bytes = serde_json::to_vec(&ledger).unwrap();
        assert_eq!(bytes.len() as u64, checkpoint.record.ledger.byte_len);
        bad.record.ledger.digest = digest(&bytes);
        bad.blobs
            .insert(bad.record.ledger.digest.clone(), bytes.into());
        bad.blob_kinds
            .insert(bad.record.ledger.digest.clone(), "ledger".into());
        bad.bytes = serde_json::to_vec(&bad.record).unwrap().into();
        assert_eq!(bad.bytes.len(), checkpoint.bytes.len());
        assert!(
            matches!(
                mss_u3_decode(&bad),
                Err(NativeUnavailable::InvalidReference)
            ),
            "MSS_U3_EXACT_METADATA_RESPONSE_KEY"
        );
    }
}

use crate::persistence::native::{
    NativeCheckpoint as S3lCheckpoint, NativePrimaryDecision,
    NativePrimaryPublication as S3lPublication,
};
use s3l_history::{NativeCaptureLease as S3lLease, NativeUnavailable as S3lUnavailable};
use serde_json::{Value as S3lValue, json as s3l_json};
use xai_grok_sampling_types::conversation::native_search_history as s3l_history;
use xai_grok_sampling_types::tool_search::ToolSearchItem as S3lItem;
type S3lAttempt = std::sync::Arc<s3l_history::NativeAttemptEvidence>;

#[derive(Clone, Copy)]
enum S3lProfile {
    Legacy,
    Observed,
}

fn s3l_output_items(attempt: &s3l_history::NativeAttemptEvidence) -> Vec<ConversationItem> {
    attempt
        .blocks
        .iter()
        .map(|block| {
            let raw: S3lValue = serde_json::from_str(&block.raw).unwrap();
            if let Ok(item) = S3lItem::from_wire(raw.clone()) {
                ConversationItem::Discovery { item }
            } else if raw["type"] == "tool_use" {
                ConversationItem::assistant_tool_calls(vec![
                    xai_grok_sampling_types::conversation::ToolCall {
                        namespace: None,
                        id: raw["id"].as_str().unwrap().into(),
                        name: raw["name"].as_str().unwrap().into(),
                        arguments: raw["input"].to_string().into(),
                    },
                ])
            } else {
                ConversationItem::assistant(raw["text"].as_str().unwrap())
            }
        })
        .collect()
}

fn s3l_attempt(profile: S3lProfile, number: u64, stop: &str, raw: Vec<S3lValue>) -> S3lAttempt {
    use NativeMessagesPresence::Value as Present;
    use s3l_history::*;
    let mut attempt = match profile {
        S3lProfile::Legacy => u2_native_attempt(number, "S3L".into()),
        S3lProfile::Observed => mss_u3_observed_attempt(number, 2),
    };
    attempt.source_stop_reason = Some(stop.into());
    if let NativeMessagesCapture::Observed {
        observations,
        finalized,
        ..
    } = &mut attempt.messages_metadata
    {
        observations.last_mut().unwrap().stop_reason = Present(s3l_json!(stop));
        finalized.stop_reason = Present(s3l_json!(stop));
    }
    attempt.blocks = raw
        .into_iter()
        .enumerate()
        .map(|(index, raw)| NativeCapturedBlock {
            wire_index: index as u32,
            arrival_ordinal: index as u64,
            raw: raw.to_string(),
            partial_json: None,
            state: NativeBlockState::ClosedFaithful,
        })
        .collect();
    use crate::persistence::native::history_boundary;
    attempt.view_digests.clear();
    attempt.view_roles.clear();
    for (index, item) in s3l_output_items(&attempt).iter().enumerate() {
        let role = match item {
            ConversationItem::Discovery { .. } => "Discovery",
            ConversationItem::Assistant(a) if !a.tool_calls.is_empty() => "Client",
            _ => "Text",
        };
        attempt
            .view_digests
            .push(history_boundary(std::slice::from_ref(item)).unwrap().digest);
        attempt.view_roles.push(Some((index as u64, role.into())));
    }
    std::sync::Arc::new(attempt)
}

fn s3l_lease(request: &str, ordinal: u64) -> S3lLease {
    use s3l_history::NATIVE_SOURCE_BYTES as BYTES;
    S3lLease::issue("mock".into(), request.into(), ordinal, ordinal, BYTES)
}

fn s3l_base(
    profile: S3lProfile,
    clients: &[&str],
) -> (S3lCheckpoint, Vec<ConversationItem>, S3lAttempt) {
    let mut raw = vec![
        s3l_json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
    ];
    raw.extend(
        clients
            .iter()
            .map(|id| s3l_json!({"type":"tool_use","id":id,"name":"alpha__lookup","input":{}})),
    );
    raw.push(s3l_json!({"type":"text","text":"mixed handoff"}));
    let attempt = s3l_attempt(profile, 1, "tool_use", raw);
    let before = S3lCheckpoint::append_with_publication(
        None,
        &s3l_lease("r1", 1),
        std::slice::from_ref(&attempt),
        &[],
        None,
        S3lPublication::Legacy,
        None,
        None,
    )
    .unwrap();
    let mut items = s3l_output_items(&attempt);
    items.push(ConversationItem::tool_result("c1", "result"));
    (before, items, attempt)
}

fn s3l_result(profile: S3lProfile) -> S3lAttempt {
    s3l_attempt(
        profile,
        1,
        "end_turn",
        vec![
            s3l_json!({"type":"tool_search_tool_result","tool_use_id":"s1","content":{"type":"tool_search_tool_search_result","tool_references":[]}}),
            s3l_json!({"type":"text","text":"result complete"}),
        ],
    )
}

fn s3l_capture(
    previous: &S3lCheckpoint,
    lease: &S3lLease,
    attempt: &S3lAttempt,
    items: &[ConversationItem],
    publication: S3lPublication,
) -> Result<S3lCheckpoint, S3lUnavailable> {
    S3lCheckpoint::append_with_publication(
        Some(previous),
        lease,
        std::slice::from_ref(attempt),
        items,
        None,
        publication,
        None,
        None,
    )
}

fn s3l_reseal(mut checkpoint: S3lCheckpoint) -> S3lCheckpoint {
    use s3l_history::*;
    if let NativeMessagesMetadataState::Revision3 {
        messages_response_metadata,
    } = &checkpoint.messages_metadata
    {
        let NativeIdentityExtension::Revision2 {
            eligible_member_accounting,
            ..
        } = &checkpoint.identity
        else {
            unreachable!()
        };
        let ledger = serde_json::to_value(NativeLedgerV3::from_parts(
            checkpoint.ledger.clone(),
            eligible_member_accounting.clone(),
            messages_response_metadata.clone(),
        ))
        .unwrap();
        checkpoint.record.ledger = u3_put_value(&mut checkpoint, "ledger", &ledger);
        checkpoint.bytes = serde_json::to_vec(&checkpoint.record).unwrap().into();
        checkpoint.seal_capacity().unwrap();
        checkpoint
    } else {
        u3_reseal_fixture(checkpoint)
    }
}

fn s3l_expected_join(
    before: &S3lCheckpoint,
    after: &S3lCheckpoint,
) -> Vec<s3l_history::NativeGroupRecord> {
    let mut expected = before.ledger.groups.clone();
    let group = expected
        .iter_mut()
        .find(|g| g.validated_join.as_deref() == Some("s1"))
        .unwrap();
    let result = &after.source.ordered_blocks[before.source.ordered_blocks.len()].coordinates;
    group.members.push(result.clone());
    group.state = "Completed".into();
    expected
}

fn s3l_no_join(
    before: &S3lCheckpoint,
    attempt: &S3lAttempt,
    items: &[ConversationItem],
    request: &str,
    leg: &str,
) {
    use S3lPublication::Legacy;
    use s3l_history::NativeResponseStatus::Accepted;
    use s3l_history::*;
    let lease = s3l_lease(request, before.source.producing_bindings.len() as u64 + 1);
    let after = s3l_capture(before, &lease, attempt, items, Legacy).expect(leg);
    let members = after.source.ordered_blocks[before.source.ordered_blocks.len()..]
        .iter()
        .filter(|block| {
            let raw: S3lValue = serde_json::from_slice(&after.blobs[&block.block.digest]).unwrap();
            raw["type"] == "tool_search_tool_result"
        })
        .map(|block| block.coordinates.clone())
        .collect::<Vec<_>>();
    let state = if attempt.status == Accepted
        && attempt.source_stop_reason.as_deref() == Some("tool_use")
    {
        "LivePending"
    } else {
        "AbandonedPending"
    };
    let key = format!(
        "{}:{}:{}:0",
        lease.request(),
        lease.ordinal(),
        attempt.attempt
    );
    let mut expected = before.ledger.groups.clone();
    expected.push(serde_json::from_value(s3l_json!({"key":key,"family":"Messages","execution":"server",
        "origin_ref":after.source.producing_bindings.last().unwrap().origin_ref,"validated_join":"s1","keyless_server_fifo":false,
        "members":members,"duplicate_observations":[],"state":state})).unwrap());
    let mut lifecycle = before.ledger.lifecycle.clone();
    lifecycle.groups.insert(key, state.into());
    lifecycle.exchanges.insert(
        request.into(),
        if state == "LivePending" {
            "LiveBound"
        } else {
            "Terminal"
        }
        .into(),
    );
    if state == "AbandonedPending" {
        let last = after
            .source
            .responses
            .iter()
            .rev()
            .find(|r| r.status == Accepted)
            .map(|r| r.occurrence);
        let reason = if let NativeResponseStatus::PartialTerminal(reason) = attempt.status {
            reason
        } else {
            NativeUnavailable::Incomplete
        };
        lifecycle.terminal.insert(format!("{}:{}", lease.request(), attempt.attempt), serde_json::from_value(s3l_json!({"outcome":reason,
            "last_accepted_response":last,"observed_bytes":attempt.observed_bytes,"failed_block":attempt.failed_block})).unwrap());
    }
    assert_eq!(after.ledger.groups, expected, "{leg}: per-attempt groups");
    assert_eq!(after.ledger.lifecycle, lifecycle, "{leg}: entire lifecycle");
}
#[test]
fn native_capture_joins_continuation_result_to_live_group() {
    use S3lPublication::{Deferred, Legacy};
    use s3l_history::*;
    for profile in [S3lProfile::Legacy, S3lProfile::Observed] {
        let capture = |base: &S3lCheckpoint,
                       lease: &S3lLease,
                       attempt: &S3lAttempt,
                       items: &[ConversationItem]| {
            s3l_capture(base, lease, attempt, items, Legacy).unwrap()
        };
        let (base, items, r1) = s3l_base(profile, &["c1"]);
        let result = s3l_result(profile);
        let joined = capture(&base, &s3l_lease("r2", 2), &result, &items);
        let mut twin_base = base.clone();
        twin_base.ledger.lifecycle.waiting_clients[0].delivery = "Unavailable".into();
        let twin = capture(&s3l_reseal(twin_base), &s3l_lease("r2", 2), &result, &items);
        let mut provenance = joined.ledger.clone();
        provenance.groups = twin.ledger.groups.clone();
        provenance.lifecycle = twin.ledger.lifecycle.clone();
        assert_eq!(provenance, twin.ledger, "C-1 (a) provenance");
        assert_eq!(joined.source, twin.source);
        assert_eq!(joined.identity, twin.identity);
        assert_eq!(joined.messages_metadata, twin.messages_metadata);
        for tail in [
            {
                let mut tail = items.clone();
                tail.push(ConversationItem::user("steer"));
                tail
            },
            items[..items.len() - 1].to_vec(),
        ] {
            s3l_no_join(&base, &result, &tail, "r2", "C-1 (b) inexact tail");
        }
        let (two, missing, _) = s3l_base(profile, &["c1", "c2"]);
        s3l_no_join(&two, &result, &missing, "r2", "C-1 (b) missing");
        let r1b = s3l_attempt(
            profile,
            1,
            "tool_use",
            vec![
                s3l_json!({"type":"server_tool_use","id":"s2","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
                s3l_json!({"type":"tool_search_tool_result","tool_use_id":"s2","content":{"type":"tool_search_tool_search_result","tool_references":[]}}),
                s3l_json!({"type":"tool_use","id":"c2","name":"alpha__lookup","input":{}}),
            ],
        );
        let middle = capture(&base, &s3l_lease("r1b", 2), &r1b, &items);
        let mut middle_items = items.clone();
        middle_items.extend(s3l_output_items(&r1b));
        middle_items.push(ConversationItem::tool_result("c2", "result c2"));
        s3l_no_join(&middle, &result, &middle_items, "r2", "C-1 (c) adjacency");
        let r1_lease = s3l_lease("r1", 1);
        let pending = S3lCheckpoint::append_with_publication(
            None,
            &r1_lease,
            std::slice::from_ref(&r1),
            &[],
            None,
            Deferred,
            None,
            None,
        )
        .unwrap();
        let intent = pending
            .pending_primary(&r1_lease, std::slice::from_ref(&r1), &[])
            .unwrap()
            .unwrap();
        let abandoned = pending
            .resolve_primary(&intent, NativePrimaryDecision::Rejected, &[])
            .unwrap();
        s3l_no_join(&abandoned, &result, &items, "r2", "C-1 (d) abandoned");
        let raw: S3lValue = serde_json::from_str(&result.blocks[0].raw).unwrap();
        let duplicate = s3l_attempt(profile, 1, "end_turn", vec![raw.clone(), raw]);
        s3l_no_join(&base, &duplicate, &items, "r2", "C-1 (e) duplicate");
        if joined.ledger.groups == s3l_expected_join(&base, &joined) {
            let mut later_items = items.clone();
            later_items.extend(s3l_output_items(&result));
            later_items.push(ConversationItem::user("later request"));
            s3l_no_join(&joined, &result, &later_items, "r3", "C-1 (e) rejoin");
        }
        let empty = s3l_attempt(
            profile,
            1,
            "end_turn",
            vec![s3l_json!({"type":"text","text":"no earlier server call"})],
        );
        let prior = s3l_output_items(&empty);
        let empty = S3lCheckpoint::append_with_publication(
            None,
            &s3l_lease("before-call", 1),
            &[empty],
            &[],
            None,
            Legacy,
            None,
            None,
        )
        .unwrap();
        s3l_no_join(&empty, &result, &prior, "r2", "C-1 (f) no call");
        let mut partial = (*result).clone();
        partial.status = NativeResponseStatus::PartialTerminal(NativeUnavailable::Cancelled);
        partial.stream_complete = false;
        if let NativeMessagesCapture::Observed { coverage, .. } = &mut partial.messages_metadata {
            *coverage = NativeMessagesCoverage::Partial {
                reason: NativeUnavailable::Cancelled,
            };
        }
        s3l_no_join(
            &base,
            &std::sync::Arc::new(partial),
            &items,
            "r2",
            "C-1 (g) partial attempt",
        );
        let expected = s3l_expected_join(&base, &joined);
        assert_eq!(joined.ledger.groups, expected, "C-1 (a) joined group");
        let mut lifecycle = base.ledger.lifecycle.clone();
        lifecycle.groups = expected
            .iter()
            .map(|g| (g.key.clone(), g.state.clone()))
            .collect();
        lifecycle.exchanges.insert("r2".into(), "Terminal".into());
        assert_eq!(joined.ledger.lifecycle, lifecycle, "C-1 (a) lifecycle");
    }
}
#[test]
fn native_continuation_join_is_monotonic_across_checkpoints() {
    use S3lPublication::{Deferred, Legacy};
    use s3l_history::*;
    let profile = S3lProfile::Observed;
    let (base, items, _) = s3l_base(profile, &["c1"]);
    let result = s3l_result(profile);
    let lease = s3l_lease("r2", 2);
    let joined = s3l_capture(&base, &lease, &result, &items, Legacy).unwrap();
    let expected = s3l_expected_join(&base, &joined);
    assert_eq!(joined.extends(&base), Ok(()));
    assert_eq!(joined.validate(), Ok(()));
    let reread = mss_u3_decode(&joined).unwrap();
    assert_eq!(reread.ledger.groups, joined.ledger.groups, "C-2 (c) reload");
    assert_eq!(reread.ledger.lifecycle, joined.ledger.lifecycle);
    if joined.ledger.groups == expected {
        let text = s3l_attempt(
            profile,
            1,
            "end_turn",
            vec![s3l_json!({"type":"text","text":"successor"})],
        );
        let mut successor_items = items.clone();
        successor_items.extend(s3l_output_items(&result));
        let successor = s3l_capture(
            &joined,
            &s3l_lease("r3", 3),
            &text,
            &successor_items,
            Legacy,
        )
        .unwrap();
        for fault in ["reopen", "drop-result", "abandon"] {
            let mut bad = successor.clone();
            match fault {
                "reopen" => bad.ledger.groups[0].state = "LivePending".into(),
                "drop-result" => {
                    bad.ledger.groups[0].members.pop();
                }
                "abandon" => bad.ledger.groups[0].state = "AbandonedPending".into(),
                _ => unreachable!(),
            }
            bad.ledger.lifecycle.groups.insert(
                bad.ledger.groups[0].key.clone(),
                bad.ledger.groups[0].state.clone(),
            );
            let bad = s3l_reseal(bad);
            assert_eq!(
                bad.extends(&joined),
                Err(NativeUnavailable::InvalidReference),
                "C-2 (b) {fault} is refused"
            );
        }
    }
    let lease = s3l_lease("r2", 2);
    let pending = s3l_capture(&base, &lease, &result, &items, Deferred).unwrap();
    let intent = pending
        .pending_primary(&lease, std::slice::from_ref(&result), &items)
        .unwrap()
        .unwrap();
    let mut committed_items = items.clone();
    committed_items.extend(s3l_output_items(&result));
    let rejected = pending
        .resolve_primary(&intent, NativePrimaryDecision::Rejected, &items)
        .unwrap();
    let committed = pending
        .resolve_primary(&intent, NativePrimaryDecision::Committed, &committed_items)
        .unwrap();
    assert_eq!(rejected.validate(), Ok(()));
    assert_eq!(committed.validate(), Ok(()));
    assert_eq!(
        (
            joined.ledger.groups,
            rejected.ledger.groups,
            committed.ledger.groups
        ),
        (expected.clone(), expected.clone(), expected),
        "C-2 (a), (d) completion"
    );
    assert_eq!(
        rejected.ledger.lifecycle.terminal["r2:1"].outcome,
        NativeUnavailable::Cancelled
    );
    assert!(
        committed
            .active
            .view_links
            .iter()
            .any(|link| link.source.producing_binding == "r2")
    );
}
#[test]
fn native_continuation_join_preflight_matches_capture_at_last_fit() {
    use S3lPublication::Legacy;
    use s3l_history::*;
    let seeds = (1..=4)
        .map(|attempt| std::sync::Arc::new(mss_u3_observed_attempt(attempt, 4000)))
        .collect::<Vec<_>>();
    let prefix = S3lCheckpoint::append_with_publication(
        None,
        &s3l_lease("seed", 1),
        &seeds,
        &[],
        None,
        Legacy,
        None,
        None,
    )
    .unwrap();
    let (_, items, call) = s3l_base(S3lProfile::Observed, &["c1"]);
    let base = s3l_capture(&prefix, &s3l_lease("r1", 2), &call, &[], Legacy).unwrap();
    let before = mss_u3_independent_members(&mss_u3_ledger_json(&base));
    let r = base.record.capacity["ledger_members"] - before;
    assert_eq!(r, 1, "OD-4 reserves r1's LiveBound call row");
    let mut result = (*s3l_result(S3lProfile::Observed)).clone();
    let observations = NATIVE_LEDGER_MEMBERS - before - r - result.blocks.len() as u64 - 2 - 1;
    result.messages_metadata = mss_u3_observed_attempt(1, observations as usize).messages_metadata;
    let result = std::sync::Arc::new(result);
    eprintln!("S3L-C3 before={before} r={r} observations={observations}");
    let fit = s3l_capture(&base, &s3l_lease("r2", 3), &result, &items, Legacy)
        .expect("C-3 leg 1 reserved-count last fit must be accepted");
    let real = mss_u3_independent_members(&mss_u3_ledger_json(&fit));
    let reserved = fit.record.capacity["ledger_members"];
    assert_eq!(real, NATIVE_LEDGER_MEMBERS - r, "C-3 leg 1 real count");
    assert_eq!(reserved, NATIVE_LEDGER_MEMBERS, "C-3 leg 1 reserved count");
    assert_eq!(fit.ledger.groups, s3l_expected_join(&base, &fit));
    eprintln!("S3L-C3 leg=1 real={real} reserved={reserved} joined=true");
    for extra in [1, 2] {
        let leg = extra + 1;
        let mut over = (*result).clone();
        over.messages_metadata =
            mss_u3_observed_attempt(1, observations as usize + extra).messages_metadata;
        let over = std::sync::Arc::new(over);
        let lease = s3l_lease("r2", 3);
        let charged = lease.charged().unwrap();
        let refusal = s3l_capture(&base, &lease, &over, &items, Legacy).err();
        let after = lease.charged().unwrap();
        eprintln!(
            "S3L-C3 leg={leg} charged_before={charged} charged_after={after} refusal={refusal:?}"
        );
        assert_eq!(
            refusal,
            Some(NativeUnavailable::Capacity),
            "C-3 leg {leg} overflow"
        );
        if extra == 1 {
            assert!(
                after > charged,
                "C-3 leg 2 reservation-only overflow charges preflight"
            );
        } else {
            assert_eq!(
                after, charged,
                "C-3 leg 3 real overflow refuses before copy"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// kp-port-b cancel transition (apex add30 A(b), formal r3A conditions).
// ---------------------------------------------------------------------------

use crate::persistence::native::NativeCancelResolution as KpbResolution;

/// A Committed Deferred primary whose response holds `raw` (stop tool_use).
fn kpb_committed(raw: Vec<S3lValue>) -> (S3lCheckpoint, Vec<ConversationItem>, S3lAttempt) {
    let attempt = s3l_attempt(S3lProfile::Observed, 1, "tool_use", raw);
    let lease = s3l_lease("r1", 1);
    let pending = S3lCheckpoint::append_with_publication(
        None,
        &lease,
        std::slice::from_ref(&attempt),
        &[],
        None,
        S3lPublication::Deferred,
        None,
        None,
    )
    .unwrap();
    let intent = pending
        .pending_primary(&lease, std::slice::from_ref(&attempt), &[])
        .unwrap()
        .unwrap();
    let items = s3l_output_items(&attempt);
    let committed = pending
        .resolve_primary(&intent, NativePrimaryDecision::Committed, &items)
        .unwrap();
    (committed, items, attempt)
}

fn kpb_live() -> (S3lCheckpoint, Vec<ConversationItem>, S3lAttempt) {
    kpb_committed(vec![
        s3l_json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
        s3l_json!({"type":"tool_use","id":"c1","name":"alpha__lookup","input":{}}),
    ])
}

fn kpb_completed() -> (S3lCheckpoint, Vec<ConversationItem>, S3lAttempt) {
    kpb_committed(vec![
        s3l_json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
        s3l_json!({"type":"tool_search_tool_result","tool_use_id":"s1","content":{"type":"tool_search_tool_search_result","tool_references":[]}}),
        s3l_json!({"type":"tool_use","id":"c1","name":"alpha__lookup","input":{}}),
    ])
}

fn kpb_states(checkpoint: &S3lCheckpoint) -> Vec<String> {
    checkpoint.ledger.groups.iter().map(|group| group.state.clone()).collect()
}

fn kpb_deliveries(checkpoint: &S3lCheckpoint) -> Vec<String> {
    checkpoint
        .ledger
        .lifecycle
        .waiting_clients
        .iter()
        .map(|waiting| waiting.delivery.clone())
        .collect()
}

fn kpb_cancel_count(checkpoint: &S3lCheckpoint) -> usize {
    checkpoint
        .ledger
        .transitions
        .iter()
        .filter(|value| value.get("cancel_resolution").is_some())
        .count()
}

#[test]
fn kp_port_b_c3_cancel_marker_copies_the_rejected_arm() {
    let (base, items, attempt) = kpb_live();
    assert!(kpb_states(&base).contains(&"LivePending".to_string()), "fixture is LivePending");
    assert_eq!(kpb_deliveries(&base), vec!["Waiting".to_string()]);
    let next = base
        .cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items)
        .unwrap()
        .expect("a LivePending Committed response is cancelled");
    let occurrence = base.source.responses.last().unwrap().occurrence;
    let marker = &next.ledger.lifecycle.terminal["r1:1"];
    assert_eq!(marker.outcome, S3lUnavailable::Cancelled);
    assert_eq!(marker.last_accepted_response, Some(occurrence));
    assert_eq!(marker.observed_bytes, attempt.observed_bytes);
    assert_eq!(marker.failed_block, None);
    assert_eq!(next.active.loaded_invalidations, base.active.loaded_invalidations);
    assert!(!kpb_states(&next).contains(&"LivePending".to_string()));
    assert!(kpb_states(&next).contains(&"AbandonedPending".to_string()));
    assert_eq!(kpb_deliveries(&next), vec!["Unavailable".to_string()]);
    assert_eq!(next.ledger.lifecycle.exchanges["r1"], "Terminal");
    let record = next.ledger.transitions.last().unwrap();
    assert_eq!(
        record,
        &s3l_json!({"cancel_resolution":"UserCancelled","request":"r1","lease":1,"attempt":1,"clients":["c1"]})
    );
    assert_eq!(next.record.generation, base.record.generation + 1);
    assert_eq!(next.extends(&base), Ok(()));
    assert_eq!(next.validate(), Ok(()));
    let reread = mss_u3_decode(&next).unwrap();
    assert_eq!(reread.ledger.lifecycle, next.ledger.lifecycle, "the cancel survives decode");
    // Byte-for-byte the Rejected arm's effects on the same response.
    let lease = s3l_lease("r1", 1);
    let pending = S3lCheckpoint::append_with_publication(
        None,
        &lease,
        std::slice::from_ref(&attempt),
        &[],
        None,
        S3lPublication::Deferred,
        None,
        None,
    )
    .unwrap();
    let intent = pending
        .pending_primary(&lease, std::slice::from_ref(&attempt), &[])
        .unwrap()
        .unwrap();
    let rejected = pending
        .resolve_primary(&intent, NativePrimaryDecision::Rejected, &[])
        .unwrap();
    assert_eq!(next.ledger.lifecycle, rejected.ledger.lifecycle, "same lifecycle as Rejected");
    assert_eq!(next.ledger.groups, rejected.ledger.groups, "same groups as Rejected");
}

#[test]
fn kp_port_b_c4_cancel_is_idempotent() {
    let (base, items, _) = kpb_live();
    let next = base
        .cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items)
        .unwrap()
        .unwrap();
    let again = next
        .cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items)
        .unwrap();
    assert!(again.is_none(), "a second cancel finds no Waiting id and writes no generation");
    assert_eq!(kpb_cancel_count(&next), 1);
}

#[test]
fn kp_port_b_c6_cancel_without_a_live_pending_group_is_a_strict_no_op() {
    let (base, items, _) = kpb_completed();
    assert!(!kpb_states(&base).contains(&"LivePending".to_string()));
    assert_eq!(kpb_deliveries(&base), vec!["Waiting".to_string()]);
    let outcome = base
        .cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items)
        .unwrap();
    assert!(outcome.is_none(), "Completed groups: no generation, no marker, no flip");
    let (live, items, _) = kpb_live();
    assert!(
        live.cancel_clients(&["not-a-client".into()], KpbResolution::UserCancelled, &items)
            .unwrap()
            .is_none(),
        "an id that is no Waiting client is a no-op"
    );
}

#[test]
fn kp_port_b_c7_validator_refuses_forged_cancel_edits() {
    let (base, items, _) = kpb_live();
    let next = base
        .cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items)
        .unwrap()
        .unwrap();
    assert_eq!(next.extends(&base), Ok(()));
    let mut bare = next.clone();
    bare.ledger.transitions.pop();
    assert_eq!(
        bare.extends(&base),
        Err(S3lUnavailable::InvalidReference),
        "a LivePending->AbandonedPending edit with no cancel record is refused"
    );
    let mut wrong_clients = next.clone();
    *wrong_clients.ledger.transitions.last_mut().unwrap() =
        s3l_json!({"cancel_resolution":"UserCancelled","request":"r1","lease":1,"attempt":1,"clients":["zz"]});
    assert_eq!(wrong_clients.extends(&base), Err(S3lUnavailable::InvalidReference));
    let mut wrong_attempt = next.clone();
    *wrong_attempt.ledger.transitions.last_mut().unwrap() =
        s3l_json!({"cancel_resolution":"UserCancelled","request":"r1","lease":1,"attempt":9,"clients":["c1"]});
    assert_eq!(wrong_attempt.extends(&base), Err(S3lUnavailable::InvalidReference));
    let mut no_live = base.clone();
    for group in &mut no_live.ledger.groups {
        group.state = "AbandonedPending".into();
        no_live
            .ledger
            .lifecycle
            .groups
            .insert(group.key.clone(), group.state.clone());
    }
    assert_eq!(
        next.extends(&no_live),
        Err(S3lUnavailable::InvalidReference),
        "a cancel record naming a response with no LivePending group is refused"
    );
    let mut extra = next.clone();
    extra.ledger.lifecycle.exchanges.insert("r9".into(), "Terminal".into());
    assert_eq!(
        extra.extends(&base),
        Err(S3lUnavailable::InvalidReference),
        "the generation is exactly the record's effects"
    );
}

#[derive(Clone, Default)]
struct KpbDisk {
    checkpoint: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<S3lCheckpoint>>>>,
    log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    /// The on-disk chat history as the fake persistence actor applies it.
    history: std::sync::Arc<std::sync::Mutex<Vec<ConversationItem>>>,
    /// Inject a failed native generation write (I/O, disk, lock timeout).
    fail_native: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Hold native acks unanswered (a write that never acknowledges).
    hold_native: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Inject a failed native read (the bootstrap leaves native unavailable).
    fail_read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Advertise the acked guarded replace for plain-path rewrites (n15 split).
    acked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Lose ordinary history replaces and fail the acked rewrite (n15 split).
    fail_replace: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Hold history rewrites and reconcile reads unanswered (n15 split, LATE).
    hold_rewrite: std::sync::Arc<std::sync::atomic::AtomicBool>,
    held_rewrites: std::sync::Arc<
        std::sync::Mutex<
            Vec<(
                crate::persistence::native::NativeHistoryRewrite,
                tokio::sync::oneshot::Sender<Result<(), S3lUnavailable>>,
            )>,
        >,
    >,
    /// Hold the native read unanswered (a read that never returns).
    hold_read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Reconcile reads held unanswered by `hold_rewrite` (n15 split, LATE).
    held_reconcile_reads: std::sync::Arc<
        std::sync::Mutex<
            Vec<
                tokio::sync::oneshot::Sender<
                    Result<crate::persistence::native::NativeReconcileRead, S3lUnavailable>,
                >,
            >,
        >,
    >,
    held_reads: std::sync::Arc<
        std::sync::Mutex<
            Vec<
                tokio::sync::oneshot::Sender<
                    Result<crate::persistence::native::NativeRead, S3lUnavailable>,
                >,
            >,
        >,
    >,
    /// Apply native writes to the disk but hold their acknowledgements (written, never acked).
    apply_then_hold: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Hold native writes before they reach the disk until `release_deferred` applies them.
    defer_native: std::sync::Arc<std::sync::atomic::AtomicBool>,
    deferred: std::sync::Arc<
        std::sync::Mutex<
            Vec<(
                crate::persistence::native::NativeWrite,
                tokio::sync::oneshot::Sender<
                    Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
                >,
            )>,
        >,
    >,
    held: std::sync::Arc<
        std::sync::Mutex<
            Vec<
                tokio::sync::oneshot::Sender<
                    Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
                >,
            >,
        >,
    >,
    /// The pre-strip copy of the chat file the mock storage keeps (kp-wedge item 6, ruling A).
    backup: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    /// Fail the durable pre-strip copy (a strip-flavor rewrite is then refused).
    fail_backup: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Fail every reconcile read (the read after an unacknowledged rewrite cannot answer).
    fail_reconcile_read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Model authority.json the way the jsonl storage keeps it (kp-wedge): an ordinary write
    /// publishes a legacy head (`NativeGenerationAuthority`), a read of a non-compound
    /// checkpoint carries that head's digest (jsonl `native_generation_sync`), and a compound
    /// rewrite CASes `previous_authority_digest` against it and publishes its own commit.
    legacy_heads: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Digest of the modelled authority.json (`None`: absent or not modelled).
    authority: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

/// Encoded bytes of the legacy head the jsonl storage publishes for an ordinary write of
/// `checkpoint` (jsonl `persist_native_generation_and_ack`).
fn kpb_legacy_head_bytes(checkpoint: &S3lCheckpoint, transaction: &str) -> Vec<u8> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let authority = NativeGenerationAuthority {
        schema_version: checkpoint.record.schema_version,
        lineage: checkpoint.record.lineage.id.clone(),
        high_water: checkpoint.record.high_water,
        checkpoint: NativeBlobRef {
            kind: "checkpoint".into(),
            byte_len: checkpoint.bytes.len() as u64,
            digest: crate::persistence::native::digest(&checkpoint.bytes),
        },
        transaction: transaction.into(),
    };
    encode_native(&authority, NATIVE_CONTROL_BYTES).unwrap()
}

/// Digest of the legacy head the jsonl storage publishes for an ordinary write of `checkpoint`
/// (jsonl `persist_native_generation_and_ack`: lineage, high water, checkpoint ref, transaction).
fn kpb_legacy_head_digest(checkpoint: &S3lCheckpoint, transaction: &str) -> String {
    crate::persistence::native::digest(&kpb_legacy_head_bytes(checkpoint, transaction))
}

impl KpbDisk {
    /// `with`, plus a legacy head over `checkpoint` (a non-compound session as the jsonl storage
    /// holds it).
    fn with_legacy_head(checkpoint: &S3lCheckpoint) -> Self {
        let disk = Self::with(checkpoint);
        disk.legacy_heads.store(true, std::sync::atomic::Ordering::SeqCst);
        *disk.authority.lock().unwrap() = Some(kpb_legacy_head_digest(checkpoint, "kpb-legacy"));
        disk
    }
    /// The stored checkpoint as a read returns it: a non-compound one carries the legacy head's
    /// digest as its authority digest and anchor, as jsonl `native_generation_sync` sets them.
    fn read_checkpoint(&self) -> Option<std::sync::Arc<S3lCheckpoint>> {
        let stored = self.checkpoint.lock().unwrap().clone();
        if !self.legacy_heads.load(std::sync::atomic::Ordering::SeqCst) {
            return stored;
        }
        stored.map(|checkpoint| {
            if checkpoint.compound_lineage {
                return checkpoint;
            }
            let mut read = (*checkpoint).clone();
            read.authority_digest = self.authority.lock().unwrap().clone();
            read.legacy_anchor = self.authority.lock().unwrap().clone();
            std::sync::Arc::new(read)
        })
    }
    fn with(checkpoint: &S3lCheckpoint) -> Self {
        let disk = Self::default();
        *disk.checkpoint.lock().unwrap() = Some(std::sync::Arc::new(checkpoint.clone()));
        disk
    }
    fn log(&self) -> Vec<&'static str> {
        self.log.lock().unwrap().clone()
    }
    fn stored(&self) -> std::sync::Arc<S3lCheckpoint> {
        self.checkpoint.lock().unwrap().clone().unwrap()
    }
    /// Apply a history rewrite the way the storage commits it.
    fn apply_rewrite(&self, rewrite: &crate::persistence::native::NativeHistoryRewrite) {
        *self.history.lock().unwrap() =
            crate::persistence::native::strict_history_jsonl(&rewrite.image_bytes).unwrap();
        if let Some(write) = &rewrite.write {
            *self.checkpoint.lock().unwrap() = Some(write.checkpoint.clone());
            if self.legacy_heads.load(std::sync::atomic::Ordering::SeqCst) {
                *self.authority.lock().unwrap() =
                    Some(crate::persistence::native::digest(&write.authority_bytes));
            }
        }
    }
    /// The held rewrites land after every deadline passed; nobody is told.
    fn land_held_rewrites(&self) {
        for (rewrite, _ack) in self.held_rewrites.lock().unwrap().drain(..) {
            self.apply_rewrite(&rewrite);
        }
    }
}

struct KpbPersistence(KpbDisk);

impl crate::ChatPersistence for KpbPersistence {
    fn persist_message(&mut self, item: &ConversationItem) {
        self.0.log.lock().unwrap().push("m");
        self.0.history.lock().unwrap().push(item.clone());
    }
    fn persist_working_directory_switch_and_ack(
        &mut self,
        _: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        let (_, rx) = tokio::sync::oneshot::channel();
        rx
    }
    fn replace_history(&mut self, items: &[ConversationItem]) {
        self.0.log.lock().unwrap().push("h");
        if self.0.fail_replace.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        *self.0.history.lock().unwrap() = items.to_vec();
    }
    fn acked_history_rewrites(&self) -> bool {
        self.0.acked.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn persist_native_rewrite_and_ack(
        &mut self,
        rewrite: crate::persistence::native::NativeHistoryRewrite,
    ) -> tokio::sync::oneshot::Receiver<Result<(), S3lUnavailable>> {
        use std::sync::atomic::Ordering::SeqCst;
        self.0.log.lock().unwrap().push("rw");
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.0.hold_rewrite.load(SeqCst) {
            self.0.held_rewrites.lock().unwrap().push((rewrite, tx));
            return rx;
        }
        if self.0.fail_replace.load(SeqCst) {
            let _ = tx.send(Err(S3lUnavailable::Persistence));
            return rx;
        }
        if rewrite.pre_strip_backup {
            if self.0.fail_backup.load(SeqCst) {
                // jsonl durable_pre_strip_backup: refused before any write.
                let _ = tx.send(Err(S3lUnavailable::BackupNotDurable));
                return rx;
            }
            let mut backup = self.0.backup.lock().unwrap();
            if backup.is_none() {
                *backup = Some(
                    crate::persistence::native::history_jsonl(&self.0.history.lock().unwrap())
                        .unwrap(),
                );
            }
        }
        if let Some(write) = &rewrite.write
            && self.0.legacy_heads.load(SeqCst)
            && *self.0.authority.lock().unwrap() != write.commit.previous_authority_digest
        {
            // jsonl persist_native_rewrite_and_ack: the CAS on the authority memory knows.
            let _ = tx.send(Err(S3lUnavailable::StaleHistory));
            return rx;
        }
        self.0.apply_rewrite(&rewrite);
        let _ = tx.send(Ok(()));
        rx
    }
    fn read_native_reconcile(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeReconcileRead, S3lUnavailable>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.0.hold_rewrite.load(std::sync::atomic::Ordering::SeqCst) {
            self.0.held_reconcile_reads.lock().unwrap().push(tx);
            return rx;
        }
        if self.0.fail_reconcile_read.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = tx.send(Err(S3lUnavailable::Persistence));
            return rx;
        }
        let chat = crate::persistence::native::history_jsonl(&self.0.history.lock().unwrap())
            .unwrap();
        let _ = tx.send(Ok(crate::persistence::native::NativeReconcileRead {
            authority: None,
            chat: chat.into(),
        }));
        rx
    }
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        // The strip-flavor bypass as the storage runs it today (kp-wedge item 6): the history
        // lock, then the chat file, with no authority, `before` or pin check.
        self.0.log.lock().unwrap().push("s");
        *self.0.history.lock().unwrap() = items.to_vec();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(()));
        rx
    }
    fn flush(&mut self) {}
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeRead, S3lUnavailable>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        use std::sync::atomic::Ordering::SeqCst;
        if self.0.hold_read.load(SeqCst)
            || ((self.0.hold_native.load(SeqCst) || self.0.apply_then_hold.load(SeqCst))
                && !self.0.held.lock().unwrap().is_empty())
            || (self.0.defer_native.load(SeqCst) && !self.0.deferred.lock().unwrap().is_empty())
        {
            self.0.held_reads.lock().unwrap().push(tx);
            return rx;
        }
        if self.0.fail_read.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = tx.send(Err(S3lUnavailable::Persistence));
            return rx;
        }
        let _ = tx.send(Ok(crate::persistence::native::NativeRead {
            lineage: "mock".into(),
            checkpoint: self.0.read_checkpoint(),
        }));
        rx
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        self.0.log.lock().unwrap().push("k");
        self.0.native_write(write)
    }
    fn persist_native_checkpoint_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
        _pending: crate::persistence::native::NativePendingProtection,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        self.0.log.lock().unwrap().push("kc");
        self.0.native_write(write)
    }
}

impl KpbDisk {
    /// Let the deferred writes reach the disk now, as a slow disk finally finishes them. Their
    /// requesters may be gone; the acknowledgements go nowhere then.
    fn release_deferred(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.defer_native.store(false, SeqCst);
        for (write, tx) in std::mem::take(&mut *self.deferred.lock().unwrap()) {
            let mut stored = self.checkpoint.lock().unwrap();
            let result = if stored.as_ref().map_or(0, |c| c.record.generation)
                != write.previous_generation
            {
                Err(S3lUnavailable::StaleHistory)
            } else {
                let ack = crate::persistence::native::NativeAppendAck::Applied {
                    generation: write.checkpoint.record.generation,
                    digest: crate::persistence::native::digest(&write.checkpoint.bytes),
                };
                *stored = Some(write.checkpoint);
                Ok(ack)
            };
            let _ = tx.send(result);
        }
    }
    fn native_write(
        &self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        use std::sync::atomic::Ordering::SeqCst;
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.hold_native.load(SeqCst) {
            self.held.lock().unwrap().push(tx);
            return rx;
        }
        if self.defer_native.load(SeqCst) {
            self.deferred.lock().unwrap().push((write, tx));
            return rx;
        }
        if self.fail_native.load(SeqCst) {
            let _ = tx.send(Err(S3lUnavailable::Persistence));
            return rx;
        }
        let mut stored = self.checkpoint.lock().unwrap();
        let result = if stored.as_ref().map_or(0, |c| c.record.generation) != write.previous_generation {
            Err(S3lUnavailable::StaleHistory)
        } else {
            let ack = crate::persistence::native::NativeAppendAck::Applied {
                generation: write.checkpoint.record.generation,
                digest: crate::persistence::native::digest(&write.checkpoint.bytes),
            };
            if self.legacy_heads.load(SeqCst) {
                *self.authority.lock().unwrap() = (!write.checkpoint.compound_lineage)
                    .then(|| kpb_legacy_head_digest(&write.checkpoint, &write.transaction));
            }
            *stored = Some(write.checkpoint);
            Ok(ack)
        };
        if self.apply_then_hold.load(SeqCst) {
            self.held.lock().unwrap().push(tx);
            return rx;
        }
        let _ = tx.send(result);
        rx
    }
}

/// A chat-state actor over `disk`, built from `conversation` exactly as a
/// reload is (`ChatState::new` repairs dangling calls), then bootstrapped.
async fn kpb_actor(conversation: Vec<ConversationItem>, disk: &KpbDisk) -> ChatStateActor {
    kpb_actor_with(conversation, disk, test_config()).await
}

async fn kpb_actor_with(
    conversation: Vec<ConversationItem>,
    disk: &KpbDisk,
    config: SamplingConfig,
) -> ChatStateActor {
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(conversation, config),
        pruning_config: Default::default(),
        persistence: Box::new(KpbPersistence(disk.clone())),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts::PRODUCTION,
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.bootstrap_native_history().await;
    actor
}

/// `kpb_actor_with`, but the bootstrap load pass is held by the test-only
/// switch-off override (the pre-Q1 default), so the Selected owner
/// registration pass is the one that runs. The override is cleared after the
/// bootstrap; `ChatState::new` stamps either way (øp Q2).
async fn kpb_actor_held(
    conversation: Vec<ConversationItem>,
    disk: &KpbDisk,
    config: SamplingConfig,
) -> ChatStateActor {
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(conversation, config),
        pruning_config: Default::default(),
        persistence: Box::new(KpbPersistence(disk.clone())),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts::PRODUCTION,
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.state.native.cancel_writes_in_inactive_override = Some(false);
    actor.bootstrap_native_history().await;
    actor.state.native.cancel_writes_in_inactive_override = None;
    actor
}

/// An in-session actor: the conversation is installed without the load repair.
async fn kpb_session(items: &[ConversationItem], disk: &KpbDisk) -> ChatStateActor {
    let mut actor = kpb_actor(Vec::new(), disk).await;
    actor.state.conversation = items.to_vec();
    assert_eq!(
        actor.state.native.checkpoint.as_ref().unwrap().matches_history(&actor.state.conversation),
        Ok(())
    );
    actor.state.native.unavailable = None;
    disk.log.lock().unwrap().clear();
    actor
}

fn kpb_selected(actor: &mut ChatStateActor) {
    actor.state.native.last_bound_requirement = Some(
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
    );
}

#[tokio::test]
async fn kp_port_b_cancel_writes_the_checkpoint_before_the_repaired_history() {
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    actor.push_user_message(ConversationItem::user("next prompt"));
    let log = disk.log();
    let k = log.iter().position(|e| *e == "k").expect("the cancel transition is written");
    let h = log.iter().position(|e| *e == "h").expect("the repaired history is written");
    assert!(k < h, "formal condition 1: checkpoint before history, log={log:?}");
    actor.settle_native_cancel_ack().await;
    assert_eq!(actor.state.native.unavailable, None);
    let stored = disk.stored();
    assert!(!kpb_states(&stored).contains(&"LivePending".to_string()));
    assert_eq!(kpb_deliveries(&stored), vec!["Unavailable".to_string()]);
    assert_eq!(stored.record.generation, actor.state.native.checkpoint.as_ref().unwrap().record.generation);
    assert_eq!(
        actor.state.native.checkpoint.as_ref().unwrap().matches_history(&actor.state.conversation),
        Ok(()),
        "the flipped checkpoint still matches the repaired history"
    );
    // c4 at the actor: a second repair point writes nothing.
    disk.log.lock().unwrap().clear();
    actor.push_user_message(ConversationItem::user("another prompt"));
    assert!(!disk.log().contains(&"k"), "idempotent: no second generation");
}

#[tokio::test]
async fn kp_port_b_harness_halt_records_a_harness_halted_cancel() {
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    actor.repair_dangling_after_harness_halt("kpb", HashMap::new());
    actor.settle_native_cancel_ack().await;
    let stored = disk.stored();
    assert_eq!(
        stored.ledger.transitions.last().unwrap()["cancel_resolution"],
        "HarnessHalted"
    );
    assert!(!kpb_states(&stored).contains(&"LivePending".to_string()));
}

/// øp Q1 (2026-12-01 14:16 ET): the switch is on, so a cancel with no bound
/// build or an Inactive one writes the transition. The `Some(false)` row is the
/// test-only override standing in for the old held default.
#[tokio::test]
async fn kp_port_b_q1_switch_on_writes_for_an_inactive_cancel() {
    assert!(
        crate::persistence::native::NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE,
        "øp Q1: the cancel transition writes in Inactive"
    );
    let (base, items, _) = kpb_live();
    for (requirement, switch, expect_write) in [
        (None, None, true),
        (
            Some(xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive),
            None,
            true,
        ),
        (
            Some(xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive),
            Some(false),
            false,
        ),
    ] {
        let disk = KpbDisk::with(&base);
        let mut actor = kpb_session(&items, &disk).await;
        actor.state.native.last_bound_requirement = requirement;
        actor.state.native.cancel_writes_in_inactive_override = switch;
        actor.push_user_message(ConversationItem::user("next prompt"));
        assert_eq!(disk.log().contains(&"k"), expect_write, "{requirement:?} switch={switch:?}");
        assert_eq!(
            kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
            !expect_write,
            "{requirement:?} switch={switch:?}"
        );
    }
}

#[tokio::test]
async fn kp_port_b_switch_on_writes_for_an_inactive_cancel() {
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    actor.state.native.last_bound_requirement = Some(
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive,
    );
    actor.state.native.cancel_writes_in_inactive_override = Some(true);
    actor.push_user_message(ConversationItem::user("next prompt"));
    assert!(disk.log().contains(&"k"), "switch on: an Inactive cancel writes");
    assert!(!kpb_states(&disk.stored()).contains(&"LivePending".to_string()));
}

fn kpb_reload_clean(actor: &mut ChatStateActor, leg: &str) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    actor.push_user_message(ConversationItem::user("next prompt after reload"));
    let checkpoint = actor.state.native.checkpoint.clone().unwrap();
    assert!(
        !kpb_states(&checkpoint).contains(&"LivePending".to_string())
            && kpb_states(&checkpoint).contains(&"AbandonedPending".to_string()),
        "{leg}: ReloadNotStuck, states={:?}",
        kpb_states(&checkpoint)
    );
    assert_eq!(
        checkpoint.ledger.lifecycle.terminal["r1:1"].outcome,
        NativeUnavailable::Cancelled,
        "{leg}: marker"
    );
    assert!(
        kpb_deliveries(&checkpoint).iter().all(|d| d != "Waiting"),
        "{leg}: NoSynthReplay, no Waiting client can ContinueOriginal the synthetic result"
    );
    let context = native_pending_context(
        &checkpoint.source,
        &checkpoint.ledger,
        &actor.state.conversation,
    );
    assert!(matches!(context.next, NativeNextInput::Results { .. }), "{leg}: the tail is Results");
    let occurrence = checkpoint.source.responses.last().unwrap().occurrence;
    assert!(
        native_cancelled_results_tail(occurrence, "r1", &checkpoint.ledger, &context.next),
        "{leg}: the abandoned arm admits the cancelled tail (OmitSendOnly)"
    );
    assert_eq!(checkpoint.matches_history(&actor.state.conversation), Ok(()), "{leg}: history");
    assert_eq!(actor.state.native.unavailable, None, "{leg}: native stays available");
}

#[tokio::test]
async fn kp_port_b_c5_reload_after_a_crash_between_the_two_writes() {
    let (base, items, _) = kpb_live();
    // Window k-then-crash: the transition landed, the repaired history did not.
    let flipped = base
        .cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items)
        .unwrap()
        .unwrap();
    let disk = KpbDisk::with(&flipped);
    let mut actor = kpb_actor(items.clone(), &disk).await;
    assert!(
        actor.state.native.load_repaired.is_empty(),
        "øp Q1: the bootstrap pass evaluated c1 (NoTarget) and cleared it"
    );
    assert!(!disk.log().contains(&"k"), "nothing left to write");
    kpb_reload_clean(&mut actor, "k landed");
    // Window crash-before-k, bootstrap held (the test-only switch-off
    // override): the load pass at the Selected owner registration applies the
    // cancel for the load-repaired id.
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_actor_held(items.clone(), &disk, test_config()).await;
    assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()]);
    assert!(
        kpb_states(actor.state.native.checkpoint.as_ref().unwrap()).contains(&"LivePending".to_string()),
        "a held bootstrap writes nothing"
    );
    actor.apply_native_load_cancels(true);
    actor.settle_native_cancel_ack().await;
    assert!(disk.log().contains(&"k"), "the load pass writes the transition");
    kpb_reload_clean(&mut actor, "nothing landed");
    // øp Q1, switch on: the bootstrap pass applies it with no owner.
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_actor(items.clone(), &disk).await;
    actor.settle_native_cancel_ack().await;
    assert!(disk.log().contains(&"k"), "the bootstrap pass writes the transition");
    kpb_reload_clean(&mut actor, "switch on, bootstrap");
}

#[tokio::test]
async fn kp_port_b_real_continuation_survives_load() {
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut answered = items.clone();
    answered.push(ConversationItem::tool_result("c1", "real result"));
    let mut actor = kpb_actor(answered, &disk).await;
    assert!(actor.state.native.load_repaired.is_empty());
    actor.apply_native_load_cancels(true);
    actor.state.native.cancel_writes_in_inactive_override = Some(true);
    actor.apply_native_load_cancels(false);
    assert!(!disk.log().contains(&"k"), "NoRealAbandoned: no write for an answered id");
    let checkpoint = actor.state.native.checkpoint.clone().unwrap();
    assert!(kpb_states(&checkpoint).contains(&"LivePending".to_string()));
    assert_eq!(kpb_deliveries(&checkpoint), vec!["Waiting".to_string()]);
}

// --- harness-lead review nits on #25 (review 6130854752) -------------------

fn kpb_messages_config() -> SamplingConfig {
    let mut config = test_config();
    config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    config
}

fn kpb_domain(
    config: &SamplingConfig,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    NativeReplayDomain {
        backend: config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: config.model.clone(),
        row: config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", config.base_url),
        principal: "nonsecret-unit".into(),
    }
}

/// Nit 1 + nit 4: the load pass at the Selected owner registration
/// (`actor/mod.rs`, `register_native_history_owner`) cancels the ids
/// `ChatState::new` repaired at load, and the ids are cleared once evaluated.
#[tokio::test]
async fn kp_port_b_owner_registration_runs_the_load_pass() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let config = kpb_messages_config();
    let mut actor = kpb_actor_held(items.clone(), &disk, config.clone()).await;
    assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()]);
    assert!(!disk.log().contains(&"k"), "a held bootstrap keeps the ids");
    assert_eq!(
        actor.state.native.load_repaired,
        vec!["c1".to_string()],
        "held ids survive the bootstrap for the owner registration"
    );
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(guard.is_ok(), "registration succeeds: {:?}", guard.as_ref().err());
    actor.settle_native_cancel_ack().await;
    assert!(disk.log().contains(&"k"), "the owner registration writes the cancel");
    assert!(actor.state.native.load_repaired.is_empty(), "nit 4: cleared after use");
    let stored = disk.stored();
    assert!(!kpb_states(&stored).contains(&"LivePending".to_string()));
    assert_eq!(kpb_deliveries(&stored), vec!["Unavailable".to_string()]);
    assert_eq!(actor.state.native.unavailable, None);
}

/// Nit 2: a real result whose text starts with the cancel prefix is still a
/// real result: nothing was repaired at load, so nothing is cancelled.
#[tokio::test]
async fn kp_port_b_real_result_with_the_cancel_prefix_survives_load() {
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut answered = items.clone();
    answered.push(ConversationItem::tool_result(
        "c1",
        "Tool execution was cancelled by the user (tool `alpha__lookup` was not executed).",
    ));
    let mut actor = kpb_actor(answered, &disk).await;
    assert!(actor.state.native.load_repaired.is_empty());
    actor.apply_native_load_cancels(true);
    actor.state.native.cancel_writes_in_inactive_override = Some(true);
    actor.apply_native_load_cancels(false);
    assert!(!disk.log().contains(&"k"), "NoRealAbandoned holds for prefix-shaped text");
    let checkpoint = actor.state.native.checkpoint.clone().unwrap();
    assert!(kpb_states(&checkpoint).contains(&"LivePending".to_string()));
    assert_eq!(kpb_deliveries(&checkpoint), vec!["Waiting".to_string()]);
}

/// Nit 3: `cancel_target` names only the Waiting clients of the response.
#[test]
fn kp_port_b_cancel_target_names_only_waiting_clients() {
    let (mut base, _, _) = kpb_committed(vec![
        s3l_json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
        s3l_json!({"type":"tool_use","id":"c1","name":"alpha__lookup","input":{}}),
        s3l_json!({"type":"tool_use","id":"c2","name":"alpha__lookup","input":{}}),
    ]);
    assert_eq!(
        base.cancel_target_clients("r1", 1, 1),
        Some(vec!["c1".to_string(), "c2".to_string()])
    );
    for waiting in &mut base.ledger.lifecycle.waiting_clients {
        if waiting.client_id == "c2" {
            waiting.delivery = "Unavailable".into();
        }
    }
    assert_eq!(base.cancel_target_clients("r1", 1, 1), Some(vec!["c1".to_string()]));
    assert_eq!(base.cancel_target_clients("r1", 1, 9), None, "no such attempt");
}

/// Nit 5a: two cancel acks queued before one settle; the first one's failure
/// is not hidden by the second one's success.
#[tokio::test]
async fn kp_port_b_queued_cancel_acks_all_settle() {
    use crate::persistence::native::{NativeAppendAck, NativeCancelAck};
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    disk.fail_native.store(true, std::sync::atomic::Ordering::SeqCst);
    actor.push_user_message(ConversationItem::user("next prompt"));
    assert_eq!(actor.state.native.cancel_ack.len(), 1);
    let (tx, receiver) = tokio::sync::oneshot::channel();
    let _ = tx.send(Ok(NativeAppendAck::Applied {
        generation: 99,
        digest: "later".into(),
    }));
    actor.state.native.cancel_ack.push(NativeCancelAck {
        receiver,
        generation: 99,
        digest: "later".into(),
        legacy_transaction: None,
    });
    actor.settle_native_cancel_ack().await;
    assert!(actor.state.native.cancel_ack.is_empty());
    assert_eq!(
        actor.state.native.unavailable,
        Some(S3lUnavailable::Persistence),
        "the first cancel's failure fails native closed"
    );
}

/// Nit 5b: a write that never acknowledges blocks the settle for at most one
/// shared 5 s deadline, then fails native closed as Indeterminate.
#[tokio::test]
async fn kp_port_b_cancel_ack_settle_is_bounded_by_one_deadline() {
    use crate::persistence::native::NativeCancelAck;
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    disk.hold_native.store(true, std::sync::atomic::Ordering::SeqCst);
    actor.push_user_message(ConversationItem::user("next prompt"));
    let (_held, receiver) = tokio::sync::oneshot::channel();
    actor.state.native.cancel_ack.push(NativeCancelAck {
        receiver,
        generation: 99,
        digest: "held".into(),
        legacy_transaction: None,
    });
    let started = std::time::Instant::now();
    actor.settle_native_cancel_ack().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(4900)
            && elapsed < std::time::Duration::from_millis(7000),
        "two held acks share one 5 s deadline, elapsed={elapsed:?}"
    );
    assert_eq!(actor.state.native.unavailable, Some(S3lUnavailable::Indeterminate));
    assert_eq!(disk.held.lock().unwrap().len(), 1);
}

/// Nit 5c: a compound-lineage checkpoint routes the cancel through
/// `persist_native_checkpoint_and_ack`, as the append and resolve paths do.
#[tokio::test]
async fn kp_port_b_compound_lineage_cancel_uses_the_checkpoint_write() {
    let (mut base, items, _) = kpb_live();
    base.compound_lineage = true;
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    actor.push_user_message(ConversationItem::user("next prompt"));
    let log = disk.log();
    // n15 split: on a compound lineage the tail-only repair is appended, never replaced.
    assert!(
        log.contains(&"kc") && !log.contains(&"k") && !log.contains(&"h"),
        "log={log:?}"
    );
    assert_eq!(
        log.iter().filter(|e| **e == "m").count(),
        2,
        "the repaired result and the prompt are each appended once, log={log:?}"
    );
    let kc = log.iter().position(|e| *e == "kc").unwrap();
    let m = log.iter().position(|e| *e == "m").expect("the repaired tail is appended");
    assert!(kc < m, "checkpoint before the repaired history on the compound path too");
    assert!(actor.state.native.pending_rewrite.is_none(), "the tail repair is not left queued");
    let history = disk.history.lock().unwrap().clone();
    assert_eq!(history.len(), items.len() + 2, "history={history:?}");
    assert!(
        matches!(&history[items.len()], ConversationItem::ToolResult(tr) if tr.tool_call_id == "c1"),
        "the synthetic result follows the trailing call: {:?}",
        history[items.len()]
    );
    assert_eq!(
        crate::persistence::native::history_jsonl(&history[items.len() + 1..]).unwrap(),
        crate::persistence::native::history_jsonl(&[ConversationItem::user("next prompt")]).unwrap(),
        "the prompt follows the synthetic result"
    );
    actor.settle_native_cancel_ack().await;
    assert_eq!(actor.state.native.unavailable, None);
    let stored = disk.stored();
    assert!(stored.compound_lineage);
    assert!(!kpb_states(&stored).contains(&"LivePending".to_string()));
}

/// The next Selected plan after a reload, through the OwningPrimary planner
/// (`owning_primary_plan`), and the Messages body it would send.
fn kpb_plan(actor: &ChatStateActor) -> (Result<Vec<String>, S3lUnavailable>, String) {
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest {
        items: actor.state.conversation.clone(),
        ..Default::default()
    };
    let Some(checkpoint) = actor.state.native.checkpoint.clone() else {
        return (Err(S3lUnavailable::Incomplete), String::new());
    };
    if let Some(reason) = actor.state.native.unavailable {
        return (Err(reason), String::new());
    }
    match checkpoint.owning_primary_plan(&request, &route, &domain) {
        Ok((actions, after)) => {
            let projected = xai_grok_sampling_types::ConversationRequest {
                items: after,
                model: Some("test".into()),
                max_output_tokens: Some(4096),
                ..Default::default()
            };
            let body = serde_json::to_value(xai_grok_sampling_types::build_messages_request(&projected))
                .unwrap();
            (
                Ok(actions.iter().map(|action| format!("{action:?}")).collect()),
                serde_json::to_string(&body["messages"]).unwrap(),
            )
        }
        Err(reason) => (Err(reason), String::new()),
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum KpbCancelRoute {
    Prompt,
    HarnessHalt,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum KpbFault {
    /// D: the queued checkpoint write fails on disk.
    DiskWrite,
    /// U: native history is already unavailable in process.
    Unavailable,
}

/// Cancel the live turn in a Selected session under `fault`, let the
/// repaired history land, restart from what is on disk, register the
/// Selected owner (the rep pass), and return the reloaded actor.
async fn kpb_fault_and_reload(route: KpbCancelRoute, fault: KpbFault) -> (ChatStateActor, KpbDisk) {
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    match fault {
        KpbFault::DiskWrite => disk.fail_native.store(true, SeqCst),
        KpbFault::Unavailable => actor.state.native.unavailable = Some(S3lUnavailable::Persistence),
    }
    match route {
        KpbCancelRoute::Prompt => actor.push_user_message(ConversationItem::user("next prompt")),
        KpbCancelRoute::HarnessHalt => actor.repair_dangling_after_harness_halt("kpb", HashMap::new()),
    }
    actor.settle_native_cancel_ack().await;
    assert!(actor.state.native.unavailable.is_some(), "{fault:?}: native fails closed in process");
    assert!(disk.log().contains(&"h"), "{fault:?}: the repaired history lands");
    assert!(
        kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
        "{fault:?}: the disk checkpoint is still pre-cancel"
    );
    disk.fail_native.store(false, SeqCst);
    let on_disk = disk.history.lock().unwrap().clone();
    let config = kpb_messages_config();
    let mut reloaded = kpb_actor_with(on_disk, &disk, config.clone()).await;
    let key = reloaded.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = reloaded
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(guard.is_ok(), "registration: {:?}", guard.as_ref().err());
    reloaded.settle_native_cancel_ack().await;
    (reloaded, disk)
}

fn kpb_assert_healed(actor: &ChatStateActor, disk: &KpbDisk, leg: &str) {
    let stored = disk.stored();
    // add32 (2): the production ReadNativeHistory gate (actor/mod.rs) refuses a
    // checkpoint that does not match the history; the planner hook skips it.
    assert_eq!(
        actor.state.native.checkpoint.as_ref().map(|c| c.matches_history(&actor.state.conversation)),
        Some(Ok(())),
        "{leg}: the post-cancel checkpoint matches the (stamped) history"
    );
    assert_eq!(
        stored.matches_history(&actor.state.conversation),
        Ok(()),
        "{leg}: the stored checkpoint matches the (stamped) history"
    );
    let (plan, _) = kpb_plan(actor);
    assert!(
        !kpb_states(&stored).contains(&"LivePending".to_string())
            && kpb_states(&stored).contains(&"AbandonedPending".to_string()),
        "{leg}: ReloadNotStuck, states={:?} plan={plan:?}",
        kpb_states(&stored)
    );
    assert_eq!(
        stored.ledger.lifecycle.terminal["r1:1"].outcome,
        S3lUnavailable::Cancelled,
        "{leg}: Cancelled marker"
    );
    let (actions, body) = kpb_plan(actor);
    let actions = actions.unwrap_or_else(|reason| panic!("{leg}: plan refused {reason:?}"));
    assert!(
        actions.iter().any(|action| action == "OmitSendOnly")
            && !actions.iter().any(|action| action == "ContinueOriginal"),
        "{leg}: NoSynthReplay, actions={actions:?}"
    );
    assert!(
        !body.contains("server_tool_use"),
        "{leg}: no continuation of the abandoned group in the body: {body}"
    );
}

/// NoRealDropped (HL n4): the synthetic result still goes out as an ordinary
/// `tool_result` for the cancelled call, so a body cannot pass the
/// no-continuation check by dropping everything.
fn kpb_assert_synthetic_result_sent(actor: &ChatStateActor, leg: &str) {
    let (_, body) = kpb_plan(actor);
    let messages: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let result = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .find(|part| part["type"] == "tool_result" && part["tool_use_id"] == "c1")
        .unwrap_or_else(|| panic!("{leg}: the synthetic tool_result goes out: {body}"));
    assert!(
        result.to_string().contains("was not executed"),
        "{leg}: it carries the synthesized text: {result}"
    );
    assert!(!body.contains("repair"), "{leg}: no stamp on the wire: {body}");
}

/// c9 (add31): failed k + reload, no prompt (harness-halt cancel).
#[tokio::test]
async fn kp_port_b_c9_failed_cancel_write_reload_without_prompt_is_omit_send_only() {
    let (actor, disk) = kpb_fault_and_reload(KpbCancelRoute::HarnessHalt, KpbFault::DiskWrite).await;
    kpb_assert_healed(&actor, &disk, "c9");
    kpb_assert_synthetic_result_sent(&actor, "c9");
}

/// c10 (add31): c9 with a prompt.
#[tokio::test]
async fn kp_port_b_c10_failed_cancel_write_reload_with_prompt_is_omit_send_only() {
    let (actor, disk) = kpb_fault_and_reload(KpbCancelRoute::Prompt, KpbFault::DiskWrite).await;
    kpb_assert_healed(&actor, &disk, "c10");
    kpb_assert_synthetic_result_sent(&actor, "c10");
}

/// c11 U leg (add31): native unavailable in process (no k queued at all).
#[tokio::test]
async fn kp_port_b_c11_unavailable_cancel_reload_heals() {
    for route in [KpbCancelRoute::Prompt, KpbCancelRoute::HarnessHalt] {
        let (actor, disk) = kpb_fault_and_reload(route, KpbFault::Unavailable).await;
        kpb_assert_healed(&actor, &disk, &format!("c11 U {route:?}"));
    }
}

/// c11 B leg (add31): `cancel_clients` errors deterministically for the
/// ledger, so after the reload the rep pass hits the same error, native
/// fails closed and the send refuses; it never plans a continuation.
#[tokio::test]
async fn kp_port_b_c11_build_failure_reload_refuses_and_never_continues() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (mut base, items, _) = kpb_live();
    // A ledger cancel_clients refuses: its record no longer seals to its bytes.
    base.record.high_water += 1;
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    assert!(base.cancel_clients(&["c1".into()], KpbResolution::UserCancelled, &items).is_err());
    actor.push_user_message(ConversationItem::user("next prompt"));
    assert!(actor.state.native.unavailable.is_some(), "B: native fails closed");
    assert!(!disk.log().contains(&"k"));
    let on_disk = disk.history.lock().unwrap().clone();
    let config = kpb_messages_config();
    let mut reloaded = kpb_actor_with(on_disk, &disk, config.clone()).await;
    let key = reloaded.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let _ = reloaded
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    let (actions, _) = kpb_plan(&reloaded);
    assert!(
        reloaded.state.native.unavailable.is_some(),
        "B after reload: the rep pass hits the same refusal, native stays closed, actions={actions:?}"
    );
    assert!(actions.is_err(), "B: the Selected send refuses, never ContinueOriginal");
}

/// R2 (formal kfail, V 330/206/6 and 325/205/6), pass-after under add31:
/// a failed cancel write still lets the repaired history land, and after a
/// restart the stamped repair feeds the load pass, so the group heals.
#[tokio::test]
async fn kp_port_b_r2_failed_cancel_write_heals_after_reload() {
    let (actor, disk) = kpb_fault_and_reload(KpbCancelRoute::Prompt, KpbFault::DiskWrite).await;
    assert_eq!(actor.state.native.unavailable, None);
    kpb_assert_healed(&actor, &disk, "R2");
}

/// c14 (add32 (1)): a Selected cancel crashes before k and h; the reload
/// repairs in memory (stamped at load since øp Q2) with the bootstrap held;
/// the k queued by the Selected owner registration fails; a full-history
/// write then persists the repaired history; restart. The load pass must
/// still heal from the durable stamp.
#[tokio::test]
async fn kp_port_b_c14_failed_registration_write_then_full_history_write_heals() {
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (base, items, _) = kpb_live();
    // 1. Crash before k and h: the disk holds the dangling history and the
    //    pre-cancel checkpoint.
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let config = kpb_messages_config();
    // 2. Reload: repaired in memory and stamped (øp Q2), ids held for registration.
    let mut actor = kpb_actor_held(items.clone(), &disk, config.clone()).await;
    assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()]);
    assert_eq!(
        kpb_stamp_of(&actor.state.conversation, "c1"),
        Some(Some(xai_grok_sampling_types::ToolResultRepair::UserCancelled)),
        "øp Q2: the load stamps in every mode"
    );
    assert!(!disk.log().contains(&"k"), "the held bootstrap writes nothing");
    // 3. The Selected registration queues k, which fails on disk.
    disk.fail_native.store(true, SeqCst);
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(guard.is_ok(), "registration: {:?}", guard.as_ref().err());
    actor.settle_native_cancel_ack().await;
    assert!(actor.state.native.unavailable.is_some(), "the failed k fails native closed");
    assert!(
        kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
        "the disk checkpoint is still pre-cancel"
    );
    assert_eq!(
        disk.log(),
        vec!["k"],
        "the registration queues k; the load stamp already covers c1, so no h"
    );
    // 4. Any later full-history write persists the in-memory history.
    actor.rewrite_history(super::mutations::HistoryRewrite::RetainedPrune, |_| 1);
    assert_eq!(disk.log().last(), Some(&"h"));
    disk.fail_native.store(false, SeqCst);
    // 5. Restart and register again.
    let on_disk = disk.history.lock().unwrap().clone();
    assert!(
        xai_grok_sampling_types::dangling_tool_call_ids(&on_disk).is_empty(),
        "nothing dangles on disk"
    );
    let mut reloaded = kpb_actor_held(on_disk, &disk, config.clone()).await;
    let key = reloaded.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = reloaded
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    let plan = kpb_plan(&reloaded).0;
    assert!(guard.is_ok(), "re-registration: {:?}", guard.as_ref().err());
    reloaded.settle_native_cancel_ack().await;
    assert_eq!(reloaded.state.native.unavailable, None);
    assert!(
        !kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
        "c14: ReloadNotStuck, states={:?} load_repaired={:?} plan={plan:?}",
        kpb_states(&disk.stored()),
        reloaded.state.native.load_repaired
    );
    kpb_assert_healed(&reloaded, &disk, "c14");
    kpb_assert_synthetic_result_sent(&reloaded, "c14");
}

/// HL m3: a registration refused by the target-identity checks runs no load
/// pass, so it writes no cancel (k) and no stamped history (h), and keeps the
/// load-repaired ids for a later, accepted registration.
#[tokio::test]
async fn kp_port_b_refused_registration_writes_no_cancel() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let config = kpb_messages_config();
    let mut actor = kpb_actor_held(items.clone(), &disk, config.clone()).await;
    assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()]);
    disk.log.lock().unwrap().clear();
    let mut wrong_model = kpb_domain(&config);
    wrong_model.model = format!("{}-other", config.model);
    let mut wrong_endpoint = kpb_domain(&config);
    wrong_endpoint.endpoint = "https://elsewhere.invalid/messages".into();
    for (leg, target) in [("model", wrong_model), ("endpoint", wrong_endpoint)] {
        let key = actor.state.native.issuer.registration_key();
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let refused = actor
            .register_native_history_owner(
                key,
                "mock".into(),
                "owner-run".into(),
                target,
                NativeProjectionOwner::OwningPrimary,
                active,
            )
            .await;
        assert_eq!(refused.err(), Some(NativeUnavailable::UnknownIdentity), "{leg}: refused");
        actor.settle_native_cancel_ack().await;
        assert!(disk.log().is_empty(), "{leg}: a refused registration writes nothing: {:?}", disk.log());
        assert_eq!(
            kpb_stamp_of(&actor.state.conversation, "c1"),
            Some(Some(xai_grok_sampling_types::ToolResultRepair::UserCancelled)),
            "{leg}: only the load stamp (øp Q2)"
        );
        assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()], "{leg}: ids kept");
        assert!(kpb_states(&disk.stored()).contains(&"LivePending".to_string()));
    }
    // The accepted registration then runs the pass.
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(guard.is_ok(), "accepted: {:?}", guard.as_ref().err());
    actor.settle_native_cancel_ack().await;
    assert_eq!(
        disk.log(),
        vec!["k"],
        "the accepted registration cancels; the load stamp already covers c1 (øp Q2), so no h"
    );
    assert!(!kpb_states(&disk.stored()).contains(&"LivePending".to_string()));
}

fn kpb_stamp_of(items: &[ConversationItem], id: &str) -> Option<Option<xai_grok_sampling_types::ToolResultRepair>> {
    items.iter().find_map(|item| match item {
        ConversationItem::ToolResult(result) if result.tool_call_id == id => Some(result.repair),
        _ => None,
    })
}

/// R2d (formal G @5f8a558; øp Q2, 2026-12-01 14:16 ET: "stamp load-repaired
/// cancel results in every mode"). A crash leaves dangling calls; the reload
/// repairs them in memory and its bootstrap cancel (k) does not land; a
/// full-history write persists the repaired history before any Selected
/// registration; a second crash. Nothing dangles on disk any more, so the ids
/// can only come back from the durable stamp. The Selected register + send
/// must heal: the group is abandoned and no ContinueOriginal re-sends the
/// synthetic results.
/// - leg "first prompt": the resume install (`spawn.rs` `replace_conversation`)
///   puts the dangling history back, and the first prompt's integrity pass
///   (`push_user_message` -> `ensure_conversation_integrity_answering` ->
///   `rewrite_history(IntegrityRepair)` -> `replace_history`) writes it.
/// - leg "prune": a `RetainedPrune` write persists the load-repaired history
///   as `ChatState::new` left it (the load stamp, `state.rs`).
/// - leg "prune, bootstrap read fails": as "prune", but the bootstrap read
///   fails, so its load pass is held and queues nothing (formal `lunav`). Only
///   the load stamp can make the ids durable here; in the other legs the
///   bootstrap pass's queue-time stamp (add32 (1)) also covers them.
#[tokio::test]
async fn kp_port_b_r2d_full_history_write_before_registration_then_restart_heals() {
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::ToolResultRepair;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let config = kpb_messages_config();
    for leg in ["first prompt", "prune", "prune, bootstrap read fails"] {
        let (base, items, _) = kpb_live();
        // 1. Crash with dangling calls: the disk holds the dangling history
        //    and the pre-cancel checkpoint.
        let disk = KpbDisk::with(&base);
        *disk.history.lock().unwrap() = items.clone();
        // 2. Reload; whatever k the bootstrap queues fails on disk, or the
        //    bootstrap read itself fails.
        let read_fails = leg == "prune, bootstrap read fails";
        disk.fail_native.store(true, SeqCst);
        disk.fail_read.store(read_fails, SeqCst);
        let mut actor = kpb_actor_with(items.clone(), &disk, config.clone()).await;
        actor.settle_native_cancel_ack().await;
        disk.fail_native.store(false, SeqCst);
        disk.fail_read.store(false, SeqCst);
        if read_fails {
            assert_eq!(
                actor.state.native.unavailable,
                Some(S3lUnavailable::Persistence),
                "{leg}: the bootstrap read fails closed"
            );
            assert!(!disk.log().contains(&"k"), "{leg}: the held bootstrap pass queues nothing");
        }
        assert!(
            kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
            "{leg}: the disk checkpoint is still pre-cancel after the reload"
        );
        // 3. A full-history write before any Selected registration.
        if leg == "first prompt" {
            actor.replace_conversation(items.clone(), false);
            disk.log.lock().unwrap().clear();
            actor.push_user_message(ConversationItem::user("first prompt after resume"));
        } else {
            disk.log.lock().unwrap().clear();
            actor.rewrite_history(super::mutations::HistoryRewrite::RetainedPrune, |_| 1);
        }
        actor.settle_native_cancel_ack().await;
        assert!(
            disk.log().contains(&"h"),
            "{leg}: the full-history write lands: {:?}",
            disk.log()
        );
        // 4. Crash again: nothing dangles on disk and nothing was cancelled.
        let on_disk = disk.history.lock().unwrap().clone();
        assert!(
            xai_grok_sampling_types::dangling_tool_call_ids(&on_disk).is_empty(),
            "{leg}: nothing dangles on disk"
        );
        assert!(
            kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
            "{leg}: the disk checkpoint is still pre-cancel before the second restart"
        );
        let stamp = kpb_stamp_of(&on_disk, "c1");
        let recovered = super::state::ChatState::new(on_disk.clone(), config.clone())
            .native
            .load_repaired;
        // 5. Restart, register the Selected owner, send.
        let mut reloaded = kpb_actor_with(on_disk, &disk, config.clone()).await;
        let key = reloaded.state.native.issuer.registration_key();
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let guard = reloaded
            .register_native_history_owner(
                key,
                "mock".into(),
                "owner-run".into(),
                kpb_domain(&config),
                NativeProjectionOwner::OwningPrimary,
                active,
            )
            .await;
        assert!(guard.is_ok(), "{leg}: registration: {:?}", guard.as_ref().err());
        reloaded.settle_native_cancel_ack().await;
        assert_eq!(reloaded.state.native.unavailable, None, "{leg}: native stays available");
        kpb_assert_healed(&reloaded, &disk, leg);
        kpb_assert_synthetic_result_sent(&reloaded, leg);
        assert_eq!(
            stamp,
            Some(Some(ToolResultRepair::UserCancelled)),
            "{leg}: the synthetic result was stamped on disk"
        );
        assert_eq!(recovered, vec!["c1".to_string()], "{leg}: the ids came back from the stamp");
    }
}

/// HL n1 (review 6138917444): since øp Q1 an Inactive cancel queues k. A
/// failed k never fails the user's cancel or the next prompt: the repaired
/// history and both prompts land, and the only effect is `native.unavailable`.
/// A later Selected registration in the same process then sees native closed
/// (the ReadNativeHistory gate and the Selected plan refuse with the reason).
#[tokio::test]
async fn kp_port_b_n1_failed_inactive_cancel_write_only_closes_native() {
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let config = kpb_messages_config();
    let mut actor = kpb_session(&items, &disk).await;
    actor.state.native.last_bound_requirement = Some(NativeHistoryRequirement::Inactive);
    disk.fail_native.store(true, SeqCst);
    // The cancel's repair point: the next Inactive prompt.
    actor.push_user_message(ConversationItem::user("next prompt"));
    actor.settle_native_cancel_ack().await;
    assert_eq!(disk.log(), vec!["k", "h", "m"], "k is attempted, the repaired history and the prompt land");
    assert_eq!(
        actor.state.native.unavailable,
        Some(S3lUnavailable::Persistence),
        "the failed k only closes native"
    );
    assert!(
        kpb_states(&disk.stored()).contains(&"LivePending".to_string()),
        "the disk checkpoint is still pre-cancel"
    );
    let on_disk = disk.history.lock().unwrap().clone();
    assert!(xai_grok_sampling_types::dangling_tool_call_ids(&on_disk).is_empty());
    assert_eq!(
        kpb_stamp_of(&on_disk, "c1"),
        Some(Some(xai_grok_sampling_types::ToolResultRepair::UserCancelled)),
        "the durable stamp is there for the restart heal (R2d)"
    );
    assert!(matches!(on_disk.last(), Some(ConversationItem::User(_))), "the prompt is persisted");
    // A second Inactive prompt still works.
    disk.log.lock().unwrap().clear();
    actor.push_user_message(ConversationItem::user("second prompt"));
    actor.settle_native_cancel_ack().await;
    assert_eq!(disk.log(), vec!["m"], "the next prompt lands, nothing else is retried");
    assert_eq!(
        serde_json::to_string(&actor.state.conversation).unwrap(),
        serde_json::to_string(&*disk.history.lock().unwrap()).unwrap(),
        "memory and disk agree after the second prompt"
    );
    // A Selected registration later in this process sees native closed.
    disk.fail_native.store(false, SeqCst);
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let _ = actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    actor.settle_native_cancel_ack().await;
    assert_eq!(actor.state.native.unavailable, Some(S3lUnavailable::Persistence), "fail-closed for the process");
    let (reply, read) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::ReadNativeHistory { reply })
        .await;
    assert_eq!(
        read.await.unwrap().err(),
        Some(S3lUnavailable::Persistence),
        "ReadNativeHistory refuses with the stored reason"
    );
    assert_eq!(kpb_plan(&actor).0, Err(S3lUnavailable::Persistence), "the Selected send refuses");
}

/// add31 stamp scope (i): stamped under the `write_native_cancel` gate. Since
/// øp Q1/Q2 the switch is on, so every mode stamps; the `Some(false)` row is the
/// test-only override standing in for the old held default.
#[tokio::test]
async fn kp_port_b_stamp_scope_follows_the_cancel_gate() {
    use xai_grok_sampling_types::ToolResultRepair;
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    let (base, items, _) = kpb_live();
    for (requirement, switch, halt, expect) in [
        (None, None, false, Some(ToolResultRepair::UserCancelled)),
        (Some(NativeHistoryRequirement::Inactive), None, false, Some(ToolResultRepair::UserCancelled)),
        (Some(NativeHistoryRequirement::Inactive), None, true, Some(ToolResultRepair::HarnessHalted)),
        (Some(NativeHistoryRequirement::Inactive), Some(false), false, None),
        (Some(NativeHistoryRequirement::Selected), None, false, Some(ToolResultRepair::UserCancelled)),
        (Some(NativeHistoryRequirement::Selected), None, true, Some(ToolResultRepair::HarnessHalted)),
        (Some(NativeHistoryRequirement::Inactive), Some(true), false, Some(ToolResultRepair::UserCancelled)),
    ] {
        let disk = KpbDisk::with(&base);
        let mut actor = kpb_session(&items, &disk).await;
        actor.state.native.last_bound_requirement = requirement;
        actor.state.native.cancel_writes_in_inactive_override = switch;
        if halt {
            actor.repair_dangling_after_harness_halt("kpb", HashMap::new());
        } else {
            actor.push_user_message(ConversationItem::user("next prompt"));
        }
        assert_eq!(
            kpb_stamp_of(&disk.history.lock().unwrap(), "c1"),
            Some(expect),
            "persisted stamp, requirement={requirement:?} switch={switch:?} halt={halt}"
        );
        assert_eq!(kpb_stamp_of(&actor.state.conversation, "c1"), Some(expect));
    }
}

/// c12 (add31, covers n2): a real result whose text starts with the cancel
/// prefix, supplied through `answers` or pushed as a real tool result, is
/// never stamped, and survives the load.
#[tokio::test]
async fn kp_port_b_c12_echo_of_the_cancel_text_is_never_stamped() {
    let prefix = "Tool execution was cancelled by the user (tool `alpha__lookup` was not executed).";
    let (base, items, _) = kpb_live();
    // (a) a supplied answer on the harness-halt repair.
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    actor.repair_dangling_after_harness_halt("kpb", HashMap::from([("c1".to_string(), prefix.to_string())]));
    assert_eq!(kpb_stamp_of(&disk.history.lock().unwrap(), "c1"), Some(None), "(a) supplied answer");
    let reloaded = kpb_actor(disk.history.lock().unwrap().clone(), &KpbDisk::with(&base)).await;
    assert!(reloaded.state.native.load_repaired.is_empty(), "(a) no rep id from an answer");
    // (b) a real tool result pushed by the tool runner.
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    actor.push_message(ConversationItem::tool_result("c1", prefix));
    actor.push_user_message(ConversationItem::user("next prompt"));
    assert!(!disk.log().contains(&"k"), "(b) nothing dangled, nothing cancelled");
    assert_eq!(kpb_stamp_of(&disk.history.lock().unwrap(), "c1"), Some(None), "(b) real result");
    let mut reloaded = kpb_actor(disk.history.lock().unwrap().clone(), &disk).await;
    assert!(reloaded.state.native.load_repaired.is_empty(), "(b) no rep id from a real result");
    reloaded.apply_native_load_cancels(true);
    let checkpoint = reloaded.state.native.checkpoint.clone().unwrap();
    assert!(kpb_states(&checkpoint).contains(&"LivePending".to_string()), "(b) survives load");
    assert_eq!(kpb_deliveries(&checkpoint), vec!["Waiting".to_string()]);
}

/// add31 ask: a Selected owner registration with no checkpoint on disk does
/// not refuse for that reason; the load pass has nothing to evaluate and
/// keeps the ids.
#[tokio::test]
async fn kp_port_b_owner_registration_without_a_checkpoint_does_not_refuse() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (_, items, _) = kpb_live();
    let disk = KpbDisk::default();
    let config = kpb_messages_config();
    let mut actor = kpb_actor_with(items.clone(), &disk, config.clone()).await;
    assert!(actor.state.native.checkpoint.is_none());
    assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()]);
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(guard.is_ok(), "no checkpoint is not a refusal: {:?}", guard.as_ref().err());
    assert!(!disk.log().contains(&"k"));
    assert_eq!(actor.state.native.unavailable, None);
    assert_eq!(actor.state.native.load_repaired, vec!["c1".to_string()], "nothing evaluated");
}

fn f2_spec(name: &str) -> xai_grok_sampling_types::ToolSpec {
    xai_grok_sampling_types::ToolSpec {
        name: name.to_owned(),
        description: Some(format!("{name} description")),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        exposure: xai_grok_sampling_types::ToolExposure::Immediate,
        namespace: None,
    }
}

fn f2_candidates(generation: u64, over_budget: &str) -> crate::NativeToolCandidates {
    let specs = vec![
        f2_spec("search_tool"),
        f2_spec("use_tool"),
        f2_spec("crm__list"),
        f2_spec(over_budget),
    ];
    let membership = ["crm__list".to_owned(), over_budget.to_owned()]
        .into_iter()
        .collect();
    u8_with_entry(
        crate::NativeToolCandidates::with_mcp_membership(specs, membership)
            .with_catalog_generation(generation),
    )
}

fn f2_notices(events: &[ChatStateEvent]) -> Vec<&ChatStateEvent> {
    events
        .iter()
        .filter(|event| {
            matches!(event, ChatStateEvent::McpToolRegistrationFailed { .. })
        })
        .collect()
}

#[tokio::test]
async fn hosted_mcp_drop_is_notified_once_per_catalog_generation() {
    use xai_grok_sampling_types::{ApiBackend, ResponsesReplayDialect, ToolSearchMode};
    let over_tool = "c".repeat(121);
    let over_budget = format!("crm__{over_tool}");
    let mut config = test_config();
    config.api_backend = ApiBackend::Responses;
    config.tool_search = ToolSearchMode::Server;
    config.responses_dialect = Some(ResponsesReplayDialect::Codex);
    config.model = "gpt-oss-120b".to_owned();
    config.supports_search_tool = false;
    let mut harness = TestHarness::with_config(vec![], config);
    harness.drain_events();
    let mut notices = Vec::new();
    for _ in 0..3 {
        let (request, _) = harness
            .handle
            .build_request_with_binding(
                f2_candidates(4, &over_budget),
                None,
                false,
                None,
                "f2-conv".into(),
                "f2-req".into(),
            )
            .await
            .expect("eligible build");
        assert!(request.tools.iter().any(|tool| {
            tool.name == "crm__list" && tool.namespace.as_deref() == Some("mcp__crm")
        }));
        assert!(request.tools.iter().all(|tool| tool.name != over_budget));
        assert!(request.tools.iter().any(|tool| tool.name == "search_tool"));
        notices.extend(f2_notices(&harness.drain_events()).into_iter().cloned());
    }
    assert_eq!(notices.len(), 1, "one notice across an unchanged catalog");
    match notices.first() {
        Some(ChatStateEvent::McpToolRegistrationFailed {
            server_name,
            tool_name,
            error,
        }) => {
            assert_eq!(server_name, "crm");
            assert_eq!(tool_name, &over_tool);
            assert!(error.contains("129 > 128"));
        }
        other => panic!("expected registration failure, got {other:?}"),
    }
    let _ = harness
        .handle
        .build_request_with_binding(
            f2_candidates(5, &over_budget),
            None,
            false,
            None,
            "f2-conv".into(),
            "f2-req-2".into(),
        )
        .await
        .expect("generation change");
    let changed: Vec<_> = f2_notices(&harness.drain_events())
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(changed.len(), 1, "a catalog change emits one more notice");
    let _ = harness
        .handle
        .build_request_with_binding(
            f2_candidates(5, &over_budget),
            None,
            false,
            None,
            "f2-conv".into(),
            "f2-req-3".into(),
        )
        .await
        .expect("same generation after the change");
    assert!(f2_notices(&harness.drain_events()).is_empty());

    let mut ineligible = test_config();
    ineligible.api_backend = ApiBackend::Responses;
    ineligible.tool_search = ToolSearchMode::Client;
    ineligible.responses_dialect = Some(ResponsesReplayDialect::Codex);
    ineligible.model = "gpt-oss-120b".to_owned();
    harness.handle.update_sampling_config(ineligible);
    let (request, _) = harness
        .handle
        .build_request_with_binding(
            f2_candidates(5, &over_budget),
            None,
            false,
            None,
            "f2-conv".into(),
            "f2-req-4".into(),
        )
        .await
        .expect("ineligible build");
    assert!(request.tools.iter().all(|tool| tool.namespace.is_none()));
    assert!(request.tools.iter().all(|tool| tool.name != over_budget && tool.name != "crm__list"));
    assert!(request.tools.iter().any(|tool| tool.name == "search_tool"));
    assert!(request.tools.iter().any(|tool| tool.name == "use_tool"));
    assert!(f2_notices(&harness.drain_events()).is_empty());
}
// ============================================================================
// F3 / W01: a lone `server_tool_use` must not reach the Selected Messages wire
// ahead of user text
// ============================================================================
//
// Wire basis (ant-harness probes, first-party):
// - q4 (HANDOFF-ant-harness-r2.md @49fa775a): an assistant turn ending in a
//   `server_tool_use` with no `tool_search_tool_result`, followed by plain
//   user text, is a 400, both hand-built and after a real `max_tokens` cut.
// - q1 (same r2 handoff): the same pending block next to a client `tool_use`,
//   followed by a user turn holding ONLY the client `tool_result`, is a 200.
// - q5 / q5b (HANDOFF-ant-harness-r3.md @d2ec1eb2): a mixed user turn after a
//   pending `server_tool_use` is also a 400 — q5 is `[tool_result, text]`,
//   q5b is `[text, tool_result]` ("tool_use ids were found without
//   tool_result blocks immediately after"). The strict rule stands: a mixed
//   turn counts as lone and is dropped, encoder-only.
// The drop is encoder-only, on the Selected Messages path (messages.rs,
// the raw `ServerToolUse` emit). Stored history is not mutated. Tests
// attach a Selected capture to the built request and inspect the encoded wire.

fn f3_server_tool_use(id: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "server_tool_use",
            "id": id,
            "name": "tool_search_tool_regex",
            "input": {},
        }))
        .expect("fixture is a server_tool_use"),
    }
}

fn f3_tool_search_result(id: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "tool_search_tool_result",
            "tool_use_id": id,
            "content": {
                "type": "tool_search_tool_search_result",
                "tool_references": [{"type": "tool_reference", "tool_name": "lookup"}],
            },
        }))
        .expect("fixture is a tool_search_tool_result"),
    }
}

fn f3_client_call(id: &str) -> ConversationItem {
    ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
        namespace: None,
        id: id.into(),
        name: "get_time".to_string(),
        arguments: "{}".into(),
    }])
}

fn f3_attach_selected(
    request: &xai_grok_sampling_types::ConversationRequest,
) -> xai_grok_sampling_types::ConversationRequest {
    use xai_grok_sampling_types::ApiBackend;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        NativeReplayDialect, NativeReplayDomain,
    };
    use xai_grok_sampling_types::request_validation::NativeHistoryRequest;

    let mut request = request.clone();
    let model = request
        .model
        .clone()
        .expect("build_request always sets model");
    let admission = request
        .search_admission
        .expect("build_request always sets search_admission");
    request.native_history = Some(NativeHistoryRequest::new(
        NativeHistoryRequestContext::captured(
            NativeHistoryRequirement::Selected,
            NativeHistoryCapture {
                history: NativeHistoryBoundary {
                    items: request.items.len() as u64,
                    digest: "f3-test".into(),
                },
                history_revision: 0,
                lineage: NativeLineage {
                    id: "f3-test".into(),
                    source_revision: 0,
                    source_digest: "f3-test".into(),
                },
                native_generation: 0,
                high_water: 0,
                projection_revision: 0,
                strict_append_sequence: 0,
                binding_generation: 0,
                install_generation: 0,
                issued_request: "f3".into(),
                target: NativeReplayDomain {
                    backend: ApiBackend::Messages,
                    dialect: NativeReplayDialect::Messages,
                    model: model.clone(),
                    row: model,
                    provider: "offline".into(),
                    deployment: "unit".into(),
                    deployment_revision: "1".into(),
                    endpoint: "https://api.example.com/messages".into(),
                    principal: "nonsecret-unit".into(),
                },
                execution: NativeHistoryExecution::Server,
                original_admission: admission,
                versions: NativeHistoryVersions {
                    schema: 2,
                    policy: 1,
                    projection: 1,
                    reader: 2,
                    limits: 1,
                },
            },
            NativeHistoryWriteAuthority::SendOnly,
        ),
        None,
    ));
    request
}

fn f3_selected_wire(
    request: &xai_grok_sampling_types::ConversationRequest,
) -> xai_grok_sampling_types::messages::MessagesRequest {
    xai_grok_sampling_types::conversation::build_messages_request(&f3_attach_selected(request))
}

fn f3_wire_server_tool_use_ids(
    msgs: &xai_grok_sampling_types::messages::MessagesRequest,
) -> Vec<String> {
    use xai_grok_sampling_types::messages::{ContentBlock, MessageContent};
    let mut ids = Vec::new();
    for message in msgs.messages() {
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                if let ContentBlock::ServerToolUse { id, .. } = block {
                    ids.push(id.clone());
                }
            }
        }
    }
    ids
}

fn f3_history_server_tool_use_ids(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|item| {
            item.kind() == xai_grok_sampling_types::tool_search::ToolSearchKind::ServerToolUse
        })
        .filter_map(|item| item.call_id().map(str::to_owned))
        .collect()
}

fn f3_wire_has_text(
    msgs: &xai_grok_sampling_types::messages::MessagesRequest,
    needle: &str,
) -> bool {
    use xai_grok_sampling_types::messages::{ContentBlock, MessageContent};
    for message in msgs.messages() {
        match &message.content {
            MessageContent::Text(text) if text.contains(needle) => return true,
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    if let ContentBlock::Text { text, .. } = block {
                        if text.contains(needle) {
                            return true;
                        }
                    }
                }
            }
            MessageContent::Text(_) => {}
        }
    }
    false
}

fn f3_user_tool_results_precede_text(
    msgs: &xai_grok_sampling_types::messages::MessagesRequest,
) -> bool {
    use xai_grok_sampling_types::messages::{ContentBlock, MessageContent, MessageRole};
    for message in msgs.messages() {
        if message.role != MessageRole::User {
            continue;
        }
        let MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        let mut seen_non_result = false;
        for block in blocks {
            match block {
                ContentBlock::ToolResult { .. } if seen_non_result => return false,
                ContentBlock::ToolResult { .. } => {}
                _ => seen_non_result = true,
            }
        }
    }
    true
}

fn f3_assert_history_keeps(conv: &[ConversationItem], id: &str) {
    assert_eq!(
        f3_history_server_tool_use_ids(conv),
        vec![id.to_owned()],
        "stored history is untouched; the drop is encoder-only: {conv:?}"
    );
}

/// Cancel: the stream died right after a lone `server_tool_use`; the next prompt
/// is plain user text (q4). The Selected Messages wire must not carry the lone half.
#[tokio::test]
async fn f3_cancel_drops_lone_server_tool_use_before_user_text() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("find the invoice tools"));
    h.handle
        .push_model_output(ConversationItem::assistant("Searching."));
    h.handle
        .push_model_output(f3_server_tool_use("srvtoolu_f3_cancel"));
    // *** USER CANCELS HERE *** — no tool_search_tool_result ever arrives.
    h.handle
        .push_user_message(ConversationItem::user("never mind, just list files"));

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_cancel");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let wire = f3_selected_wire(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "Selected Messages must not emit a lone server_tool_use ahead of user text (q4): {wire:?}"
    );
}

/// Length-salvage with the reminder: the cut response is exactly the lone
/// `[server_tool_use input {}]` (q4 max_tokens), then the continue reminder is
/// pushed as user text.
#[tokio::test]
async fn f3_length_salvage_reminder_drops_lone_server_tool_use() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("find the invoice tools"));
    h.handle
        .push_model_output(f3_server_tool_use("srvtoolu_f3_salvage"));
    h.handle
        .push_user_message(ConversationItem::length_continue_reminder("continue"));

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_salvage");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let wire = f3_selected_wire(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "the salvage reminder is user text after a lone server_tool_use (q4): {wire:?}"
    );
}

/// Length-salvage without the reminder: nothing is pushed, but the Messages
/// encoder closes a trailing assistant with a `[Continue]` user sentinel
/// (messages.rs `repair_trailing_assistant`), which is user text all the same.
#[tokio::test]
async fn f3_length_salvage_without_reminder_drops_lone_server_tool_use_at_build() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("find the invoice tools"));
    h.handle
        .push_model_output(ConversationItem::assistant("Let me search"));
    h.handle
        .push_model_output(f3_server_tool_use("srvtoolu_f3_noreminder"));

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_noreminder");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let wire = f3_selected_wire(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "a trailing lone server_tool_use is sent before the encoder's user sentinel: {wire:?}"
    );
}

/// Cancel mid-tool: the pending `server_tool_use` sits next to a client call that
/// never ran. The synthetic cancel result and the new prompt merge into ONE user
/// message (R1 same-role merge), which is not tool_result-only, so the q1
/// exemption does not apply and the lone half is dropped on the Selected wire.
#[tokio::test]
async fn f3_cancel_mid_tool_drops_pending_server_tool_use_before_merged_user_text() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("what time is it"));
    h.handle
        .push_model_output(f3_server_tool_use("srvtoolu_f3_mid"));
    h.handle.push_model_output(f3_client_call("toolu_f3_mid"));
    // *** USER CANCELS HERE *** — the client call never ran.
    h.handle.push_user_message(ConversationItem::user("stop"));

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_mid");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let wire = f3_selected_wire(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "tool_result + text is not a tool_result-only user turn: {wire:?}"
    );
}

/// q1 (200): a pending `server_tool_use` whose following user turn holds ONLY the
/// client tool_result is valid on the wire and must be preserved on the Selected
/// Messages request — including after later user text in a separate turn.
#[tokio::test]
async fn f3_pending_server_tool_use_before_tool_result_only_turn_is_preserved() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("what time is it"));
    h.handle
        .push_model_output(ConversationItem::assistant("Checking."));
    h.handle
        .push_model_output(f3_server_tool_use("srvtoolu_f3_q1"));
    h.handle.push_model_output(f3_client_call("toolu_f3_q1"));
    h.handle
        .push_tool_result(ConversationItem::tool_result("toolu_f3_q1", "12:00"));

    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(
        f3_wire_server_tool_use_ids(&f3_selected_wire(&request)),
        vec!["srvtoolu_f3_q1".to_owned()],
        "q1 shape is accepted by the wire and must reach it untouched"
    );

    h.handle
        .push_model_output(ConversationItem::assistant("It is noon."));
    h.handle.push_user_message(ConversationItem::user("thanks"));
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert_eq!(
        f3_wire_server_tool_use_ids(&f3_selected_wire(&request)),
        vec!["srvtoolu_f3_q1".to_owned()],
        "user text after a later assistant turn does not drop the q1 pending block on the wire"
    );
}

/// Control: an answered `server_tool_use` is never lone, so the Selected wire
/// still carries it after later user text.
#[tokio::test]
async fn f3_answered_server_tool_use_is_preserved_before_user_text() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("find the invoice tools"));
    h.handle
        .push_model_output(f3_server_tool_use("srvtoolu_f3_done"));
    h.handle
        .push_model_output(f3_tool_search_result("srvtoolu_f3_done"));
    h.handle
        .push_model_output(ConversationItem::assistant("Found lookup."));
    h.handle.push_user_message(ConversationItem::user("use it"));

    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let wire = f3_selected_wire(&request);
    assert_eq!(
        f3_wire_server_tool_use_ids(&wire),
        vec!["srvtoolu_f3_done".to_owned()],
        "the answered pair is the loaded tool set (A-26) and stays on the wire: {wire:?}"
    );
}

/// Inactive pin: the same lone `server_tool_use` plus user text must still
/// reach the Inactive Messages send, including its `[tool_search]` text
/// summary. Production is pinned to Inactive until cutover, so this path
/// must match HS and must not use the Selected drop.
#[tokio::test]
async fn f3_inactive_sends_keep_lone_server_tool_use_text_summary() {
    let item = ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "server_tool_use",
            "id": "srvtoolu_f3_inactive",
            "name": "tool_search_tool_regex",
            "input": {"query": "invoice tools"},
        }))
        .expect("fixture is a server_tool_use"),
    };
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("find the invoice tools"));
    h.handle.push_model_output(item);
    h.handle
        .push_user_message(ConversationItem::user("never mind, just list files"));

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_inactive");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    assert!(
        request.native_history.is_none(),
        "the default actor build is the Inactive path"
    );
    let wire = xai_grok_sampling_types::conversation::build_messages_request(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "Inactive does not emit a raw ServerToolUse block: {wire:?}"
    );
    assert!(
        f3_wire_has_text(&wire, "[tool_search] \"invoice tools\""),
        "Inactive must still send the [tool_search] text summary: {wire:?}"
    );
    assert!(
        f3_wire_has_text(&wire, "never mind, just list files"),
        "the following user text still rides: {wire:?}"
    );
}

/// q5b (r3, 400): a pending `server_tool_use` followed by a user turn whose
/// item order is text then the client `tool_result`. The mixed turn is lone
/// and dropped on the Selected wire. After the drop, the encoded user message
/// must still carry `tool_result` blocks before any text (server-tools.md:483-492;
/// the encoder's `hoist_tool_results_to_front` already does this).
#[tokio::test]
async fn f3_q5b_mixed_text_then_tool_result_is_dropped_and_results_precede_text() {
    let h = TestHarness::new();
    h.handle.replace_conversation(vec![
        ConversationItem::user("what time is it"),
        f3_server_tool_use("srvtoolu_f3_q5b"),
        f3_client_call("toolu_f3_q5b"),
        ConversationItem::user("also list files"),
        ConversationItem::tool_result("toolu_f3_q5b", "12:00"),
    ]);

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_q5b");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    // build_request must not have rewritten the text-then-result item order.
    let tail_kinds: Vec<&'static str> = request
        .items
        .iter()
        .map(|item| match item {
            ConversationItem::User(_) => "user",
            ConversationItem::ToolResult(_) => "tool_result",
            ConversationItem::Discovery { .. } => "discovery",
            ConversationItem::Assistant(_) => "assistant",
            _ => "other",
        })
        .collect();
    assert!(
        tail_kinds.windows(2).any(|w| w == ["user", "tool_result"]),
        "q5b fixture is text then tool_result in the request items: {tail_kinds:?}"
    );

    let wire = f3_selected_wire(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "q5b mixed [text, tool_result] is a 400; the pending server_tool_use is dropped: {wire:?}"
    );
    assert!(
        f3_user_tool_results_precede_text(&wire),
        "after the drop, tool_result blocks must precede text in the user message (server-tools.md:483-492): {wire:?}"
    );
    assert!(
        f3_wire_has_text(&wire, "also list files"),
        "the user text still rides: {wire:?}"
    );
}

// ============================================================================
// R3 late tool-result dedup, keep-first at the append site
// (port of #26 tests from 302e4a7a c15-c22 and 29a8ab69 c23/c24/n1; apex add33 a+b′; øp Q4/Q5)
// ============================================================================

const R3_ID: &str = "r3c1";
const R3_REAL: &str = "R3-REAL-LATE-OUTPUT";

fn r3_call() -> ConversationItem {
    ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
        namespace: None,
        id: R3_ID.into(),
        name: "run_terminal_cmd".to_string(),
        arguments: "{}".into(),
    }])
}

fn r3_synthetic() -> ConversationItem {
    ConversationItem::tool_result_error(R3_ID, r3_synthetic_text())
}

fn r3_synthetic_text() -> String {
    xai_grok_sampling_types::synthetic_dangling_result_text(
        "run_terminal_cmd",
        xai_grok_sampling_types::DanglingToolCallReason::UserCancelled,
    )
}

/// `(content, is_error)` of every result for [`R3_ID`], in order.
fn r3_results(conv: &[ConversationItem]) -> Vec<(String, bool)> {
    conv.iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(tr) if tr.tool_call_id == R3_ID => {
                Some((tr.content.to_string(), tr.is_error))
            }
            _ => None,
        })
        .collect()
}

/// Replay persistence records into the file they would leave on disk.
fn r3_disk_log(
    mut disk: Vec<ConversationItem>,
    records: &[PersistenceRecord],
) -> Vec<ConversationItem> {
    for record in records {
        match record {
            PersistenceRecord::Message(item) | PersistenceRecord::AcknowledgedMessage(item) => {
                disk.push(item.clone())
            }
            PersistenceRecord::ReplaceHistory(items)
            | PersistenceRecord::ReplaceHistoryForStrip(items) => disk = items.clone(),
            _ => {}
        }
    }
    disk
}

fn r3_appended_real(records: &[PersistenceRecord]) -> bool {
    records.iter().any(|record| {
        matches!(
            record,
            PersistenceRecord::Message(ConversationItem::ToolResult(tr))
                | PersistenceRecord::AcknowledgedMessage(ConversationItem::ToolResult(tr))
                if tr.content.contains(R3_REAL)
        )
    })
}

/// Every encoder body carries the late real output zero times and the first
/// (synthetic) result exactly once.
fn r3_assert_bodies_keep_first(
    request: &xai_grok_sampling_types::ConversationRequest,
    first: &str,
) {
    use xai_grok_sampling_types::ApiBackend;
    for backend in [
        ApiBackend::Messages,
        ApiBackend::Responses,
        ApiBackend::ChatCompletions,
        ApiBackend::GenerateContent,
    ] {
        let body = bound_candidate_body(request, &backend).to_string();
        assert_eq!(
            body.matches(R3_REAL).count(),
            0,
            "{backend:?} must not ship the late real result: {body}"
        );
        let needle = serde_json::to_string(first).unwrap();
        let needle = needle.trim_matches('"');
        assert_eq!(
            body.matches(needle).count(),
            1,
            "{backend:?} must ship the first result once: {body}"
        );
    }
    let messages = serde_json::to_value(
        xai_grok_sampling_types::conversation::build_messages_request(request),
    )
    .unwrap();
    assert_eq!(
        r3_count_tool_use_id(&messages),
        1,
        "Messages must carry a single tool_result for {R3_ID}: {messages}"
    );
}

fn r3_count_tool_use_id(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            usize::from(
                map.get("type").and_then(|t| t.as_str()) == Some("tool_result")
                    && map.get("tool_use_id").and_then(|t| t.as_str()) == Some(R3_ID),
            ) + map.values().map(r3_count_tool_use_id).sum::<usize>()
        }
        serde_json::Value::Array(items) => items.iter().map(r3_count_tool_use_id).sum(),
        _ => 0,
    }
}

async fn r3_build(h: &TestHarness) -> xai_grok_sampling_types::ConversationRequest {
    h.handle
        .build_request(vec![], None, false, None, "r3-conv".into(), "r3-req".into())
        .await
        .expect("actor alive")
}

/// c15, same shape: cancel with a prompt writes the synthetic, then the real
/// result arrives. The push site keeps the first result and writes nothing.
#[tokio::test]
async fn r3_c15_late_result_after_prompt_dropped_at_push() {
    let initial = vec![ConversationItem::user("run it")];
    let mut h = TestHarness::with_conversation(initial.clone());
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_user_message(ConversationItem::user("never mind, do this instead"));
    let first = r3_results(&h.handle.get_conversation().await);
    assert_eq!(first.len(), 1, "the prompt repairs the dangling call");
    assert!(first[0].1, "the repair is an is_error synthetic");

    h.handle
        .push_tool_result(ConversationItem::tool_result(R3_ID, R3_REAL));
    let conv = h.handle.get_conversation().await;
    assert_eq!(
        r3_results(&conv),
        first,
        "memory keeps exactly the first result"
    );
    let records = h.drain_persistence();
    assert!(
        !r3_appended_real(&records),
        "the late result must not be persisted: {records:?}"
    );
    assert_eq!(
        r3_results(&r3_disk_log(initial, &records)),
        first,
        "the disk log keeps exactly the first result"
    );
}

/// c16, asst shape: c15 plus an assistant reply before the late result.
#[tokio::test]
async fn r3_c16_late_result_after_reply_dropped_at_push() {
    let initial = vec![ConversationItem::user("run it")];
    let mut h = TestHarness::with_conversation(initial.clone());
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_user_message(ConversationItem::user("never mind, do this instead"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("ok, switching"));
    let first = r3_results(&h.handle.get_conversation().await);
    assert_eq!(first.len(), 1);

    h.handle
        .push_tool_result(ConversationItem::tool_result(R3_ID, R3_REAL));
    let conv = h.handle.get_conversation().await;
    assert_eq!(r3_results(&conv), first);
    let records = h.drain_persistence();
    assert!(!r3_appended_real(&records), "{records:?}");
    assert_eq!(r3_results(&r3_disk_log(initial, &records)), first);
    r3_assert_bodies_keep_first(&r3_build(&h).await, &first[0].0);
}

/// c17, no prompt (harness halt): the halt synthetic stays, the late real
/// result is dropped (Q5), and a reload keeps it that way.
#[tokio::test]
async fn r3_c17_late_result_after_harness_halt_dropped() {
    let initial = vec![ConversationItem::user("run it")];
    let mut h = TestHarness::with_conversation(initial.clone());
    h.handle.push_assistant_response(r3_call());
    h.handle
        .repair_dangling_after_harness_halt("r3_test_halt", HashMap::new());
    let first = r3_results(&h.handle.get_conversation().await);
    assert_eq!(first.len(), 1);
    assert!(first[0].0.contains("halted by the harness"), "{first:?}");

    h.handle
        .push_tool_result(ConversationItem::tool_result(R3_ID, R3_REAL));
    let conv = h.handle.get_conversation().await;
    assert_eq!(r3_results(&conv), first, "the halt synthetic is kept");
    let records = h.drain_persistence();
    assert!(!r3_appended_real(&records), "{records:?}");
    let disk = r3_disk_log(initial, &records);
    assert_eq!(r3_results(&disk), first);

    // Reload from the disk log and send.
    let reloaded = TestHarness::with_conversation(disk);
    assert_eq!(r3_results(&reloaded.handle.get_conversation().await), first);
    r3_assert_bodies_keep_first(&r3_build(&reloaded).await, &first[0].0);
}

fn r3_saved_same() -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("run it"),
        r3_call(),
        r3_synthetic(),
        ConversationItem::user("never mind"),
        ConversationItem::tool_result(R3_ID, R3_REAL),
    ]
}

fn r3_saved_asst() -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("run it"),
        r3_call(),
        r3_synthetic(),
        ConversationItem::user("never mind"),
        ConversationItem::assistant("ok, switching"),
        ConversationItem::tool_result(R3_ID, R3_REAL),
    ]
}

/// c18: files saved before the fix are healed at load, before any request,
/// and every encoder plus the native pending tail carries c1 once.
#[tokio::test]
async fn r3_c18_load_heals_saved_duplicates() {
    use xai_grok_sampling_types::conversation::native_search_history::{
        NativeLedger, NativeNextInput, NativeSource, native_pending_context,
    };
    for (shape, saved) in [("same", r3_saved_same()), ("asst", r3_saved_asst())] {
        let h = TestHarness::with_conversation(saved);
        let conv = h.handle.get_conversation().await;
        let first = r3_results(&conv);
        assert_eq!(
            first,
            vec![(r3_synthetic_text(), true)],
            "{shape}: load keeps only the first result before any request"
        );
        r3_assert_bodies_keep_first(&r3_build(&h).await, &first[0].0);

        let source = NativeSource {
            schema_version: 2,
            lineage: "r3".into(),
            source_revision: 1,
            producing_bindings: Vec::new(),
            responses: Vec::new(),
            ordered_blocks: Vec::new(),
            eligible_snapshots: Vec::new(),
            older_sources: Vec::new(),
        };
        let pending = native_pending_context(&source, &NativeLedger::default(), &conv);
        if let NativeNextInput::Results { messages, .. } = &pending.next {
            let text = serde_json::to_string(messages).unwrap();
            assert!(!text.contains(R3_REAL), "{shape}: native tail: {text}");
        }
    }
}

/// c19: a duplicate injected without the push site (replace) is removed by
/// the integrity pass before the next request build.
#[tokio::test]
async fn r3_c19_integrity_pass_dedups_before_build() {
    for (shape, saved) in [("same", r3_saved_same()), ("asst", r3_saved_asst())] {
        let h = TestHarness::new();
        h.handle.replace_conversation(saved);
        let request = r3_build(&h).await;
        let first = r3_results(&request.items);
        assert_eq!(
            first,
            vec![(r3_synthetic_text(), true)],
            "{shape}: the built request keeps only the first result"
        );
        r3_assert_bodies_keep_first(&request, &first[0].0);
    }
}

/// c20: compaction stubs keep `tool_call_id`, so a duplicate pair in the
/// verbatim window becomes two stubs with one id. The out-of-band repair and the
/// integrity pass after the compacted install both leave one.
#[tokio::test]
async fn r3_c20_compaction_stubs_dedup_to_first() {
    let stub = |content: &str| ConversationItem::tool_result(R3_ID, content);
    let compacted = vec![
        ConversationItem::user("summary of earlier work"),
        r3_call(),
        stub("Tool call omitted... first"),
        ConversationItem::user("never mind"),
        stub("Tool call omitted... second"),
    ];
    let mut repaired = compacted.clone();
    crate::compaction_utils::repair_history(&mut repaired);
    assert_eq!(
        r3_results(&repaired),
        vec![("Tool call omitted... first".to_string(), false)],
        "repair_history keeps the first stub"
    );

    let h = TestHarness::new();
    h.handle.replace_conversation_for_compaction(compacted);
    let request = r3_build(&h).await;
    assert_eq!(
        r3_results(&request.items),
        vec![("Tool call omitted... first".to_string(), false)],
        "the integrity pass after a compacted install keeps the first stub"
    );
}

/// Formal's legacy-heal case: a duplicate written by pre-fix code is on disk;
/// the process crashes, the fixed code reloads, a binding registers and the
/// send carries a single Messages tool_result for the id (no 400).
#[tokio::test]
async fn r3_legacy_heal_predix_dup_on_disk_sends_single_result() {
    let (messages_binding, _) = bound_build_rows();
    for (shape, saved) in [("same", r3_saved_same()), ("asst", r3_saved_asst())] {
        let h = TestHarness::with_conversation(saved);
        h.handle
            .install_transport_binding(messages_binding.clone())
            .await
            .expect("registration accepted");
        let request = r3_build(&h).await;
        let body = serde_json::to_value(
            xai_grok_sampling_types::conversation::build_messages_request(&request),
        )
        .unwrap();
        assert_eq!(r3_count_tool_use_id(&body), 1, "{shape}: {body}");
        assert!(!body.to_string().contains(R3_REAL), "{shape}: {body}");
    }
}

/// c23 (add34): a later assistant that declares the same id again is a new
/// call, so the push site accepts and persists its result.
#[tokio::test]
async fn r3_c23_push_accepts_result_for_redeclared_id() {
    let initial = vec![ConversationItem::user("run it")];
    let mut h = TestHarness::with_conversation(initial.clone());
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_tool_result(ConversationItem::tool_result(R3_ID, "first call"));
    h.handle.push_user_message(ConversationItem::user("again"));
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_tool_result(ConversationItem::tool_result(R3_ID, "second call"));

    let expected = vec![
        ("first call".to_string(), false),
        ("second call".to_string(), false),
    ];
    assert_eq!(r3_results(&h.handle.get_conversation().await), expected);
    let records = h.drain_persistence();
    assert!(
        records.iter().any(|record| matches!(
            record,
            PersistenceRecord::Message(ConversationItem::ToolResult(tr))
                if tr.tool_call_id == R3_ID && tr.content.as_ref() == "second call"
        )),
        "the re-declared call's result must be persisted: {records:?}"
    );
    assert_eq!(r3_results(&r3_disk_log(initial, &records)), expected);
}

/// c24 (add34), known residual pinned on purpose: after a cancel on c1, a later
/// assistant re-declares c1 (unanswered), then the old tool's late result
/// arrives. Per-declaration scope cannot tell the two apart, so it is kept as
/// the new call's result. A change that closes this hole must update this test.
#[tokio::test]
async fn r3_c24_late_result_crossing_redeclaration_is_kept_known_residual() {
    let initial = vec![ConversationItem::user("run it")];
    let h = TestHarness::with_conversation(initial);
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_user_message(ConversationItem::user("never mind, do this instead"));
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_tool_result(ConversationItem::tool_result(R3_ID, R3_REAL));

    assert_eq!(
        r3_results(&h.handle.get_conversation().await),
        vec![(r3_synthetic_text(), true), (R3_REAL.to_string(), false)],
        "known residual: the old call's late output answers the new declaration"
    );
}

/// n1: the Selected native peer flush submits buffered results through
/// `try_push_user_messages_batch` (the user-message batch), not
/// `push_tool_result`. A late result arriving that way is dropped too.
#[tokio::test]
async fn r3_n1_user_message_batch_drops_late_result() {
    let initial = vec![ConversationItem::user("run it")];
    let mut h = TestHarness::with_conversation(initial.clone());
    h.handle.push_assistant_response(r3_call());
    h.handle
        .push_user_message(ConversationItem::user("never mind, do this instead"));
    let first = r3_results(&h.handle.get_conversation().await);
    assert_eq!(first.len(), 1);

    h.handle
        .try_push_user_messages_batch(vec![
            ConversationItem::tool_result(R3_ID, R3_REAL),
            ConversationItem::user("peer note"),
        ])
        .expect("mailbox open");
    let conv = h.handle.get_conversation().await;
    assert_eq!(r3_results(&conv), first, "the batch keeps the first result");
    assert!(
        conv.iter()
            .any(|item| matches!(item, ConversationItem::User(_))
                && item.text_content() == "peer note"),
        "the rest of the batch still lands"
    );
    let records = h.drain_persistence();
    assert!(!r3_appended_real(&records), "{records:?}");
    assert_eq!(r3_results(&r3_disk_log(initial, &records)), first);
}

/// n1: provider-reported output (`push_model_output`) and unreported output
/// both go through the same keep-first guard.
#[tokio::test]
async fn r3_n1_model_output_drops_late_result() {
    for reported in [true, false] {
        let initial = vec![ConversationItem::user("run it")];
        let mut h = TestHarness::with_conversation(initial.clone());
        h.handle.push_assistant_response(r3_call());
        h.handle
            .push_user_message(ConversationItem::user("never mind, do this instead"));
        let first = r3_results(&h.handle.get_conversation().await);
        assert_eq!(first.len(), 1);

        let late = ConversationItem::tool_result(R3_ID, R3_REAL);
        if reported {
            h.handle.push_model_output(late);
        } else {
            h.handle.push_unreported_model_output(late);
        }
        let conv = h.handle.get_conversation().await;
        assert_eq!(r3_results(&conv), first, "reported={reported}");
        let records = h.drain_persistence();
        assert!(
            !r3_appended_real(&records),
            "reported={reported}: {records:?}"
        );
    }
}

/// `(content, stamp)` of every result for `id`, in order.
fn r3_stamped_results(
    items: &[ConversationItem],
    id: &str,
) -> Vec<(String, Option<xai_grok_sampling_types::ToolResultRepair>)> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(tr) if tr.tool_call_id == id => {
                Some((tr.content.to_string(), tr.repair))
            }
            _ => None,
        })
        .collect()
}

/// n3 (add33 c15/c17, Selected/stamp legs): cancel the live Selected turn by
/// `route`, push the late real `c1`, then check that memory and the on-disk
/// history keep the first, stamped synthetic. Restart from disk, register the
/// Selected owner, and require the kp-port-b heal (`kpb_assert_healed`).
async fn r3_selected_late_result_leg(route: KpbCancelRoute, leg: &str) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    kpb_selected(&mut actor);
    match route {
        KpbCancelRoute::Prompt => actor.push_user_message(ConversationItem::user("next prompt")),
        KpbCancelRoute::HarnessHalt => {
            actor.repair_dangling_after_harness_halt("kpb", HashMap::new())
        }
    }
    actor.settle_native_cancel_ack().await;
    let first = r3_stamped_results(&actor.state.conversation, "c1");
    assert_eq!(first.len(), 1, "{leg}: the cancel answers c1 once");
    assert!(
        first[0].1.is_some(),
        "{leg}: the synthetic is stamped: {first:?}"
    );
    assert_eq!(
        r3_stamped_results(&disk.history.lock().unwrap(), "c1"),
        first,
        "{leg}: the stamped synthetic is on disk"
    );

    disk.log.lock().unwrap().clear();
    actor
        .handle_command(crate::commands::ChatStateCommand::PushToolResult {
            item: ConversationItem::tool_result("c1", R3_REAL),
        })
        .await;
    assert_eq!(
        r3_stamped_results(&actor.state.conversation, "c1"),
        first,
        "{leg}: memory keeps the first result and its stamp"
    );
    assert!(
        !disk.log().contains(&"m"),
        "{leg}: the late result is not persisted"
    );
    let on_disk = disk.history.lock().unwrap().clone();
    assert_eq!(
        r3_stamped_results(&on_disk, "c1"),
        first,
        "{leg}: the disk keeps the first result and its stamp"
    );

    let config = kpb_messages_config();
    let mut reloaded = kpb_actor_with(on_disk, &disk, config.clone()).await;
    let key = reloaded.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = reloaded
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(
        guard.is_ok(),
        "{leg}: registration: {:?}",
        guard.as_ref().err()
    );
    reloaded.settle_native_cancel_ack().await;
    assert_eq!(
        r3_stamped_results(&reloaded.state.conversation, "c1"),
        first,
        "{leg}: the reload keeps the stamped synthetic"
    );
    kpb_assert_healed(&reloaded, &disk, leg);
    kpb_assert_synthetic_result_sent(&reloaded, leg);
    let (_, body) = kpb_plan(&reloaded);
    assert!(
        !body.contains(R3_REAL),
        "{leg}: the late result never ships: {body}"
    );
}

/// c15, Selected/stamp leg: cancel with a prompt, then the late real result.
#[tokio::test]
async fn r3_c15_selected_late_result_keeps_stamped_synthetic() {
    r3_selected_late_result_leg(KpbCancelRoute::Prompt, "c15 selected").await;
}

/// c17, Selected/stamp leg: harness halt (no prompt), then the late real result.
#[tokio::test]
async fn r3_c17_selected_late_result_after_halt_keeps_stamped_synthetic() {
    r3_selected_late_result_leg(KpbCancelRoute::HarnessHalt, "c17 selected").await;
}

// ---- n15 split, formal HANDOFF-formal-n15-split-impl.md@ece3eff ----

fn n15_compacted() -> Vec<ConversationItem> {
    vec![ConversationItem::user("n15 compacted summary")]
}

/// LATE: the rewrite's ack and the landed check both pass their 5 s deadline, then the rewrite
/// lands. Disk is rewritten and memory is not, so the unknown outcome must fail native closed
/// (Indeterminate) instead of being dropped as a deferral.
#[tokio::test]
async fn n15_split_unknown_rewrite_outcome_fails_native_closed() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut base, items, _) = kpb_completed();
    base.compound_lineage = true;
    base.authority_digest = Some(crate::persistence::native::digest(b"n15 authority"));
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    disk.hold_rewrite.store(true, SeqCst);
    actor.replace_conversation(n15_compacted(), true);
    assert!(actor.state.native.pending_rewrite.is_some(), "setup: the compaction waits as a compound");
    actor.settle_native_rewrite().await;
    assert!(disk.log().contains(&"rw"), "setup: the compound rewrite was sent, log={:?}", disk.log());
    disk.land_held_rewrites();
    assert_eq!(
        crate::persistence::native::history_jsonl(&actor.state.conversation).unwrap(),
        crate::persistence::native::history_jsonl(&items).unwrap(),
        "memory never took the unacknowledged rewrite"
    );
    assert_eq!(
        actor.state.native.unavailable,
        Some(S3lUnavailable::Indeterminate),
        "an unknown rewrite outcome fails native closed"
    );
}

/// LATE, formal's addendum (HANDOFF-formal-kplc-reopen.md@79bafb8): once an unknown rewrite
/// outcome failed native closed, nothing in-process clears it (later rewrites and settles leave
/// it), and a reopen over the same disk clears it and takes the history that landed.
#[tokio::test]
async fn n15_split_unknown_rewrite_outcome_stays_closed_until_a_reopen() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut base, items, _) = kpb_completed();
    base.compound_lineage = true;
    base.authority_digest = Some(crate::persistence::native::digest(b"n15 authority"));
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    disk.hold_rewrite.store(true, SeqCst);
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    disk.land_held_rewrites();
    assert_eq!(actor.state.native.unavailable, Some(S3lUnavailable::Indeterminate), "setup");
    disk.hold_rewrite.store(false, SeqCst);
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    actor.settle_native_rewrite().await;
    assert_eq!(
        actor.state.native.unavailable,
        Some(S3lUnavailable::Indeterminate),
        "an in-process rewrite or settle cleared the fail-closed state"
    );
    let landed = disk.history.lock().unwrap().clone();
    let jsonl = |items: &[ConversationItem]| crate::persistence::native::history_jsonl(items).unwrap();
    assert_eq!(jsonl(&landed), jsonl(&n15_compacted()), "setup: the late rewrite landed");
    let reopened = kpb_actor(landed.clone(), &disk).await;
    assert_eq!(reopened.state.native.unavailable, None, "the reopen did not clear it");
    assert_eq!(jsonl(&reopened.state.conversation), jsonl(&landed), "the reopen did not take the landed history");
}

/// Plain path, formal's addendum (HANDOFF-formal-kplc-reopen.md@79bafb8): a compaction on a
/// session whose checkpoint is not a compound lineage rewrites items inside that checkpoint's
/// boundary. After it commits and the session reopens, a Selected registration must not be
/// refused by the stale checkpoint (the wedge across a reopen).
///
/// kp-wedge (formal's B_anchor, HANDOFF-formal-kpbud-joint.md@7528f15): the disk holds the legacy
/// head an ordinary commit publishes, as the jsonl storage does.
#[tokio::test]
async fn n15_split_non_compound_checkpoint_compaction_registers_after_a_reopen() {
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner;
    let (base, items, _) = kpb_completed();
    assert!(!base.compound_lineage, "setup: a non-compound checkpoint");
    let disk = KpbDisk::with_legacy_head(&base);
    *disk.history.lock().unwrap() = items.clone();
    disk.acked.store(true, SeqCst);
    let mut actor = kpb_session(&items, &disk).await;
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    let jsonl = |items: &[ConversationItem]| crate::persistence::native::history_jsonl(items).unwrap();
    let on_disk = disk.history.lock().unwrap().clone();
    assert_eq!(jsonl(&on_disk), jsonl(&n15_compacted()), "setup: the compaction committed");
    assert_eq!(jsonl(&actor.state.conversation), jsonl(&on_disk), "setup: memory took it");
    let config = kpb_messages_config();
    let mut reopened = kpb_actor_with(on_disk, &disk, config.clone()).await;
    let key = reopened.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = reopened
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(
        guard.is_ok(),
        "registration after the reopen was refused: {:?}",
        guard.as_ref().err()
    );
}

// ---- kp-wedge: B_anchor legs (formal, HANDOFF-formal-kpbud-joint.md@7528f15, "The ignored RED
// test": registration in-process before the reopen, a crash between the commit point and the
// install, a Selected commit after registration, and a stale or foreign head refused) ----

fn n15w_jsonl(items: &[ConversationItem]) -> Vec<u8> {
    crate::persistence::native::history_jsonl(items).unwrap()
}

/// One Selected owner registration over `actor` (Messages config, as the reopen tests use).
async fn n15w_register(
    actor: &mut ChatStateActor,
) -> Result<crate::NativeHistoryOwnerGuard, S3lUnavailable> {
    use xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner;
    let config = actor.state.sampling_config.clone();
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "owner-run".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await
}

/// A non-compound session over a legacy head, in-session, with the Messages config.
async fn n15w_session() -> (KpbDisk, ChatStateActor, Vec<ConversationItem>, S3lCheckpoint) {
    let (base, items, _) = kpb_completed();
    assert!(!base.compound_lineage, "setup: a non-compound checkpoint");
    assert!(base.record.generation > 0, "setup: a published generation");
    let disk = KpbDisk::with_legacy_head(&base);
    *disk.history.lock().unwrap() = items.clone();
    disk.acked.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut actor = kpb_session(&items, &disk).await;
    actor.state.sampling_config = kpb_messages_config();
    (disk, actor, items, base)
}

/// The first rewrite on a non-compound checkpoint is a compound anchored on the legacy head: the
/// disk authority becomes a Rewrite commit whose previous authority is the head memory knew.
fn n15w_assert_anchored_rewrite(disk: &KpbDisk, head: &str, leg: &str) {
    let stored = disk.stored();
    assert!(stored.compound_lineage, "{leg}: the rewrite did not commit as a compound");
    let proof = stored.rewrite_proof.as_ref().expect("a Rewrite commit wrote the checkpoint");
    assert_eq!(
        proof.previous_authority_digest.as_deref(),
        Some(head),
        "{leg}: the first compound is not anchored on the legacy head"
    );
    assert_eq!(
        disk.authority.lock().unwrap().as_deref(),
        stored.authority_digest.as_deref(),
        "{leg}: the disk authority is not the Rewrite commit"
    );
}

/// Leg 1: the compaction commits as an anchored compound, and a Selected registration in the same
/// process (before any reopen) is not refused.
#[tokio::test]
async fn n15w_non_compound_compaction_registers_in_process_before_a_reopen() {
    let (disk, mut actor, _, _) = n15w_session().await;
    let head = disk.authority.lock().unwrap().clone().unwrap();
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&n15_compacted()), "setup: committed");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&n15_compacted()), "setup: installed");
    n15w_assert_anchored_rewrite(&disk, &head, "in-process");
    let guard = n15w_register(&mut actor).await;
    assert!(guard.is_ok(), "in-process registration was refused: {:?}", guard.as_ref().err());
}

/// Leg 2: the compound reaches its commit point (the authority rename) and the process dies before
/// memory installs it. The reopen takes the committed history, and registration is not refused.
#[tokio::test]
async fn n15w_crash_between_the_commit_point_and_the_install_registers_after_a_reopen() {
    use std::sync::atomic::Ordering::SeqCst;
    let (disk, mut actor, items, _) = n15w_session().await;
    let head = disk.authority.lock().unwrap().clone().unwrap();
    disk.hold_rewrite.store(true, SeqCst);
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&items), "memory never took it");
    disk.land_held_rewrites();
    disk.hold_rewrite.store(false, SeqCst);
    drop(actor);
    n15w_assert_anchored_rewrite(&disk, &head, "crash");
    let on_disk = disk.history.lock().unwrap().clone();
    assert_eq!(n15w_jsonl(&on_disk), n15w_jsonl(&n15_compacted()), "setup: the commit landed");
    let mut reopened = kpb_actor_with(on_disk.clone(), &disk, kpb_messages_config()).await;
    assert_eq!(reopened.state.native.unavailable, None, "the reopen failed native closed");
    let guard = n15w_register(&mut reopened).await;
    assert!(guard.is_ok(), "registration after the crash and reopen was refused: {:?}", guard.as_ref().err());
}

/// Leg 3: after the reopen and registration, the next Selected commit extends the Rewrite
/// checkpoint (the chain from the legacy head through the first compound stays valid).
#[tokio::test]
async fn n15w_selected_commit_after_registration_extends_the_rewrite() {
    let (disk, mut actor, _, _) = n15w_session().await;
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    let on_disk = disk.history.lock().unwrap().clone();
    let mut reopened = kpb_actor_with(on_disk, &disk, kpb_messages_config()).await;
    let guard = n15w_register(&mut reopened).await;
    assert!(guard.is_ok(), "registration after the reopen was refused: {:?}", guard.as_ref().err());
    let registered = reopened.state.native.checkpoint.clone().expect("registration read the checkpoint");
    assert!(registered.compound_lineage, "the registered checkpoint is not the compound");
    assert_eq!(
        registered.authority_digest, *disk.authority.lock().unwrap(),
        "memory's authority is not the disk's Rewrite commit"
    );
    let next = registered.successor_generation().expect("a successor of the Rewrite checkpoint");
    assert_eq!(
        next.record.previous_checkpoint.as_ref().map(|reference| reference.digest.clone()),
        Some(crate::persistence::native::digest(&registered.bytes)),
        "the next commit does not chain to the Rewrite checkpoint"
    );
    assert_eq!(next.record.generation, registered.record.generation + 1);
    assert_eq!(next.extends(&registered), Ok(()), "the next commit does not extend the Rewrite");
}

/// Leg 4a (B, foreign head): disk holds the same checkpoint under an authority memory never saw.
/// The first compound is not anchored on it: nothing commits, memory and the chat file keep their
/// history.
#[tokio::test]
async fn n15w_foreign_head_is_refused() {
    let (disk, mut actor, items, base) = n15w_session().await;
    let foreign = kpb_legacy_head_digest(&base, "kpb-foreign-writer");
    *disk.authority.lock().unwrap() = Some(foreign.clone());
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&items), "the chat file was rewritten over a foreign head");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&items), "memory took a rewrite over a foreign head");
    assert_eq!(disk.authority.lock().unwrap().as_deref(), Some(foreign.as_str()), "the foreign head was replaced");
    assert!(!disk.stored().compound_lineage, "a compound committed over a foreign head");
}

/// Leg 4b (B, stale head): another writer advanced the legacy head after memory read it. Nothing
/// commits over the newer head.
#[tokio::test]
async fn n15w_stale_head_is_refused() {
    let (disk, mut actor, items, base) = n15w_session().await;
    let newer = base.successor_generation().unwrap();
    let newer_head = kpb_legacy_head_digest(&newer, "kpb-newer-writer");
    *disk.checkpoint.lock().unwrap() = Some(std::sync::Arc::new(newer));
    *disk.authority.lock().unwrap() = Some(newer_head.clone());
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&items), "the chat file was rewritten over a newer head");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&items), "memory took a rewrite over a newer head");
    assert_eq!(disk.authority.lock().unwrap().as_deref(), Some(newer_head.as_str()), "the newer head was replaced");
}

/// Leg 5 (B_anchor step 1, in process): the anchor is the head an ordinary commit in this process
/// published (here a cancel transition), not only one read at load. The compaction after it
/// commits anchored on that head and registers after a reopen.
#[tokio::test]
async fn n15w_anchor_follows_an_in_process_ordinary_commit() {
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with_legacy_head(&base);
    *disk.history.lock().unwrap() = items.clone();
    disk.acked.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut actor = kpb_session(&items, &disk).await;
    actor.state.sampling_config = kpb_messages_config();
    kpb_selected(&mut actor);
    actor.push_user_message(ConversationItem::user("n15w next prompt"));
    actor.settle_native_cancel_ack().await;
    actor.settle_native_rewrite().await;
    assert!(disk.log().contains(&"k"), "setup: an ordinary commit ran in process, log={:?}", disk.log());
    assert_eq!(actor.state.native.unavailable, None, "setup");
    let head = disk.authority.lock().unwrap().clone().unwrap();
    assert_ne!(head, kpb_legacy_head_digest(&base, "kpb-legacy"), "setup: the head moved in process");
    let mut compacted = n15_compacted();
    compacted.push(ConversationItem::user("n15w next prompt"));
    actor.replace_conversation(compacted.clone(), true);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&compacted), "the compaction did not commit");
    n15w_assert_anchored_rewrite(&disk, &head, "in-process head");
    let on_disk = disk.history.lock().unwrap().clone();
    let mut reopened = kpb_actor_with(on_disk, &disk, kpb_messages_config()).await;
    let guard = n15w_register(&mut reopened).await;
    assert!(guard.is_ok(), "registration after the reopen was refused: {:?}", guard.as_ref().err());
}

/// N1 (formal, mutations.rs:1191): repair_history rewrites through the guarded settle, as an
/// anchored compound on a non-compound checkpoint, never the fire-and-forget replace.
#[tokio::test]
async fn n15w_repair_history_goes_through_the_guarded_settle() {
    let (disk, mut actor, _, _) = n15w_session().await;
    let head = disk.authority.lock().unwrap().clone().unwrap();
    actor
        .state
        .conversation
        .push(ConversationItem::tool_result("n15w-orphan", "no call answers this"));
    disk.log.lock().unwrap().clear();
    let report = actor.repair_history(false);
    assert!(report.changed(), "setup: the repair changed the history");
    actor.settle_native_rewrite().await;
    let log = disk.log();
    assert!(!log.contains(&"h"), "repair_history took the unguarded replace, log={log:?}");
    assert!(log.contains(&"rw"), "repair_history did not go through the settle, log={log:?}");
    n15w_assert_anchored_rewrite(&disk, &head, "repair_history");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&disk.history.lock().unwrap()));
}

/// N1 (formal; model_switch.rs:687): the system-prompt swap through the guarded settle commits
/// as the anchored first compound, never the fire-and-forget replace, and registers after a reopen.
#[tokio::test]
async fn n15w_system_head_swap_goes_through_the_guarded_settle() {
    let (disk, mut actor, _, _) = n15w_session().await;
    let head = disk.authority.lock().unwrap().clone().unwrap();
    assert!(actor.replace_system_head_guarded("n15w swapped system prompt"));
    actor.settle_native_rewrite().await;
    let log = disk.log();
    assert!(!log.contains(&"h"), "the swap took the unguarded replace, log={log:?}");
    n15w_assert_anchored_rewrite(&disk, &head, "system head");
    assert!(matches!(actor.state.conversation.first(), Some(ConversationItem::System(_))), "memory took the head");
    let on_disk = disk.history.lock().unwrap().clone();
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&on_disk));
    let mut reopened = kpb_actor_with(on_disk, &disk, kpb_messages_config()).await;
    let guard = n15w_register(&mut reopened).await;
    assert!(guard.is_ok(), "registration after the reopen was refused: {:?}", guard.as_ref().err());
}

/// N1 (formal; goal pruning, model switch :203/:657, rewind, session mode): a full replace through
/// the guarded settle commits as the anchored first compound, memory takes it on the ack, and the
/// token totals re-base on the installed history as the plain replace did.
#[tokio::test]
async fn n15w_guarded_full_replace_commits_anchored_and_reseeds() {
    let (disk, mut actor, _, _) = n15w_session().await;
    let head = disk.authority.lock().unwrap().clone().unwrap();
    let replaced = vec![ConversationItem::user("n15w replaced history")];
    actor.replace_conversation_guarded(replaced.clone());
    assert_eq!(disk.history.lock().unwrap().len(), kpb_completed().1.len(), "nothing lands before the settle");
    actor.settle_native_rewrite().await;
    let log = disk.log();
    assert!(!log.contains(&"h"), "the replace took the unguarded path, log={log:?}");
    n15w_assert_anchored_rewrite(&disk, &head, "full replace");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&replaced), "memory did not take it");
    assert_eq!(
        actor.state.estimate_at_last_response,
        super::state::estimate_conversation_tokens(&replaced),
        "the token totals did not re-base on the replaced history"
    );
}

/// B_anchor steps 1-2 on the checkpoint: a non-compound checkpoint's first compound is anchored on
/// its legacy head; without an anchor (or at generation 0) prepare_rewrite stays Incomplete, and a
/// compound lineage never falls back to an anchor.
#[test]
fn n15w_prepare_rewrite_uses_the_legacy_anchor_only_where_it_applies() {
    let (mut base, items, _) = kpb_completed();
    assert!(!base.compound_lineage && base.record.generation > 0, "setup");
    base.authority_digest = None;
    base.legacy_anchor = None;
    assert_eq!(base.prepare_rewrite(&items, &n15_compacted()).err(), Some(S3lUnavailable::Incomplete), "no anchor");
    let anchor = kpb_legacy_head_digest(&base, "kpb-legacy");
    base.legacy_anchor = Some(anchor.clone());
    assert_eq!(base.rewrite_anchor(), Some(anchor.as_str()));
    let write = base.prepare_rewrite(&items, &n15_compacted()).expect("the anchored first compound");
    assert_eq!(write.commit.previous_authority_digest.as_deref(), Some(anchor.as_str()));
    assert_eq!(write.checkpoint.legacy_anchor, None, "the compound carries no anchor");
    assert!(write.checkpoint.compound_lineage);
    let mut compound = base.clone();
    compound.compound_lineage = true;
    assert_eq!(compound.rewrite_anchor(), None, "a compound lineage has no legacy anchor");
    assert_eq!(compound.prepare_rewrite(&items, &n15_compacted()).err(), Some(S3lUnavailable::Incomplete));
    let mut fresh = S3lCheckpoint::empty_projection_input("mock".into(), &items).unwrap();
    fresh.legacy_anchor = Some(anchor);
    assert_eq!(fresh.rewrite_anchor(), None, "generation 0 has no legacy anchor");
    assert!(fresh.prepare_rewrite(&items, &n15_compacted()).is_err(), "generation 0 never rewrites");
    let successor = base.successor_generation().unwrap();
    assert_eq!(successor.legacy_anchor, None, "a successor never carries the anchor");
}

/// Plain path (no pending projection, no compound lineage): a compaction whose replace is lost
/// must not leave memory ahead of disk. Memory installs only on the guarded replace's ack.
#[tokio::test]
async fn n15_split_plain_rewrite_installs_only_on_the_ack() {
    use std::sync::atomic::Ordering::SeqCst;
    let (base, items, _) = kpb_completed();
    let disk = KpbDisk::with(&base);
    *disk.history.lock().unwrap() = items.clone();
    let mut actor = kpb_session(&items, &disk).await;
    assert!(!actor.native_rewrites_are_compound(), "setup: the plain path");
    disk.acked.store(true, SeqCst);
    disk.fail_replace.store(true, SeqCst);
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    let jsonl = |items: &[ConversationItem]| crate::persistence::native::history_jsonl(items).unwrap();
    assert_eq!(
        jsonl(&actor.state.conversation),
        jsonl(&disk.history.lock().unwrap()),
        "a lost replace left memory and disk apart"
    );
    assert!(actor.state.native.pending_rewrite.is_none());
    disk.fail_replace.store(false, SeqCst);
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    assert_eq!(jsonl(&actor.state.conversation), jsonl(&n15_compacted()), "the next compaction installs");
    assert_eq!(jsonl(&disk.history.lock().unwrap()), jsonl(&n15_compacted()), "and reaches disk");
}

/// kp-bud reseed cap (formal HANDOFF-formal-kpbud-compaction-discovery.md section B): the model
/// reported `total_tokens` is 2 and a delta of 3 was added after it (a reconcile that grew
/// memory, or a push), so the estimate is 5. A compaction that keeps the history at 5 must not
/// reseed the estimate down to the model-reported 2: the gate would then pass a 5-token history
/// against a window of 4. The cap is `total_tokens + estimated_tokens_since_model`.
#[tokio::test]
async fn kp_bud_compaction_reseed_cap_keeps_the_delta_since_the_model_response() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("m".repeat(8)));
    h.handle.record_token_usage(2);
    h.handle
        .push_user_message(ConversationItem::user("d".repeat(12)));
    let before = h.handle.get_estimated_total_tokens().await;
    assert_eq!(before, 5, "setup: model-reported 2 plus a delta of 3");
    let history = h.handle.get_conversation().await;
    let snapshot = CompactionSnapshot::of(&history);
    let installed = h
        .handle
        .replace_conversation_for_compaction_acked(history, snapshot)
        .await;
    assert!(installed, "setup: the compaction installed");
    let after = h.handle.get_estimated_total_tokens().await;
    assert!(
        after >= 5,
        "the compaction reseed capped the estimate at the model-reported total: {after} < 5"
    );
}

/// kp-bud reseed cap, upper side: the cap must also stop a reseed from raising the estimate
/// above the pre-replace estimate. Provider ratio 11 on a history of 1k; after the response a
/// 25k tool result is pushed, so the live estimate is 36k. A compaction that keeps that history
/// scales 26k by 11 (= 286k). The cap is `total_tokens + estimated_tokens_since_model` = 36k, so
/// the result must be 36k. Removing the cap entirely leaves 286k.
#[tokio::test]
async fn kp_bud_compaction_reseed_cap_bounds_a_scaled_estimate_above_the_pre_replace_estimate() {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("y".repeat(4000)));
    h.handle.record_token_usage(11_000);
    h.handle
        .push_tool_result(ConversationItem::tool_result("c1", "z".repeat(100_000)));
    let before = h.handle.get_estimated_total_tokens().await;
    assert_eq!(before, 36_000, "setup: model-reported 11k plus a 25k delta");
    let history = h.handle.get_conversation().await;
    let snapshot = CompactionSnapshot::of(&history);
    let installed = h
        .handle
        .replace_conversation_for_compaction_acked(history, snapshot)
        .await;
    assert!(installed, "setup: the compaction installed");
    let after = h.handle.get_estimated_total_tokens().await;
    assert_eq!(
        after, 36_000,
        "the compaction reseed went above the pre-replace estimate (provider ratio applied to \
         post-response deltas): {after}"
    );
}

// ---- kp-wedge item 3 (formal, HANDOFF-formal-kpwedge-normalize.md): the spawn install is
// `replace_conversation_guarded(R)`. The compound happy path, the RESURRECT and LOSE legs and a
// crash leg (`SI_gonly_cmp_ok_live__ReconcileApplied`, `WF_B_anchor_resurrect__*`). ----

/// A session whose first compound already landed (memory and disk hold the compound lineage), and
/// the reconciled history R a spawn would install over it.
async fn n15w_spawn_session() -> (KpbDisk, ChatStateActor, Vec<ConversationItem>, Vec<ConversationItem>, String) {
    let (disk, mut actor, _, _) = n15w_session().await;
    actor.replace_conversation(n15_compacted(), true);
    actor.settle_native_rewrite().await;
    assert!(disk.stored().compound_lineage, "setup: the first compound landed");
    let compacted = n15_compacted();
    let mut spawned = compacted.clone();
    spawned.push(ConversationItem::user("n15w spawn reconciled history R"));
    let authority = disk.authority.lock().unwrap().clone().unwrap();
    (disk, actor, compacted, spawned, authority)
}

/// Happy path: memory knows the compound, so the spawn install commits R as a compound and memory,
/// the chat file and the checkpoint all hold R (MemChatAgree), through no unguarded replace.
#[tokio::test]
async fn n15w_spawn_install_commits_r_as_a_compound_and_memory_equals_disk() {
    let (disk, mut actor, _, spawned, previous) = n15w_spawn_session().await;
    actor.replace_conversation_guarded(spawned.clone());
    actor.settle_native_rewrite().await;
    let log = disk.log();
    assert!(!log.contains(&"h"), "the spawn install took the unguarded replace, log={log:?}");
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&spawned), "the chat file is not R");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&spawned), "memory is not R");
    let stored = disk.stored();
    assert!(stored.compound_lineage, "R did not commit as a compound");
    assert_eq!(
        stored.rewrite_proof.as_ref().and_then(|proof| proof.previous_authority_digest.clone()),
        Some(previous),
        "R's compound does not chain to the first compound"
    );
    assert_eq!(disk.authority.lock().unwrap().as_deref(), stored.authority_digest.as_deref());
    assert!(n15w_register(&mut actor).await.is_ok(), "registration after the spawn install was refused");
}

/// RESURRECT: an older head and checkpoint come back over the landed compound. The settle sees a
/// disk authority memory does not know and defers: nothing is written, memory == disk.
#[tokio::test]
async fn n15w_spawn_install_after_a_resurrected_older_head_writes_nothing() {
    let (disk, mut actor, compacted, spawned, _) = n15w_spawn_session().await;
    let (_, _, _, base) = n15w_session().await;
    let stale_head = kpb_legacy_head_digest(&base, "kpb-resurrected");
    *disk.checkpoint.lock().unwrap() = Some(std::sync::Arc::new(base));
    *disk.authority.lock().unwrap() = Some(stale_head.clone());
    actor.replace_conversation_guarded(spawned);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&compacted), "the chat file was rewritten over a resurrected head");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&compacted), "memory took R over a resurrected head");
    assert_eq!(disk.authority.lock().unwrap().as_deref(), Some(stale_head.as_str()), "the resurrected head was replaced");
    assert!(!disk.log().contains(&"h"), "an unguarded replace ran");
}

/// LOSE: the authority and checkpoint are gone from disk. Memory knows a compound, so the settle
/// cannot match it with the disk and defers: nothing is written, memory == disk.
#[tokio::test]
async fn n15w_spawn_install_after_the_authority_is_lost_writes_nothing() {
    let (disk, mut actor, compacted, spawned, _) = n15w_spawn_session().await;
    *disk.checkpoint.lock().unwrap() = None;
    *disk.authority.lock().unwrap() = None;
    actor.replace_conversation_guarded(spawned);
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&compacted), "the chat file was rewritten with the authority lost");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&compacted), "memory took R with the authority lost");
    assert!(disk.authority.lock().unwrap().is_none(), "an authority was written");
    assert!(!disk.log().contains(&"h"), "an unguarded replace ran");
}

/// Crash: R's compound reaches its commit point and the process dies before memory installs it.
/// The reopen holds R, native is available, and registration is not refused.
#[tokio::test]
async fn n15w_spawn_install_crash_after_the_commit_point_registers_after_a_reopen() {
    use std::sync::atomic::Ordering::SeqCst;
    let (disk, mut actor, compacted, spawned, _) = n15w_spawn_session().await;
    disk.hold_rewrite.store(true, SeqCst);
    actor.replace_conversation_guarded(spawned.clone());
    actor.settle_native_rewrite().await;
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&compacted), "memory never took it");
    disk.land_held_rewrites();
    disk.hold_rewrite.store(false, SeqCst);
    drop(actor);
    let on_disk = disk.history.lock().unwrap().clone();
    assert_eq!(n15w_jsonl(&on_disk), n15w_jsonl(&spawned), "setup: R's commit landed");
    let mut reopened = kpb_actor_with(on_disk, &disk, kpb_messages_config()).await;
    assert_eq!(reopened.state.native.unavailable, None, "the reopen failed native closed");
    assert!(n15w_register(&mut reopened).await.is_ok(), "registration after the crash and reopen was refused");
}

// ---- kp-wedge item 1 (formal's ruling c_raw): the loaded-history pin ----

/// The pin's `before` is the raw bytes the load read, extended by the canonical lines appended
/// since; memory's boundary is kept. A memory whose first items are not the pinned load gets no
/// pinned `before` (the caller falls back to the canonical encoding).
#[test]
fn c_raw_pin_before_is_the_raw_bytes_plus_appended_canonical_lines() {
    use crate::persistence::native::{LoadedHistoryPin, canonical_before, digest, history_boundary, history_jsonl};
    let loaded = vec![ConversationItem::system("You are helpful."), ConversationItem::user("cats")];
    let raw = b"{\"content\": \"You are helpful.\", \"type\": \"system\"}\n{\"content\": \"cats\", \"type\": \"user\"}\n".to_vec();
    assert_ne!(raw, history_jsonl(&loaded).unwrap(), "setup: the raw bytes are not memory's encoding");
    let pin = LoadedHistoryPin::new(&raw, &loaded).expect("a newline-terminated file is pinned");
    assert_eq!(pin.raw_digest(), digest(&raw));
    let at_load = pin.before(&loaded).unwrap();
    assert_eq!((at_load.byte_len, at_load.raw_digest.clone()), (raw.len() as u64, digest(&raw)));
    assert_eq!(at_load.boundary, history_boundary(&loaded).unwrap());
    let mut grown = loaded.clone();
    grown.push(ConversationItem::user("appended"));
    let mut file = raw.clone();
    file.extend(history_jsonl(&grown[2..]).unwrap());
    let after_append = pin.before(&grown).unwrap();
    assert_eq!((after_append.byte_len, after_append.raw_digest), (file.len() as u64, digest(&file)));
    assert_eq!(after_append.boundary, history_boundary(&grown).unwrap());
    let mut edited = grown.clone();
    edited[1] = ConversationItem::user("cats, edited in place");
    assert!(pin.before(&edited).is_none(), "an in-place edit of the pinned prefix kept the pin");
    assert!(pin.before(&loaded[..1]).is_none(), "a truncation below the pin kept it");
    assert_eq!(canonical_before(&loaded).unwrap().raw_digest, digest(&history_jsonl(&loaded).unwrap()));
    assert!(LoadedHistoryPin::new(b"{\"type\":\"user\"}", &loaded).is_none(), "a file without a final newline was pinned");
}

// ---- kp-wedge item 6 (harness-lead; formal addendum lab 76b4b59, spec/StripRoute.tla): the
// strip-flavor writers become rewrite intents through the settle. Over an anchored legacy head
// each one commits as the first compound, memory takes the image only on the ack, and nothing
// runs the strip bypass (`replace_history_for_strip_and_ack`, log "s"). ----

/// A legacy-head session (n15w_session) whose history gained `tail`, on disk and in memory.
async fn kpw6_session(tail: Vec<ConversationItem>) -> (KpbDisk, ChatStateActor, String) {
    let (disk, mut actor, _, _) = n15w_session().await;
    for item in tail {
        actor.state.conversation.push(item.clone());
        disk.history.lock().unwrap().push(item);
    }
    let head = disk.authority.lock().unwrap().clone().expect("setup: a legacy head");
    disk.log.lock().unwrap().clear();
    (disk, actor, head)
}

fn kpw6_web_search() -> ConversationItem {
    let web_search: xai_grok_sampling_types::rs::WebSearchToolCall = serde_json::from_value(serde_json::json!({
        "action": {"type": "search", "query": "kpw6"},
        "id": "fc_kpw6",
        "status": "completed"
    }))
    .unwrap();
    ConversationItem::BackendToolCall(xai_grok_sampling_types::BackendToolCallItem {
        kind: xai_grok_sampling_types::BackendToolKind::WebSearch(web_search),
    })
}

fn kpw6_assert_first_compound(disk: &KpbDisk, actor: &ChatStateActor, head: &str, outcome: crate::StripOutcome, leg: &str) {
    let log = disk.log();
    assert!(!log.contains(&"s"), "{leg}: the strip bypass ran (no authority, before or pin check), log={log:?}");
    assert!(matches!(outcome, crate::StripOutcome::Applied { .. }), "{leg}: {outcome:?}");
    n15w_assert_anchored_rewrite(disk, head, leg);
    assert_eq!(
        n15w_jsonl(&disk.history.lock().unwrap()),
        n15w_jsonl(&actor.state.conversation),
        "{leg}: memory and the chat file are apart"
    );
}

#[tokio::test]
async fn kpw6_model_bound_strip_commits_the_first_compound_over_an_anchored_head() {
    let (disk, mut actor, head) = kpw6_session(vec![kpw6_web_search(), ConversationItem::assistant("kpw6 a")]).await;
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor.handle_command(crate::commands::ChatStateCommand::StripModelBoundHistory { reply }).await;
    let outcome = outcome.await.unwrap();
    kpw6_assert_first_compound(&disk, &actor, &head, outcome, "ModelBoundStrip");
    assert!(!actor.state.conversation.iter().any(|item| matches!(item, ConversationItem::BackendToolCall(_))));
}

#[tokio::test]
async fn kpw6_image_strip_commits_the_first_compound_over_an_anchored_head() {
    let mut user = match ConversationItem::user("kpw6 look") {
        ConversationItem::User(user) => user,
        _ => unreachable!(),
    };
    user.add_image("data:image/png;base64,KPW6");
    let (disk, mut actor, head) = kpw6_session(vec![ConversationItem::User(user)]).await;
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::StripConversationImages { urls: vec!["data:image/png;base64,KPW6".into()], reply })
        .await;
    let outcome = outcome.await.unwrap();
    kpw6_assert_first_compound(&disk, &actor, &head, outcome, "ImageStrip");
}

#[tokio::test]
async fn kpw6_switch_projection_commits_the_first_compound_over_an_anchored_head() {
    let (disk, mut actor, head) = kpw6_session(vec![kpw6_web_search(), ConversationItem::assistant("kpw6 a")]).await;
    let route = TargetRoute::new(
        xai_grok_sampling_types::ApiBackend::Responses,
        Boundary::Vertex,
        xai_grok_sampling_types::SearchAdmission { supports_search_tool: true, has_searchable_tools: true },
    );
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::ProjectSwitchHistory {
            target_model: "glm-5.2".into(),
            target_pin: None,
            route,
            reply,
        })
        .await;
    let outcome = outcome.await.unwrap();
    kpw6_assert_first_compound(&disk, &actor, &head, outcome, "SwitchProjection");
}

/// RewriteHistoryAcked (switch_projection.rs:337): the acked rewrite of memory's history goes
/// through the settle too; memory equals the chat file, so it lands, and the bypass never runs.
#[tokio::test]
async fn kpw6_rewrite_history_acked_goes_through_the_settle() {
    let (disk, mut actor, _head) = kpw6_session(vec![ConversationItem::assistant("kpw6 a")]).await;
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor.handle_command(crate::commands::ChatStateCommand::RewriteHistoryAcked { reply }).await;
    let outcome = outcome.await.unwrap();
    let log = disk.log();
    assert!(!log.contains(&"s"), "RewriteHistoryAcked ran the strip bypass, log={log:?}");
    assert!(log.contains(&"rw"), "RewriteHistoryAcked did not go through the settle, log={log:?}");
    assert_eq!(outcome, crate::StripOutcome::Applied { stripped: 0 });
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&actor.state.conversation));
}

/// A refused strip leaves memory and the pin alone (memory installs only on the ack): the
/// outcome is WriteFailed and memory still holds the unstripped history the chat file holds.
#[tokio::test]
async fn kpw6_refused_strip_leaves_memory_unstripped() {
    let (disk, mut actor, _head) = kpw6_session(vec![kpw6_web_search(), ConversationItem::assistant("kpw6 a")]).await;
    disk.fail_replace.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = actor.state.conversation.clone();
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor.handle_command(crate::commands::ChatStateCommand::StripModelBoundHistory { reply }).await;
    let outcome = outcome.await.unwrap();
    assert!(matches!(outcome, crate::StripOutcome::WriteFailed { .. }), "{outcome:?}");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&before), "memory took a strip the disk refused");
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), n15w_jsonl(&before), "the chat file changed");
}

/// A bare in-process actor for the N-me2 swap tests (no native bootstrap).
fn kp_bud_bare_actor(conversation: Vec<ConversationItem>) -> ChatStateActor {
    let (mock, _persistence) = MockChatPersistence::new();
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    ChatStateActor {
        state: super::state::ChatState::new(conversation, test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(mock),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts::PRODUCTION,
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    }
}

fn kp_bud_actor_estimate(actor: &ChatStateActor) -> u64 {
    actor
        .state
        .total_tokens
        .saturating_add(actor.state.estimated_tokens_since_model)
}

/// kp-bud N-me2, stale-low resume base (formal HANDOFF-formal-kpbud-estimate-delta.md,
/// `delta_full_d1_cmp_c8_grow_low2`, V 19/19/6: est 3 vs history 5 after the swap). A resumed
/// session restores the persisted provider total (spawn.rs -> `restore_snapshot`, since = 0);
/// items appended after that response are in the history but not in the total. A reconcile swap
/// that does not change the history size adds a delta of 0, so the pure delta leaves the
/// estimate below the history. The swap must lift the estimate to the history.
#[tokio::test]
async fn kp_bud_swap_lifts_a_stale_low_resume_base_to_the_history() {
    let history = vec![ConversationItem::user("r".repeat(20))];
    let mut actor = kp_bud_bare_actor(history.clone());
    let items = super::state::estimate_conversation_tokens(&history);
    assert_eq!(items, 5, "setup: the history is 5 tokens");
    let mut snap = actor.snapshot();
    snap.total_tokens = 3;
    actor.restore_snapshot(snap);
    assert_eq!(kp_bud_actor_estimate(&actor), 3, "setup: the resumed base is 3, under the history");

    actor.swap_native_conversation(history.clone());

    let est = kp_bud_actor_estimate(&actor);
    let after = super::state::estimate_conversation_tokens(&actor.state.conversation);
    assert!(
        est >= after,
        "the swap left the estimate below the history: estimate {est}, history {after}"
    );
}

/// kp-bud N-me2, unreconciled growth (formal HANDOFF-formal-kpbud-estimate-delta.md,
/// `delta_full_d1_cmp_c8_grow_bump1`, V 60/51/7). Memory grew through a path that does not update
/// the estimate (the tail-only integrity repair, mutations.rs:209, or the non-compaction install,
/// :390), so the base already lags the history. A later reconcile swap then grows it again. The
/// pure delta adds only the swap's own growth and keeps the earlier lag. The swap must lift the
/// estimate to the new history.
#[tokio::test]
async fn kp_bud_swap_lifts_a_base_that_lags_after_unreconciled_growth() {
    let small = vec![ConversationItem::user("a".repeat(8))];
    let mut actor = kp_bud_bare_actor(small.clone());
    actor.record_token_usage(super::state::estimate_conversation_tokens(&small));
    // Unreconciled growth: the history grows, the estimate does not.
    let mut grown = small.clone();
    grown.push(ConversationItem::user("b".repeat(16)));
    actor.state.conversation = grown.clone();
    let grown_items = super::state::estimate_conversation_tokens(&grown);
    assert!(
        kp_bud_actor_estimate(&actor) < grown_items,
        "setup: the estimate lags the grown history"
    );
    // The reconcile swap grows it further.
    let mut swapped = grown.clone();
    swapped.push(ConversationItem::user("c".repeat(8)));

    actor.swap_native_conversation(swapped);

    let est = kp_bud_actor_estimate(&actor);
    let after = super::state::estimate_conversation_tokens(&actor.state.conversation);
    assert!(
        est >= after,
        "the swap left the estimate below the history: estimate {est}, history {after}"
    );
}


// ============================================================================
// kp-ih: a capture write that outlives the shell's evidence acknowledgement wait
// ============================================================================

/// Mock persistence whose native generation writes, once `armed`, wait for a `release`
/// permit before acknowledging; `entered` reports each held write. This is the delay a busy
/// disk puts between the actor building a capture candidate and the write's acknowledgement.
struct KpihGatedPersistence {
    inner: MockChatPersistence,
    armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    entered: mpsc::UnboundedSender<()>,
    release: std::sync::Arc<tokio::sync::Semaphore>,
}

impl KpihGatedPersistence {
    fn gate(
        &self,
        acked: tokio::sync::oneshot::Receiver<
            Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
        >,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        if !self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return acked;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.entered.send(());
        let release = self.release.clone();
        tokio::spawn(async move {
            release.acquire().await.unwrap().forget();
            let _ = tx.send(acked.await.unwrap_or(Err(S3lUnavailable::Persistence)));
        });
        rx
    }
}

impl crate::ChatPersistence for KpihGatedPersistence {
    fn persist_message(&mut self, item: &ConversationItem) {
        self.inner.persist_message(item);
    }
    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        self.inner.persist_working_directory_switch_and_ack(item)
    }
    fn replace_history(&mut self, items: &[ConversationItem]) {
        self.inner.replace_history(items);
    }
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        self.inner.replace_history_for_strip_and_ack(items)
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeRead, S3lUnavailable>,
    > {
        self.inner.read_native_history()
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        let acked = self.inner.persist_native_generation_and_ack(write);
        self.gate(acked)
    }
    fn persist_native_projection_and_ack(
        &mut self,
        write: crate::persistence::native::NativeProjectionWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
            S3lUnavailable,
        >,
    > {
        self.inner.persist_native_projection_and_ack(write)
    }
    fn persist_native_checkpoint_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
        pending: crate::persistence::native::NativePendingProtection,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        let acked = self.inner.persist_native_checkpoint_and_ack(write, pending);
        self.gate(acked)
    }
}

/// A two-member discovery attempt with its view roles and digests, and the model output items
/// the turn would push for it.
fn kpih_attempt_and_items() -> (
    xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence,
    Vec<ConversationItem>,
) {
    let mut attempt = u3_reference_attempt(&["alpha__lookup", "zeta__fetch"]);
    let items: Vec<_> = attempt
        .blocks
        .iter()
        .map(
            |block| xai_grok_sampling_types::ConversationItem::Discovery {
                item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                    serde_json::from_str(&block.raw).unwrap(),
                )
                .unwrap(),
            },
        )
        .collect();
    attempt.view_roles = vec![Some((0, "Discovery".into())), Some((1, "Discovery".into()))];
    attempt.view_digests = items
        .iter()
        .map(|item| {
            crate::persistence::native::history_boundary(std::slice::from_ref(item))
                .unwrap()
                .digest
        })
        .collect();
    (attempt, items)
}

/// The shell waits 6 s for an evidence acknowledgement and then handles the request's next
/// events. Once `Completed` released the request, its `End` evidence arrives unowned and
/// revokes the lease's view (`sampling_events.rs`, `NativeAttemptEvidence` arm). On a busy
/// disk that happens while the actor is still waiting on the accepted attempt's capture
/// write. The attempt was delivered while the turn owned the request, so it stays
/// view-authorized: the capture must install with its pending primary, and the turn's
/// `Committed` resolution must publish the response's view links. Before kp-ih the actor
/// re-read the live lease after the write, refused its own record (`InvalidReference`), left
/// the written generation uninstalled, and the resolution failed `StaleHistory`; the next
/// Selected plan then found output members without a view item (`InvalidHistory`).
#[tokio::test]
async fn kpih_end_revocation_during_capture_write_keeps_attempt_authorized() {
    use crate::persistence::native::{NativeAppendAck, NativePrimaryDecision};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (inner, _persistence_rx) = MockChatPersistence::new();
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn(
        Vec::new(),
        test_config(),
        Box::new(KpihGatedPersistence {
            inner,
            armed: armed.clone(),
            entered: entered_tx,
            release: release.clone(),
        }),
        event_tx,
        token.clone(),
    );
    let request = "kpih-commit";
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), 1, None)
        .await
        .unwrap();
    let (attempt, items) = kpih_attempt_and_items();
    assert!(
        lease.view_authorized(),
        "the turn owns the request when the attempt is delivered"
    );

    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let attempt_ack = tokio::spawn({
        let handle = handle.clone();
        let lease = lease.clone();
        async move {
            handle
                .append_native_evidence(
                    request.into(),
                    lease,
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.recv())
        .await
        .expect("the capture write reaches persistence")
        .unwrap();
    // The shell's acknowledgement wait expired (it marks the lease `Indeterminate`);
    // `Completed` released the request, so the unowned `End` revokes the view and queues
    // behind the held write.
    lease.unavailable(NativeUnavailable::Indeterminate);
    lease.revoke_view();
    let end_ack = tokio::spawn({
        let handle = handle.clone();
        let lease = lease.clone();
        async move {
            handle
                .append_native_evidence(request.into(), lease, NativeEvidenceEvent::End)
                .await
        }
    });
    tokio::task::yield_now().await;
    armed.store(false, std::sync::atomic::Ordering::SeqCst);
    release.add_permits(1);

    let attempt_ack = attempt_ack.await.unwrap();
    assert!(
        matches!(attempt_ack, Ok(NativeAppendAck::Applied { .. })),
        "the attempt delivered while owned installs after the late write: {attempt_ack:?}"
    );
    end_ack.await.unwrap().unwrap();
    for item in &items {
        handle.push_model_output(item.clone());
    }
    handle.get_conversation().await;
    let resolved = handle
        .resolve_native_primary(lease.clone(), NativePrimaryDecision::Committed)
        .await;
    assert!(
        matches!(resolved, Ok(NativeAppendAck::Applied { .. })),
        "the Committed resolution publishes the attempt: {resolved:?}"
    );
    let checkpoint = handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let viewed = checkpoint
        .ledger
        .accounting
        .iter()
        .filter(|link| link.source.producing_binding == request && link.view_item.is_some())
        .count();
    assert_eq!(
        viewed,
        items.len(),
        "every output member of the committed response has its view item"
    );
    token.cancel();
}

// ============================================================================
// kp-ih: every native-history wait that expires logs a warning and fails closed
// ============================================================================

/// Collects the `WARN`/`ERROR` events of the thread that installed it, one line per event
/// (`LEVEL field=value ...`).
#[derive(Clone, Default)]
struct KpihWarnLog(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

struct KpihFields(String);

impl tracing::field::Visit for KpihFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
}

impl tracing::Subscriber for KpihWarnLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = KpihFields(String::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push(format!("{}{}", event.metadata().level(), fields.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

impl KpihWarnLog {
    /// The warnings naming `site`.
    fn site(&self, site: &str) -> Vec<String> {
        let needle = format!("site=\"{site}\"");
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(&needle))
            .cloned()
            .collect()
    }
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// `field=<number>` out of one warning line.
fn kpih_field_ms(line: &str, field: &str) -> u64 {
    let rest = line.split(&format!(" {field}=")).nth(1).unwrap();
    rest.split(' ').next().unwrap().parse().unwrap()
}

const KPIH_SHORT_LIMIT: Duration = Duration::from_millis(300);

fn kpih_stored_generation(disk: &KpbDisk) -> Option<u64> {
    disk.checkpoint
        .lock()
        .unwrap()
        .as_ref()
        .map(|checkpoint| checkpoint.record.generation)
}

fn kpih_spawn(
    disk: &KpbDisk,
    timeouts: crate::actor::NativeTimeouts,
) -> (
    crate::handle::ChatStateHandle,
    tokio_util::sync::CancellationToken,
) {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        Vec::new(),
        test_config(),
        Default::default(),
        Box::new(KpbPersistence(disk.clone())),
        event_tx,
        token.clone(),
        timeouts,
    );
    (handle, token)
}

/// What a reopen of a written-but-unacked capture leaves (R-n17-k1): the boot reject pass wrote
/// one more generation, the record is `Rejected` with the Rejected-arm effects, and memory
/// equals disk.
fn kpih_assert_boot_rejected(
    reopened: &ChatStateActor,
    disk: &KpbDisk,
    landed: Option<u64>,
    request: &str,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let on_disk = kpih_stored_generation(disk);
    assert_eq!(on_disk, landed.map(|g| g + 1), "the reopen wrote exactly one reject generation");
    assert_eq!(
        reopened.state.native.checkpoint.as_ref().map(|c| c.record.generation),
        on_disk,
        "memory equals disk after the reject"
    );
    assert_eq!(reopened.state.native.unavailable, None);
    assert_eq!(n17p_resolutions(disk), vec!["Rejected".to_string()]);
    let stored = disk.checkpoint.lock().unwrap().clone().unwrap();
    let marker = stored
        .ledger
        .lifecycle
        .terminal
        .get(&format!("{request}:1"))
        .expect("a Cancelled terminal marker for the rejected attempt");
    assert_eq!(marker.outcome, NativeUnavailable::Cancelled);
    assert_eq!(stored.ledger.lifecycle.exchanges.get(request).map(String::as_str), Some("Terminal"));
    // This fixture's attempt group is already `Completed`, so there is no LivePending group
    // for the reject to turn into AbandonedPending; it must stay Completed, never LivePending.
    assert_eq!(n17p_group_states(disk), vec!["Completed".to_string()]);
}

/// Stall the accepted attempt's capture write past the capture limit (shortened from 30 s to
/// 300 ms by the test hook) and check what the user sees and what the disk holds.
/// `written` selects the disk's side of the stall: the write never reached the disk, or it
/// reached the disk and only its acknowledgement is late.
async fn kpih_capture_write_stall_leg(written: bool) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let disk = KpbDisk::default();
    let (handle, token) = kpih_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            capture_write: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    let request = "kpih-stall";
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), 1, None)
        .await
        .unwrap();
    let (attempt, _items) = kpih_attempt_and_items();
    let before = kpih_stored_generation(&disk);
    let stall = if written {
        &disk.apply_then_hold
    } else {
        &disk.hold_native
    };
    stall.store(true, std::sync::atomic::Ordering::SeqCst);

    let started = std::time::Instant::now();
    let refused = handle
        .append_native_evidence(
            request.into(),
            lease.clone(),
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    let waited = started.elapsed();
    assert_eq!(
        refused.err(),
        Some(NativeUnavailable::Indeterminate),
        "written={written}: the stalled capture write refuses Indeterminate"
    );
    assert!(
        waited >= KPIH_SHORT_LIMIT && waited < Duration::from_secs(5),
        "written={written}: the refusal comes at the configured limit, waited={waited:?}"
    );

    // The warning names the site and carries the configured limit and the time spent.
    let warned = log.site("capture_write");
    assert_eq!(
        warned.len(),
        1,
        "written={written}: warnings: {:?}",
        log.all()
    );
    assert!(warned[0].starts_with("WARN "), "{}", warned[0]);
    assert_eq!(kpih_field_ms(&warned[0], "limit_ms"), 300, "{}", warned[0]);
    assert!(
        kpih_field_ms(&warned[0], "elapsed_ms") >= 300,
        "{}",
        warned[0]
    );
    assert_eq!(
        log.all().len(),
        1,
        "written={written}: no other warning: {:?}",
        log.all()
    );

    // Disk: nothing written, or written and holding a generation past the old one.
    let after = kpih_stored_generation(&disk);
    if written {
        assert!(
            after > before,
            "written={written}: the write is on disk: before={before:?} after={after:?}"
        );
    } else {
        assert_eq!(after, before, "written={written}: nothing reached the disk");
    }

    // The next prompt: history still takes it; native history refuses visibly.
    handle.push_user_message(ConversationItem::user("next prompt"));
    let conversation = handle.get_conversation().await;
    assert!(
        conversation.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content.iter().any(|part| matches!(
                part,
                xai_grok_sampling_types::ContentPart::Text { text } if &**text == "next prompt"
            ))
        )),
        "written={written}: the next prompt is accepted: {conversation:?}"
    );
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Indeterminate),
        "written={written}: a Selected read refuses visibly"
    );
    assert_eq!(
        handle
            .begin_native_primary_capture("mock".into(), "kpih-next".into(), 2, None)
            .await
            .err(),
        Some(NativeUnavailable::Indeterminate),
        "written={written}: the next Selected capture refuses visibly"
    );
    token.cancel();

    // Reopen from the disk as it stands.
    stall.store(false, std::sync::atomic::Ordering::SeqCst);
    let history = disk.history.lock().unwrap().clone();
    let reopened = kpb_actor_with(history, &disk, test_config()).await;
    assert_eq!(
        reopened.state.native.lineage.as_deref(),
        Some("mock"),
        "written={written}: the reopened session reads its lineage"
    );
    if written {
        // R-n17-k1: the write landed unacked, so the record is an owner-less Pending primary
        // and the boot reject pass resolves it.
        kpih_assert_boot_rejected(&reopened, &disk, after, request);
    } else {
        assert_eq!(
            reopened
                .state
                .native
                .checkpoint
                .as_ref()
                .map(|c| c.record.generation),
            after,
            "written={written}: the reopened session loads exactly what is on disk"
        );
        assert_eq!(
            kpih_stored_generation(&disk),
            after,
            "written={written}: nothing is Pending, so the reopen writes nothing"
        );
        assert_eq!(
            reopened.state.native.unavailable, None,
            "written={written}: the reopen loads cleanly"
        );
    }
}

#[tokio::test]
async fn kpih_capture_write_stall_refuses_indeterminate_and_logs_when_nothing_was_written() {
    kpih_capture_write_stall_leg(false).await;
}

#[tokio::test]
async fn kpih_capture_write_stall_refuses_indeterminate_and_logs_when_written_but_unacked() {
    kpih_capture_write_stall_leg(true).await;
}

/// The primary-decision write is the second 5 s site: a stalled `Committed` resolution
/// refuses Indeterminate, logs, and leaves the disk on the attempt's generation.
#[tokio::test]
async fn kpih_primary_write_stall_refuses_indeterminate_and_logs() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let disk = KpbDisk::default();
    let (handle, token) = kpih_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    let request = "kpih-primary";
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), 1, None)
        .await
        .unwrap();
    let (attempt, items) = kpih_attempt_and_items();
    handle
        .append_native_evidence(
            request.into(),
            lease.clone(),
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await
        .unwrap();
    for item in &items {
        handle.push_model_output(item.clone());
    }
    handle.get_conversation().await;
    let attempt_generation = kpih_stored_generation(&disk);
    assert!(attempt_generation.is_some());
    assert!(log.all().is_empty(), "{:?}", log.all());

    disk.hold_native
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    let warned = log.site("primary_write");
    assert_eq!(warned.len(), 1, "{:?}", log.all());
    assert_eq!(kpih_field_ms(&warned[0], "limit_ms"), 300, "{}", warned[0]);
    assert!(
        kpih_field_ms(&warned[0], "elapsed_ms") >= 300,
        "{}",
        warned[0]
    );
    assert_eq!(kpih_stored_generation(&disk), attempt_generation);
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Indeterminate)
    );
    token.cancel();
}

/// The bootstrap read is the third 5 s site: a read that never returns leaves native history
/// unavailable (Indeterminate) and logs; the actor still starts.
#[tokio::test]
async fn kpih_bootstrap_read_stall_marks_indeterminate_and_logs() {
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let disk = KpbDisk::default();
    disk.hold_read
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(Vec::new(), test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(KpbPersistence(disk.clone())),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts {
            bootstrap_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.bootstrap_native_history().await;
    assert_eq!(
        actor.state.native.unavailable,
        Some(S3lUnavailable::Indeterminate)
    );
    let warned = log.site("bootstrap_read");
    assert_eq!(warned.len(), 1, "{:?}", log.all());
    assert_eq!(kpih_field_ms(&warned[0], "limit_ms"), 300, "{}", warned[0]);
    assert!(
        kpih_field_ms(&warned[0], "elapsed_ms") >= 300,
        "{}",
        warned[0]
    );
}

/// The cancel-acknowledgement settle is the fourth 5 s site: two held acknowledgements share
/// one deadline and log one warning.
#[tokio::test]
async fn kpih_cancel_ack_settle_stall_marks_indeterminate_and_logs_once() {
    use crate::persistence::native::NativeCancelAck;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let (base, items, _) = kpb_live();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    actor.native_timeouts.cancel_settle = KPIH_SHORT_LIMIT;
    kpb_selected(&mut actor);
    disk.hold_native
        .store(true, std::sync::atomic::Ordering::SeqCst);
    actor.push_user_message(ConversationItem::user("next prompt"));
    let (_held, receiver) = tokio::sync::oneshot::channel();
    actor.state.native.cancel_ack.push(NativeCancelAck {
        receiver,
        generation: 99,
        digest: "held".into(),
        legacy_transaction: None,
    });
    assert_eq!(actor.state.native.cancel_ack.len(), 2);
    actor.settle_native_cancel_ack().await;
    assert_eq!(
        actor.state.native.unavailable,
        Some(S3lUnavailable::Indeterminate)
    );
    let warned = log.site("cancel_ack_settle");
    assert_eq!(warned.len(), 1, "{:?}", log.all());
    assert_eq!(kpih_field_ms(&warned[0], "limit_ms"), 300, "{}", warned[0]);
    assert!(
        kpih_field_ms(&warned[0], "elapsed_ms") >= 300,
        "{}",
        warned[0]
    );
}

// ============================================================================
// kp-ih: the six projection and read waits log their own site, and a dropped reply says so
// ============================================================================

#[derive(Clone, Default)]
struct KpihHolds {
    /// Hold `read_native_history` replies unanswered.
    read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Hold `persist_native_projection_and_ack` replies unanswered.
    projection: std::sync::Arc<std::sync::atomic::AtomicBool>,
    held_reads: std::sync::Arc<
        std::sync::Mutex<
            Vec<
                tokio::sync::oneshot::Sender<
                    Result<crate::persistence::native::NativeRead, S3lUnavailable>,
                >,
            >,
        >,
    >,
    held_acks: std::sync::Arc<
        std::sync::Mutex<
            Vec<
                tokio::sync::oneshot::Sender<
                    Result<
                        xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
                        S3lUnavailable,
                    >,
                >,
            >,
        >,
    >,
}

/// Mock persistence whose native reads and projection acknowledgements can be held.
struct KpihHeldPersistence {
    inner: MockChatPersistence,
    holds: KpihHolds,
}

impl crate::ChatPersistence for KpihHeldPersistence {
    fn persist_message(&mut self, item: &ConversationItem) {
        self.inner.persist_message(item);
    }
    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        self.inner.persist_working_directory_switch_and_ack(item)
    }
    fn replace_history(&mut self, items: &[ConversationItem]) {
        self.inner.replace_history(items);
    }
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        self.inner.replace_history_for_strip_and_ack(items)
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeRead, S3lUnavailable>,
    > {
        if self.holds.read.load(std::sync::atomic::Ordering::SeqCst) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.holds.held_reads.lock().unwrap().push(tx);
            return rx;
        }
        self.inner.read_native_history()
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        self.inner.persist_native_generation_and_ack(write)
    }
    fn persist_native_projection_and_ack(
        &mut self,
        write: crate::persistence::native::NativeProjectionWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
            S3lUnavailable,
        >,
    > {
        if self
            .holds
            .projection
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.holds.held_acks.lock().unwrap().push(tx);
            return rx;
        }
        self.inner.persist_native_projection_and_ack(write)
    }
    fn persist_native_checkpoint_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
        pending: crate::persistence::native::NativePendingProtection,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        self.inner.persist_native_checkpoint_and_ack(write, pending)
    }
}

fn kpih_all_timeouts(limit: Duration) -> crate::actor::NativeTimeouts {
    crate::actor::NativeTimeouts {
        bootstrap_read: limit,
        capture_write: limit,
        primary_write: limit,
        cancel_settle: limit,
        reload_read: limit,
        register_read: limit,
        reconcile_ack: limit,
        reconcile_moved_read: limit,
        reconcile_moved_disk_read: limit,
        prepare_read: limit,
        projection_ack: limit,
        projection_retry_ack: limit,
    }
}

fn kpih_messages_config() -> SamplingConfig {
    let mut config = test_config();
    config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    config
}

fn kpih_owner_domain(
    config: &SamplingConfig,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    NativeReplayDomain {
        backend: config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: config.model.clone(),
        row: config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", config.base_url),
        principal: "nonsecret-unit".into(),
    }
}

/// A Selected owner with an issued bound request, ready for `commit_native_history_projection`.
struct KpihProjection {
    handle: crate::handle::ChatStateHandle,
    holds: KpihHolds,
    token: tokio_util::sync::CancellationToken,
    _guard: crate::NativeHistoryOwnerGuard,
    _persistence_rx: MockPersistenceReceiver,
    preparation:
        xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation,
    request: xai_grok_sampling_types::ConversationRequest,
    route: TargetRoute,
}

async fn kpih_projection_fixture(limit: Duration) -> KpihProjection {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let config = kpih_messages_config();
    let holds = KpihHolds::default();
    let (mock, persistence_rx) = MockChatPersistence::new();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        bound_build_items(),
        config.clone(),
        Default::default(),
        Box::new(KpihHeldPersistence {
            inner: mock,
            holds: holds.clone(),
        }),
        event_tx,
        token.clone(),
        kpih_all_timeouts(limit),
    );
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = handle
        .register_native_history_owner(
            "mock".into(),
            "owner-run".into(),
            kpih_owner_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await
        .unwrap();
    let candidates = crate::NativeToolCandidates::builtins_only(bound_build_specs())
        .with_history_entry(crate::NativeHistoryEntry::captured(
            NativeHistoryRequirement::Selected,
            crate::NativeHistoryEntryIntent::OwningPrimary(guard.token()),
        ))
        .unwrap();
    let (request, binding) = handle
        .build_request_with_binding(
            candidates,
            Some("owning reminder".into()),
            true,
            None,
            "mock".into(),
            "kpih-bound".into(),
        )
        .await
        .unwrap();
    let preparation = request.native_bound_preparation.clone().unwrap();
    let route = TargetRoute::new(
        binding.config.api_backend.clone(),
        Boundary::Vertex,
        request.search_admission.unwrap(),
    );
    KpihProjection {
        handle,
        holds,
        token,
        _guard: guard,
        _persistence_rx: persistence_rx,
        preparation,
        request,
        route,
    }
}

/// Each warning in `log` for `site`: one, with the 300 ms limit and at least that elapsed.
fn kpih_assert_site_warned(log: &KpihWarnLog, site: &str) {
    let warned = log.site(site);
    assert_eq!(warned.len(), 1, "{site}: {:?}", log.all());
    assert!(warned[0].starts_with("WARN "), "{}", warned[0]);
    assert_eq!(kpih_field_ms(&warned[0], "limit_ms"), 300, "{}", warned[0]);
    assert!(
        kpih_field_ms(&warned[0], "elapsed_ms") >= 300,
        "{}",
        warned[0]
    );
}

/// A projection write that never acknowledges: the first wait and its one retry each log their
/// own site, the commit refuses Indeterminate, and the pending projection it leaves behind makes
/// the next reconcile wait (and log) on its own site.
#[tokio::test]
async fn kpih_projection_ack_retry_and_reconcile_stalls_log_their_sites() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let fixture = kpih_projection_fixture(KPIH_SHORT_LIMIT).await;
    fixture
        .holds
        .projection
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let started = std::time::Instant::now();
    let refused = fixture
        .handle
        .commit_native_history_projection(
            fixture.preparation.clone(),
            fixture.request.clone(),
            fixture.route.clone(),
        )
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    assert!(
        started.elapsed() >= KPIH_SHORT_LIMIT * 2 && started.elapsed() < Duration::from_secs(5),
        "the write and its retry each wait one limit: {:?}",
        started.elapsed()
    );
    kpih_assert_site_warned(&log, "projection_ack");
    kpih_assert_site_warned(&log, "projection_ack_retry");
    assert_eq!(log.all().len(), 2, "{:?}", log.all());

    let reconciled = fixture.handle.reconcile_native_history_projection().await;
    assert_eq!(reconciled.err(), Some(NativeUnavailable::Indeterminate));
    kpih_assert_site_warned(&log, "reconcile_ack");
    assert_eq!(log.all().len(), 3, "{:?}", log.all());
    fixture.token.cancel();
}

/// The divergence read before a projection commit (only when a checkpoint generation exists).
#[tokio::test]
async fn kpih_prepare_read_stall_logs_its_site() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let fixture = kpih_projection_fixture(KPIH_SHORT_LIMIT).await;
    // A capture installs a checkpoint with a generation, so the commit has to re-read the disk.
    let lease = fixture
        .handle
        .begin_native_primary_capture("mock".into(), "kpih-prep".into(), 1, None)
        .await
        .unwrap();
    let (attempt, _items) = kpih_attempt_and_items();
    fixture
        .handle
        .append_native_evidence(
            "kpih-prep".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await
        .unwrap();
    fixture
        .holds
        .read
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = fixture
        .handle
        .commit_native_history_projection(
            fixture.preparation.clone(),
            fixture.request.clone(),
            fixture.route.clone(),
        )
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    kpih_assert_site_warned(&log, "prepare_read");
    assert_eq!(log.all().len(), 1, "{:?}", log.all());
    fixture.token.cancel();
}

/// The reload read and the owner registration read each log their own site.
#[tokio::test]
async fn kpih_reload_and_register_read_stalls_log_their_sites() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let config = kpih_messages_config();
    let holds = KpihHolds::default();
    let (mock, _persistence_rx) = MockChatPersistence::new();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        Vec::new(),
        config.clone(),
        Default::default(),
        Box::new(KpihHeldPersistence {
            inner: mock,
            holds: holds.clone(),
        }),
        event_tx,
        token.clone(),
        kpih_all_timeouts(KPIH_SHORT_LIMIT),
    );
    handle.get_conversation().await;
    holds.read.store(true, std::sync::atomic::Ordering::SeqCst);

    assert_eq!(
        handle.reload_native_history_from_disk().await.err(),
        Some(NativeUnavailable::Indeterminate)
    );
    kpih_assert_site_warned(&log, "reload_read");

    let registered = handle
        .register_native_history_owner(
            "mock".into(),
            "owner-run".into(),
            kpih_owner_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
        .await;
    assert_eq!(registered.err(), Some(NativeUnavailable::Indeterminate));
    kpih_assert_site_warned(&log, "register_read");
    assert_eq!(log.all().len(), 2, "{:?}", log.all());
    token.cancel();
}

/// A persistence reply channel dropped without an answer maps to Indeterminate as before, and
/// now says so with `source="reply_dropped"` instead of a timeout.
#[tokio::test]
async fn kpih_dropped_persistence_reply_logs_reply_dropped() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), NativeUnavailable>>();
    drop(tx);
    let result = crate::actor::await_native_reply("kpih_site", Duration::from_secs(30), rx).await;
    assert_eq!(result, Err(NativeUnavailable::Indeterminate));
    let warned = log.site("kpih_site");
    assert_eq!(warned.len(), 1, "{:?}", log.all());
    assert!(
        warned[0].contains("source=\"reply_dropped\""),
        "{}",
        warned[0]
    );
    assert!(!warned[0].contains("limit_ms"), "{}", warned[0]);
}

/// The capture write times out and is then released: the disk ends up at the new generation
/// while the actor stays unavailable. A reopen loads that generation, and a fresh actor's first
/// append compare-and-swaps on it.
#[tokio::test]
async fn kpih_released_capture_write_leaves_disk_ahead_of_an_unavailable_actor() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let disk = KpbDisk::default();
    let (handle, token) = kpih_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            capture_write: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    let lease = handle
        .begin_native_primary_capture("mock".into(), "kpih-held".into(), 1, None)
        .await
        .unwrap();
    let (attempt, _items) = kpih_attempt_and_items();
    let before = kpih_stored_generation(&disk);
    disk.defer_native
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = handle
        .append_native_evidence(
            "kpih-held".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    kpih_assert_site_warned(&log, "capture_write");
    assert_eq!(
        kpih_stored_generation(&disk),
        before,
        "the held write has not reached the disk when the limit expires"
    );

    // The slow write finishes after the actor gave up. Under the stage-1 recovery policy
    // (C1-C6), once the queued write has drained on the FIFO channel and matches history, the same
    // actor reloads it, rejects the dead lease's orphan Pending primary (C4), clears `unavailable`,
    // and resumes native captures without restart.
    disk.release_deferred();
    let landed = kpih_stored_generation(&disk);
    assert!(landed > before, "before={before:?} landed={landed:?}");
    let reloaded = handle.read_native_history().await;
    assert!(
        reloaded.is_ok(),
        "once the deferred capture write drains, the same actor reloads and clears unavailable: {reloaded:?}"
    );
    let rejected = kpih_stored_generation(&disk);
    assert!(
        rejected > landed,
        "C4: in-process reload rejects the dead lease's orphan Pending primary: landed={landed:?} rejected={rejected:?}"
    );
    assert!(
        reloaded
            .unwrap()
            .checkpoint
            .unwrap()
            .pending_primary_keys()
            .is_empty(),
        "C4: orphan Pending primary is resolved Rejected on reload"
    );
    assert!(
        handle
            .begin_native_primary_capture("mock".into(), "kpih-later".into(), 2, None)
            .await
            .is_ok(),
        "captures resume in the same actor after FIFO reload clears unavailable"
    );
    token.cancel();

    // Reopen: the already-rejected generation on disk loads cleanly and a fresh actor extends it.
    let history = disk.history.lock().unwrap().clone();
    let reopened = kpb_actor_with(history, &disk, test_config()).await;
    assert_eq!(reopened.state.native.unavailable, None);
    assert_eq!(kpih_stored_generation(&disk), rejected);

    // A fresh actor's first append writes the next generation against the rejected one.
    let (fresh, fresh_token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
    let lease = fresh
        .begin_native_primary_capture("mock".into(), "kpih-fresh".into(), 1, None)
        .await
        .unwrap();
    let (attempt, _items) = kpih_attempt_and_items();
    let applied = fresh
        .append_native_evidence(
            "kpih-fresh".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    assert!(
        matches!(
            applied,
            Ok(crate::persistence::native::NativeAppendAck::Applied { .. })
        ),
        "the fresh actor's first append succeeds against generation {rejected:?}: {applied:?}"
    );
    assert!(
        kpih_stored_generation(&disk) > rejected,
        "the fresh append advanced the disk past {rejected:?}"
    );
    fresh_token.cancel();
}

// ---- kp-wedge item 6, harness-lead ruling A: a strip intent writes the durable pre-strip copy
// of the chat file inside the settle, before the rewrite; a copy that cannot be made durable
// refuses the strip. ----

/// (i) A strip lands over an anchored head: the pre-strip copy exists and holds the chat file's
/// bytes from before the strip.
#[tokio::test]
async fn kpw6b_a_landed_strip_has_its_pre_strip_backup() {
    let (disk, mut actor, _head) = kpw6_session(vec![kpw6_web_search(), ConversationItem::assistant("kpw6b a")]).await;
    let pre = n15w_jsonl(&disk.history.lock().unwrap());
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor.handle_command(crate::commands::ChatStateCommand::StripModelBoundHistory { reply }).await;
    assert!(matches!(outcome.await.unwrap(), crate::StripOutcome::Applied { .. }));
    assert_ne!(n15w_jsonl(&disk.history.lock().unwrap()), pre, "setup: the strip changed the chat file");
    assert_eq!(disk.backup.lock().unwrap().clone(), Some(pre), "the pre-strip backup is missing or is not the pre-strip bytes");
}

/// (ii) The backup cannot be made durable: the strip refuses and leaves memory and disk as they
/// were (no rewrite, no authority change, no backup).
#[tokio::test]
async fn kpw6b_a_backup_that_cannot_be_made_durable_refuses_the_strip() {
    let (disk, mut actor, head) = kpw6_session(vec![kpw6_web_search(), ConversationItem::assistant("kpw6b a")]).await;
    disk.fail_backup.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = actor.state.conversation.clone();
    let chat = n15w_jsonl(&disk.history.lock().unwrap());
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor.handle_command(crate::commands::ChatStateCommand::StripModelBoundHistory { reply }).await;
    let outcome = outcome.await.unwrap();
    assert!(matches!(outcome, crate::StripOutcome::WriteFailed { .. }), "{outcome:?}");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&before), "memory took a strip whose backup failed");
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), chat, "the chat file changed");
    assert_eq!(disk.authority.lock().unwrap().clone(), Some(head), "the authority changed");
    assert_eq!(disk.backup.lock().unwrap().clone(), None);
}

/// (iii) formal kp-wedge b2: a backup failure is a known outcome (nothing was written), so the
/// strip replies WriteFailed straight away. It does not go through the read that settles an
/// unacknowledged rewrite: when that read cannot answer, native history must not fail closed.
#[tokio::test]
async fn kpw6b_a_backup_failure_replies_write_failed_without_the_landed_read() {
    let (disk, mut actor, head) = kpw6_session(vec![kpw6_web_search(), ConversationItem::assistant("kpw6b a")]).await;
    disk.fail_backup.store(true, std::sync::atomic::Ordering::SeqCst);
    disk.fail_reconcile_read.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = actor.state.conversation.clone();
    let chat = n15w_jsonl(&disk.history.lock().unwrap());
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor.handle_command(crate::commands::ChatStateCommand::StripModelBoundHistory { reply }).await;
    let outcome = outcome.await.unwrap();
    assert!(matches!(outcome, crate::StripOutcome::WriteFailed { .. }), "{outcome:?}");
    assert_eq!(actor.state.native.unavailable, None, "a backup failure failed native history closed (it went through the landed read)");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&before), "memory took a strip whose backup failed");
    assert_eq!(n15w_jsonl(&disk.history.lock().unwrap()), chat, "the chat file changed");
    assert_eq!(disk.authority.lock().unwrap().clone(), Some(head), "the authority changed");
}

// ---- kp-wedge wake defer (formal SpawnWake v2 option 3): `ReplaceConversationGuardedAcked` replies
// only after its rewrite settled, so the wake's install is durable when it answers. ----

/// The reply arrives after the settle: when it says `true`, the rewrite is already on disk and no
/// intent is waiting. Read straight after the reply, with no further command to the actor.
#[tokio::test]
async fn kpw6c_guarded_acked_replace_replies_after_its_rewrite_settled() {
    let (disk, mut actor, _head) = kpw6_session(vec![ConversationItem::assistant("kpw6c a")]).await;
    let mut image = actor.state.conversation.clone();
    image.push(ConversationItem::user("kpw6c spawn prefix"));
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::ReplaceConversationGuardedAcked { items: image.clone(), reply })
        .await;
    assert!(outcome.await.unwrap(), "the acked replace did not land");
    assert!(actor.state.native.pending_rewrite.is_none(), "the reply came with the rewrite still waiting");
    assert_eq!(
        n15w_jsonl(&disk.history.lock().unwrap()),
        n15w_jsonl(&image),
        "the reply came before the rewrite reached the disk"
    );
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&image), "memory did not take the image");
}

/// A rewrite the storage refuses replies `false` and leaves memory as it was.
#[tokio::test]
async fn kpw6c_guarded_acked_replace_replies_false_when_the_rewrite_fails() {
    let (disk, mut actor, _head) = kpw6_session(vec![ConversationItem::assistant("kpw6c b")]).await;
    disk.fail_replace.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = actor.state.conversation.clone();
    let mut image = before.clone();
    image.push(ConversationItem::user("kpw6c refused prefix"));
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::ReplaceConversationGuardedAcked { items: image, reply })
        .await;
    assert!(!outcome.await.unwrap(), "a refused rewrite was reported as landed");
    assert_eq!(n15w_jsonl(&actor.state.conversation), n15w_jsonl(&before), "memory took a refused image");
}

// ---------------------------------------------------------------------------
// kp-disc (formal hybrid): a rewrite never drops a live pending Discovery group.
// ---------------------------------------------------------------------------

/// A LivePending Committed response: one Discovery `server_tool_use` and two parallel client
/// calls, anchored so `prepare_rewrite` can build its first compound.
fn kp_disc_live_parallel() -> (S3lCheckpoint, Vec<ConversationItem>) {
    let (mut base, items, _) = kpb_committed(vec![
        s3l_json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
        s3l_json!({"type":"tool_use","id":"c1","name":"alpha__lookup","input":{}}),
        s3l_json!({"type":"tool_use","id":"c2","name":"alpha__lookup","input":{}}),
    ]);
    assert!(kpb_states(&base).contains(&"LivePending".to_string()), "setup: LivePending");
    assert!(!base.compound_lineage && base.record.generation > 0, "setup");
    base.authority_digest = None;
    base.legacy_anchor = Some(kpb_legacy_head_digest(&base, "kpb-legacy"));
    (base, items)
}

/// `live_pending_view_protection` names the pending Discovery member's view item and every
/// client call of the response, and nothing once the group is Completed.
#[test]
fn kp_disc_live_pending_view_protection_names_the_member_and_every_waiting_client() {
    let (live, _) = kp_disc_live_parallel();
    let (indices, waiting) = live.live_pending_view_protection();
    assert_eq!(indices, vec![0], "the pending Discovery member's view item");
    assert_eq!(waiting, vec!["c1".to_string(), "c2".to_string()], "every parallel client call");
    let (completed, _, _) = kpb_completed();
    assert_eq!(completed.live_pending_view_protection(), (Vec::new(), Vec::new()));
}

/// `prepare_rewrite_from` refuses a rewrite that drops the pending member (`Incomplete`),
/// accepts one that keeps it, and still lets a Completed group go.
#[test]
fn kp_disc_prepare_rewrite_refuses_dropping_a_live_pending_member() {
    let (live, items) = kp_disc_live_parallel();
    let summary = ConversationItem::user("kp-disc summary");
    let mut kept = vec![summary.clone()];
    kept.extend(items.iter().cloned());
    assert!(live.prepare_rewrite(&items, &kept).is_ok(), "keeping the pending group is a valid rewrite");
    assert_eq!(
        live.prepare_rewrite(&items, std::slice::from_ref(&summary)).err(),
        Some(S3lUnavailable::Incomplete),
        "dropping the pending Discovery member must be refused"
    );
    let mut without_member = vec![summary];
    without_member.extend(items[1..].iter().cloned());
    assert_eq!(
        live.prepare_rewrite(&items, &without_member).err(),
        Some(S3lUnavailable::Incomplete),
        "dropping only the Discovery member (keeping the client calls) must be refused"
    );
    let (mut completed, citems, _) = kpb_completed();
    completed.authority_digest = None;
    completed.legacy_anchor = Some(kpb_legacy_head_digest(&completed, "kpb-legacy"));
    assert!(completed.prepare_rewrite(&citems, &n15_compacted()).is_ok(), "a Completed group may be dropped");
}

/// `extends` (via `rewrite_extends`) refuses a rewrite checkpoint whose accounting link for a
/// live pending member lost its view item. The rewrite is built from a Completed group, then
/// both sides are marked LivePending so the group and lifecycle comparisons agree and only the
/// live-pending clause can refuse.
#[test]
fn kp_disc_rewrite_extends_refuses_a_live_pending_member_dropped_from_the_view() {
    let (mut base, items, _) = kpb_completed();
    base.authority_digest = None;
    base.legacy_anchor = Some(kpb_legacy_head_digest(&base, "kpb-legacy"));
    let write = base.prepare_rewrite(&items, &n15_compacted()).expect("the anchored first compound");
    let next = (*write.checkpoint).clone();
    assert!(
        next.ledger.accounting.iter().any(|link| link.view_item.is_none()),
        "setup: the rewrite dropped a member from the view"
    );
    assert_eq!(next.extends(&base), Ok(()), "control: a Completed group may leave the view");
    let mark_pending = |checkpoint: &mut S3lCheckpoint| {
        for group in &mut checkpoint.ledger.groups {
            group.state = "LivePending".into();
        }
    };
    let (mut pending_base, mut pending_next) = (base.clone(), next.clone());
    mark_pending(&mut pending_base);
    mark_pending(&mut pending_next);
    assert!(
        !pending_base.live_pending_view_protection().0.is_empty(),
        "setup: the marked group is a live pending member"
    );
    assert_eq!(
        pending_next.extends(&pending_base).err(),
        Some(S3lUnavailable::InvalidReference),
        "a live pending member must not leave the view through a rewrite"
    );
}

/// kp-disc (formal hybrid): after a rewrite drops every member of a Completed group from the
/// view, the request-time derivation must not count those SourceOnly links as selected. The
/// group derives `Strip`; counting every source block as selected (the pre-fix `selected`)
/// derives it as `Keep` or `F` again, whose raw or neutral output has no view item.
#[test]
fn kp_disc_selected_view_coordinates_leave_source_only_links_out_of_the_derivation() {
    use xai_grok_sampling_types::conversation::projection::NativeHistoryAction;
    let (route, domain) = keep_route();
    let request = xai_grok_sampling_types::ConversationRequest::default();
    let (mut base, items, _) = kpb_completed();
    base.authority_digest = None;
    base.legacy_anchor = Some(kpb_legacy_head_digest(&base, "kpb-legacy"));
    let before = base
        .qualified_group_actions(&request, &route, &domain)
        .expect("the Completed group derives before the rewrite");
    assert!(
        !before.is_empty() && before.iter().all(|action| *action != NativeHistoryAction::Strip),
        "control: the group is not stripped while its members are in the view, actions={before:?}"
    );
    let write = base.prepare_rewrite(&items, &n15_compacted()).expect("the anchored first compound");
    let next = &write.checkpoint;
    assert!(
        next.ledger.accounting.iter().all(|link| link.view_item.is_none() && link.role == "SourceOnly"),
        "setup: the rewrite left every link source-only"
    );
    let after = next
        .qualified_group_actions(&request, &route, &domain)
        .expect("the all-SourceOnly group derives after the rewrite");
    assert_eq!(
        after,
        vec![NativeHistoryAction::Strip; before.len()],
        "an all-SourceOnly Completed group derives Strip"
    );
}

// ---------------------------------------------------------------------------
// kp-compact-race: a tool result processed between the compaction's retention read and its
// replace must survive. The replace takes the whole conversation as its base, so without the
// snapshot length a result that landed in the window is inside the base and the image drops it.
// ---------------------------------------------------------------------------

/// The compaction's history read and retention read: the conversation length at the read, and the
/// live pending items before it.
async fn kp_race_retention_read(actor: &mut ChatStateActor) -> (Vec<ConversationItem>, CompactionSnapshot) {
    let snapshot = CompactionSnapshot::of(&actor.state.conversation);
    (kp_race_retention_before(actor, snapshot.len).await, snapshot)
}

/// The retention read for a history read of `before` items.
async fn kp_race_retention_before(actor: &mut ChatStateActor, before: usize) -> Vec<ConversationItem> {
    let (reply, read) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::LivePendingDiscoveryItems { before, reply })
        .await;
    read.await.unwrap()
}

/// The compaction's replace, as the acked command the shell sends.
async fn kp_race_replace(
    actor: &mut ChatStateActor,
    image: Vec<ConversationItem>,
    snapshot: CompactionSnapshot,
) -> bool {
    let (reply, outcome) = tokio::sync::oneshot::channel();
    actor
        .handle_command(crate::commands::ChatStateCommand::ReplaceConversationForCompactionAcked {
            items: image,
            snapshot,
            reply,
        })
        .await;
    outcome.await.unwrap() == crate::CompactionInstall::Installed
}

fn kp_race_result_ids(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.tool_call_id.to_string()),
            _ => None,
        })
        .collect()
}

/// The retention read stops at the history read: a pending result that landed after it is the
/// replace's window, which the replace carries, so the read must not return it too.
#[tokio::test]
async fn kp_race_retention_read_leaves_items_after_the_history_read_to_the_window() {
    let (base, items) = kp_disc_live_parallel();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    let history_len = actor.state.conversation.len();
    actor.push_tool_result(ConversationItem::tool_result("c1", "kp-race result after the history read"));
    let retained = kp_race_retention_before(&mut actor, history_len).await;
    assert!(!retained.is_empty(), "setup: the group is live pending");
    assert!(
        kp_race_result_ids(&retained).is_empty(),
        "the retention returned a result from the window: {:?}",
        kp_race_result_ids(&retained)
    );
    let covering = actor.state.conversation.len();
    let with_window = kp_race_retention_before(&mut actor, covering).await;
    assert_eq!(
        kp_race_result_ids(&with_window),
        vec!["c1".to_string()],
        "setup: a retention read that covers the result returns it"
    );
}

/// The settling path (a compound authority): c1's result is pushed after the retention read and
/// before the replace. The retained group answers c1 at the end of the compacted history and
/// the checkpoint still matches memory.
#[tokio::test]
async fn kp_race_result_between_retention_read_and_compound_replace_survives() {
    let (base, items) = kp_disc_live_parallel();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    assert!(actor.rewrites_settle(), "setup: the settling path");
    let (retained, snapshot) = kp_race_retention_read(&mut actor).await;
    assert!(!retained.is_empty(), "setup: the group is live pending");
    let mut image = vec![ConversationItem::user("kp-race summary")];
    image.extend(retained);
    actor.push_tool_result(ConversationItem::tool_result("c1", "kp-race late result"));
    assert!(kp_race_replace(&mut actor, image, snapshot).await, "the compaction did not install");
    assert_eq!(
        kp_race_result_ids(&actor.state.conversation),
        vec!["c1".to_string()],
        "the result that landed after the retention read was dropped by the replace"
    );
    assert_eq!(
        actor.state.native.checkpoint.as_ref().unwrap().matches_history(&actor.state.conversation),
        Ok(()),
        "the checkpoint no longer describes memory"
    );
}

/// The plain path (no settling storage, `!rewrites_settle`): the replace installs at once, so
/// a result that landed after the retention read is dropped the same way.
#[tokio::test]
async fn kp_race_result_between_retention_read_and_plain_replace_survives() {
    let call = |id: &str| xai_grok_sampling_types::ToolCall {
        namespace: None,
        id: id.into(),
        name: "alpha__lookup".to_string(),
        arguments: "{}".into(),
    };
    let assistant = ConversationItem::assistant_tool_calls(vec![call("c1"), call("c2")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(assistant.clone());
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "first"));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![
        ConversationItem::user("kp-race summary"),
        assistant,
        ConversationItem::tool_result("c1", "first"),
    ];
    h.handle.push_tool_result(ConversationItem::tool_result("c2", "kp-race late result"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await, "the compaction did not install");
    assert_eq!(
        kp_race_result_ids(&h.handle.get_conversation().await),
        vec!["c1".to_string(), "c2".to_string()],
        "the result that landed after the retention read was dropped by the replace"
    );
}

/// A result for a call the compacted image does not hold has nothing to answer (the compaction
/// summarised the call), so the replace leaves it out instead of installing an orphan result.
#[tokio::test]
async fn kp_race_result_for_a_summarised_call_is_not_carried() {
    let h = TestHarness::new();
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
        xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: "c1".into(),
            name: "alpha__lookup".to_string(),
            arguments: "{}".into(),
        },
    ]));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "kp-race orphan"));
    let image = vec![ConversationItem::user("kp-race summary")];
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(
        kp_race_result_ids(&h.handle.get_conversation().await),
        Vec::<String>::new(),
        "an orphan result was installed"
    );
}

/// A snapshot longer than memory means the history was rewritten under the compaction; its
/// image is stale, so the replace is refused and memory is unchanged.
#[tokio::test]
async fn kp_race_replace_with_a_snapshot_longer_than_memory_is_refused() {
    let h = TestHarness::new();
    h.handle.push_assistant_response(ConversationItem::assistant("kp-race one"));
    let before = h.handle.get_conversation().await;
    let installed = h
        .handle
        .replace_conversation_for_compaction_acked(
            vec![ConversationItem::user("kp-race summary")],
            CompactionSnapshot::of(&[before.clone(), vec![ConversationItem::assistant("kp-race gone")]].concat()),
        )
        .await;
    assert!(!installed, "a stale image was installed");
    assert_eq!(h.handle.get_conversation().await.len(), before.len(), "memory changed");
}

/// A result the image already holds (a retained delivered sibling) is not carried twice.
#[tokio::test]
async fn kp_race_result_the_image_already_holds_is_not_duplicated() {
    let h = TestHarness::new();
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
        xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: "c1".into(),
            name: "alpha__lookup".to_string(),
            arguments: "{}".into(),
        },
    ]));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = h.handle.get_conversation().await;
    let mut image = image;
    image.push(ConversationItem::tool_result("c1", "kp-race held"));
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "kp-race held"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(kp_race_result_ids(&h.handle.get_conversation().await), vec!["c1".to_string()]);
}

fn kp_race_call(id: &str) -> xai_grok_sampling_types::ToolCall {
    xai_grok_sampling_types::ToolCall {
        namespace: None,
        id: id.into(),
        name: "alpha__lookup".to_string(),
        arguments: "{}".into(),
    }
}

/// Item kinds in order, with tool results named by the call they answer: `asst`, `res:c1`, ...
fn kp_race_shape(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .map(|item| match item {
            ConversationItem::Assistant(_) => "asst".to_string(),
            ConversationItem::ToolResult(result) => format!("res:{}", result.tool_call_id),
            ConversationItem::User(_) => "user".to_string(),
            _ => "other".to_string(),
        })
        .collect()
}

/// (1) Two late results land inside the window. Both are carried, each right after its call's
/// group, so a mutant that stops after the first carried result fails, and neither lands after
/// the trailing summary.
#[tokio::test]
async fn kp_race_two_late_results_are_carried_each_after_its_call() {
    let assistant = ConversationItem::assistant_tool_calls(vec![kp_race_call("c1"), kp_race_call("c2")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(assistant.clone());
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    // The compacted image keeps the call in place, and the summary follows it.
    let image = vec![assistant, ConversationItem::user("kp-race summary")];
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "late c1"));
    h.handle.push_tool_result(ConversationItem::tool_result("c2", "late c2"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    let conversation = h.handle.get_conversation().await;
    assert_eq!(
        kp_race_shape(&conversation),
        vec!["asst", "res:c1", "res:c2", "user"],
        "both late results must follow their call, before the summary"
    );
}

/// (3) The carried result of one call of a parallel set goes after the delivered sibling's
/// result, and before the summary that follows the group.
#[tokio::test]
async fn kp_race_carried_result_follows_the_delivered_sibling_before_the_summary() {
    let assistant = ConversationItem::assistant_tool_calls(vec![kp_race_call("c1"), kp_race_call("c2")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(assistant.clone());
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "delivered c1"));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![
        assistant,
        ConversationItem::tool_result("c1", "delivered c1"),
        ConversationItem::user("kp-race summary"),
    ];
    h.handle.push_tool_result(ConversationItem::tool_result("c2", "late c2"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(
        kp_race_shape(&h.handle.get_conversation().await),
        vec!["asst", "res:c1", "res:c2", "user"],
        "the late sibling result must sit with its call's group, before the summary"
    );
}

/// Two Assistant groups in the image, each getting one late result. Each result goes right after
/// its own call's group, not after the first Assistant item with calls.
#[tokio::test]
async fn kp_race_late_results_of_two_assistant_groups_each_follow_their_own_group() {
    let first = ConversationItem::assistant_tool_calls(vec![kp_race_call("a1")]);
    let second = ConversationItem::assistant_tool_calls(vec![kp_race_call("b1")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(first.clone());
    h.handle.push_assistant_response(second.clone());
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![first, second, ConversationItem::user("kp-race summary")];
    h.handle.push_tool_result(ConversationItem::tool_result("b1", "late b1"));
    h.handle.push_tool_result(ConversationItem::tool_result("a1", "late a1"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(
        kp_race_shape(&h.handle.get_conversation().await),
        vec!["asst", "res:a1", "asst", "res:b1", "user"],
        "each late result must sit right after its own call's group"
    );
}

/// The settling path (a compound authority) with the retained group in place and the summary
/// after it: the carried result goes right after its call's group, before the summary, and the
/// checkpoint still matches memory. The other placement tests run on the plain path.
#[tokio::test]
async fn kp_race_carried_result_goes_after_its_group_before_the_summary_on_the_compound_path() {
    let (base, items) = kp_disc_live_parallel();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    assert!(actor.rewrites_settle(), "setup: the settling path");
    let (retained, snapshot) = kp_race_retention_read(&mut actor).await;
    assert!(!retained.is_empty(), "setup: the group is live pending");
    let mut image = retained;
    image.push(ConversationItem::user("kp-race summary"));
    actor.push_tool_result(ConversationItem::tool_result("c1", "kp-race late c1"));
    assert!(kp_race_replace(&mut actor, image, snapshot).await, "the compaction did not install");
    let shape = kp_race_shape(&actor.state.conversation);
    let result_at = shape.iter().position(|kind| kind == "res:c1").expect("the late result was dropped by the replace");
    assert_eq!(shape.last().map(String::as_str), Some("user"), "the summary stays last: {shape:?}");
    assert!(result_at + 1 < shape.len(), "the result landed after the summary: {shape:?}");
    assert!(
        matches!(&actor.state.conversation[result_at - 1], ConversationItem::Assistant(a) if a.tool_calls.iter().any(|c| c.id.as_ref() == "c1")),
        "the result is not right after the call that holds c1: {shape:?}"
    );
    assert_eq!(
        actor.state.native.checkpoint.as_ref().unwrap().matches_history(&actor.state.conversation),
        Ok(()),
        "the checkpoint no longer describes memory"
    );
}

/// kp-compact-summary (3): the window holds a second response the actor captured natively (a
/// Discovery `server_tool_use` and a client call, so the checkpoint gets a new link and a Waiting
/// ledger entry), not an item pushed outside the capture. The compound replace must keep both
/// groups live, carry the response in order, and leave the checkpoint matching memory; a later
/// result for the new call must then find its call. The disk models the legacy head
/// (`with_legacy_head`): the capture re-anchors memory on its own transaction, and a disk that does
/// not model the head makes every later compound defer on the anchor check.
#[tokio::test]
async fn kp_race_window_response_captured_natively_survives_the_compound_replace() {
    use crate::persistence::native::{NativeAppendAck, NativePrimaryPublication};
    use xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent;
    let (base, items) = kp_disc_live_parallel();
    let disk = KpbDisk::with_legacy_head(&base);
    let mut actor = kpb_session(&items, &disk).await;
    assert!(actor.rewrites_settle(), "setup: the settling path");
    let (retained, snapshot) = kp_race_retention_read(&mut actor).await;
    assert!(!retained.is_empty(), "setup: the group is live pending");
    let lineage = actor.state.native.lineage.clone().expect("setup: a native lineage");
    let lease = actor
        .begin_native_capture(lineage, "kp-sum-window".into(), 2, None, NativePrimaryPublication::Legacy)
        .expect("setup: the window capture begins");
    let attempt = s3l_attempt(
        S3lProfile::Observed,
        1,
        "tool_use",
        vec![
            s3l_json!({"type":"server_tool_use","id":"s2","name":"tool_search_tool_regex","input":{"query":"fetch"}}),
            s3l_json!({"type":"tool_use","id":"c9","name":"alpha__lookup","input":{}}),
        ],
    );
    let outputs = s3l_output_items(&attempt);
    let ack = actor
        .append_native_evidence("kp-sum-window".into(), lease, NativeEvidenceEvent::Attempt(attempt))
        .await
        .expect("setup: the window response is captured");
    assert!(matches!(ack, NativeAppendAck::Applied { .. }), "setup: {ack:?}");
    for output in outputs {
        actor.push_model_output(output);
    }
    let mut image = vec![ConversationItem::user("kp-race summary")];
    image.extend(retained);
    assert!(
        kp_race_replace(&mut actor, image, snapshot).await,
        "the compaction did not install over a natively captured window response"
    );
    let calls: Vec<String> = actor
        .state
        .conversation
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Assistant(assistant) => Some(assistant.tool_calls.iter().map(|c| c.id.to_string())),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(calls.contains(&"c9".to_string()), "the captured call was dropped: {calls:?}");
    assert_eq!(
        actor.state.native.checkpoint.as_ref().unwrap().matches_history(&actor.state.conversation),
        Ok(()),
        "the checkpoint no longer describes memory"
    );
    let live = kpb_states(actor.state.native.checkpoint.as_ref().unwrap())
        .into_iter()
        .filter(|state| state == "LivePending")
        .count();
    assert_eq!(live, 2, "both groups must stay live pending");
    actor.push_tool_result(ConversationItem::tool_result("c9", "after the replace c9"));
    assert_eq!(kp_race_result_ids(&actor.state.conversation), vec!["c9".to_string()]);
}

/// kp-compact-summary review: an integrity repair inside the summarised prefix. A new prompt that
/// lands during the summary call repairs the dangling call c2 by inserting a synthetic result
/// inside memory[..history_len], so memory[history_len..] starts one item early and an item the
/// summary already covers would be carried again. The replace must refuse: the prefix the image
/// was built from is not the prefix memory has.
#[tokio::test]
async fn kp_race_prefix_repaired_during_the_summary_refuses_the_replace() {
    let a1 = ConversationItem::assistant_tool_calls(vec![kp_race_call("c1"), kp_race_call("c2")]);
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user(
        "<user_query>\nfirst task\n</user_query>",
    ));
    h.handle.push_assistant_response(a1);
    h.handle
        .push_tool_result(ConversationItem::tool_result("c1", "r1"));
    h.handle
        .push_assistant_response(ConversationItem::assistant("kp-pref note before the read"));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    h.handle.push_user_message(ConversationItem::user(
        "<user_query>\nkp-pref steer\n</user_query>",
    ));
    let before = h.handle.get_conversation().await;
    assert!(
        before.len() > snapshot.len + 1,
        "setup: the repair inserted a result inside the prefix: {:?}",
        kp_race_shape(&before)
    );
    let image = vec![ConversationItem::user("summary")];
    let installed = h
        .handle
        .replace_conversation_for_compaction_acked(image, snapshot)
        .await;
    let after = h.handle.get_conversation().await;
    assert!(
        !installed,
        "the replace installed over a prefix that changed under it: {:?}",
        kp_race_shape(&after)
    );
    assert_eq!(
        kp_race_shape(&after),
        kp_race_shape(&before),
        "a refused replace must leave memory alone"
    );
}

/// The other direction: the integrity repair removes a duplicate tool result from the prefix, so
/// memory[history_len..] starts one item late and a window item (the new prompt) would be
/// dropped without a word. The replace must refuse instead.
#[tokio::test]
async fn kp_race_prefix_deduplicated_during_the_summary_refuses_the_replace() {
    let h = TestHarness::new();
    h.handle.replace_conversation(vec![
        ConversationItem::user("<user_query>\nfirst task\n</user_query>"),
        ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]),
        ConversationItem::tool_result("c1", "r1"),
        ConversationItem::tool_result("c1", "r1 duplicate"),
        ConversationItem::assistant("kp-pref note before the read"),
    ]);
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    assert_eq!(snapshot.len, 5, "setup: the duplicate result is in memory");
    h.handle.push_user_message(ConversationItem::user(
        "<user_query>\nkp-pref steer\n</user_query>",
    ));
    let before = h.handle.get_conversation().await;
    assert_eq!(
        before.len(),
        5,
        "setup: the repair removed the duplicate and the steer was appended"
    );
    let installed = h
        .handle
        .replace_conversation_for_compaction_acked(
            vec![ConversationItem::user("summary")],
            snapshot,
        )
        .await;
    let after = h.handle.get_conversation().await;
    assert!(
        !installed,
        "the replace installed over a prefix that changed under it and dropped the steer: {:?}",
        kp_race_shape(&after)
    );
    assert_eq!(
        kp_race_shape(&after),
        kp_race_shape(&before),
        "a refused replace must leave memory alone"
    );
}

/// A repair that lands at the end of the prefix (the last call is the open one) leaves the
/// summarised items where they were: the synthetic result and the prompt are window, carried once.
#[tokio::test]
async fn kp_race_repair_after_the_prefix_is_carried_as_window() {
    let h = TestHarness::new();
    h.handle.push_user_message(ConversationItem::user("<user_query>\nfirst task\n</user_query>"));
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    h.handle.push_user_message(ConversationItem::user("<user_query>\nkp-pref steer\n</user_query>"));
    let image = vec![
        ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]),
        ConversationItem::user("kp-race summary"),
    ];
    assert!(
        h.handle.replace_conversation_for_compaction_acked(image, snapshot).await,
        "a repair after the prefix is window, not a prefix change"
    );
    assert_eq!(
        kp_race_shape(&h.handle.get_conversation().await),
        vec!["asst", "res:c1", "user", "user"],
        "the synthetic result sits with its call and the prompt is carried once"
    );
}

/// The same length is not the same prefix: an item rewritten in place is refused.
#[tokio::test]
async fn kp_race_prefix_rewritten_in_place_during_the_summary_refuses_the_replace() {
    let h = TestHarness::new();
    h.handle.replace_conversation(vec![
        ConversationItem::user("<user_query>\nfirst task\n</user_query>"),
        ConversationItem::assistant("kp-pref reply"),
    ]);
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    h.handle.replace_conversation(vec![
        ConversationItem::user("<user_query>\nfirst task\n</user_query>"),
        ConversationItem::assistant("kp-pref reply, rewritten"),
    ]);
    let before = h.handle.get_conversation().await;
    let installed = h
        .handle
        .replace_conversation_for_compaction_acked(vec![ConversationItem::user("kp-race summary")], snapshot)
        .await;
    assert!(!installed, "an image over a rewritten prefix was installed");
    assert_eq!(
        serde_json::to_string(&h.handle.get_conversation().await).unwrap(),
        serde_json::to_string(&before).unwrap(),
        "a refused replace must leave memory alone"
    );
}

/// An item that is not a tool result lands in the window (an assistant note). It is chronologically
/// after everything the image holds, so it is carried at the end of the image, in order.
#[tokio::test]
async fn kp_race_non_result_item_between_retention_read_and_replace_survives() {
    let assistant = ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(assistant.clone());
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![assistant, ConversationItem::user("kp-race summary")];
    h.handle.push_assistant_response(ConversationItem::assistant("kp-race note in the window"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(
        kp_race_shape(&h.handle.get_conversation().await),
        vec!["asst", "user", "asst"],
        "the assistant note that landed after the retention read was dropped by the replace"
    );
}

/// A new assistant tool call and its result land in the window, and the result of the call the
/// image holds lands after them. All of it survives: the new call and its result are carried in
/// order at the end of the image, and the older call's result keeps its place after its group.
#[tokio::test]
async fn kp_race_new_tool_call_and_its_result_in_the_window_survive() {
    let assistant = ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(assistant.clone());
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![assistant, ConversationItem::user("kp-race summary")];
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![kp_race_call("c2")]));
    h.handle.push_tool_result(ConversationItem::tool_result("c2", "window c2"));
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "window c1"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(
        kp_race_shape(&h.handle.get_conversation().await),
        vec!["asst", "res:c1", "user", "asst", "res:c2"],
        "the new call and its result, or the older call's result, was dropped by the replace"
    );
}

/// The turn goes on after the replace: the later result of a call that landed in the window must
/// find its call, not become an orphan.
#[tokio::test]
async fn kp_race_later_result_for_a_call_carried_from_the_window_is_not_an_orphan() {
    let assistant = ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]);
    let h = TestHarness::new();
    h.handle.push_assistant_response(assistant.clone());
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![assistant, ConversationItem::user("kp-race summary")];
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![kp_race_call("c2"), kp_race_call("c3")]));
    h.handle.push_tool_result(ConversationItem::tool_result("c2", "window c2"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    h.handle.push_tool_result(ConversationItem::tool_result("c3", "after the replace c3"));
    let conversation = h.handle.get_conversation().await;
    assert_eq!(
        kp_race_shape(&conversation),
        vec!["asst", "user", "asst", "res:c2", "res:c3"],
        "the call of the later result was dropped by the replace"
    );
    let mut seen_calls = std::collections::HashSet::new();
    for item in &conversation {
        match item {
            ConversationItem::Assistant(assistant) => {
                seen_calls.extend(assistant.tool_calls.iter().map(|call| call.id.to_string()));
            }
            ConversationItem::ToolResult(result) => assert!(
                seen_calls.contains(result.tool_call_id.as_str()),
                "orphan result for {}",
                result.tool_call_id
            ),
            _ => {}
        }
    }
}

/// A result for a call the compaction summarised stays out even when other items of the window
/// are carried.
#[tokio::test]
async fn kp_race_result_for_a_summarised_call_stays_out_when_the_window_is_carried() {
    let h = TestHarness::new();
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![kp_race_call("c1")]));
    let snapshot = CompactionSnapshot::of(&h.handle.get_conversation().await);
    let image = vec![ConversationItem::user("kp-race summary")];
    h.handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![kp_race_call("c2")]));
    h.handle.push_tool_result(ConversationItem::tool_result("c1", "summarised call"));
    h.handle.push_tool_result(ConversationItem::tool_result("c2", "window c2"));
    assert!(h.handle.replace_conversation_for_compaction_acked(image, snapshot).await);
    assert_eq!(
        kp_race_shape(&h.handle.get_conversation().await),
        vec!["user", "asst", "res:c2"],
        "only the result of the summarised call may stay out"
    );
}

/// The settling path: a new assistant call and its result land in the window of a compaction
/// that keeps a live pending group. The compound installs and the call and result survive.
#[tokio::test]
async fn kp_race_new_tool_call_in_the_window_survives_the_compound_replace() {
    let (base, items) = kp_disc_live_parallel();
    let disk = KpbDisk::with(&base);
    let mut actor = kpb_session(&items, &disk).await;
    assert!(actor.rewrites_settle(), "setup: the settling path");
    let (retained, snapshot) = kp_race_retention_read(&mut actor).await;
    let mut image = vec![ConversationItem::user("kp-race summary")];
    image.extend(retained);
    actor.push_message(ConversationItem::assistant_tool_calls(vec![kp_race_call("c9")]));
    actor.push_tool_result(ConversationItem::tool_result("c9", "window c9"));
    assert!(kp_race_replace(&mut actor, image, snapshot).await, "the compaction did not install");
    let ids = kp_race_result_ids(&actor.state.conversation);
    assert_eq!(ids, vec!["c9".to_string()], "the window's call or result was dropped by the replace");
    assert_eq!(
        actor.state.native.checkpoint.as_ref().unwrap().matches_history(&actor.state.conversation),
        Ok(()),
        "the checkpoint no longer describes memory"
    );
}

/// kp-compact-retry: the cost of the prefix digest. A compaction pays `CompactionSnapshot::of` at
/// the history read and `is_prefix_of` at the replace, each a SHA-256 over the serialised items.
/// Run with `--ignored --nocapture` (release for the shipped number).
#[test]
#[ignore = "measurement, not a check"]
fn kp_retry_digest_cost_on_a_large_session() {
    let turns = 2_000usize;
    let mut conversation = vec![ConversationItem::system("kp-retry digest system")];
    for turn in 0..turns {
        conversation.push(ConversationItem::user(format!("<user_query>\nprompt {turn}\n</user_query>")));
        conversation.push(ConversationItem::assistant_tool_calls(vec![kp_race_call(&format!("c{turn}"))]));
        conversation.push(ConversationItem::tool_result(&format!("c{turn}"), "x".repeat(8_000)));
        conversation.push(ConversationItem::assistant("y".repeat(1_000)));
    }
    let bytes = serde_json::to_vec(&conversation).unwrap().len();
    let runs = 10u32;
    let started = std::time::Instant::now();
    for _ in 0..runs {
        let snapshot = CompactionSnapshot::of(&conversation);
        assert!(snapshot.is_prefix_of(&conversation));
    }
    let per_compaction = started.elapsed() / runs;
    eprintln!(
        "KP_RETRY_DIGEST_COST items={} serialized_bytes={} per_compaction_of_plus_is_prefix_of={:?}",
        conversation.len(),
        bytes,
        per_compaction
    );
}

// ============================================================================
// kp-fu-a (n17): an error after the capture write's acknowledgement fails native closed
// ============================================================================

/// The capture write is acknowledged and lands on disk, then the step that installs it in
/// memory fails. The actor must not stay available with its memory behind the disk: it fails
/// native history closed with that reason, on the lease and on the actor, and it says so.
#[tokio::test]
async fn kpfua_n17_error_after_the_capture_ack_fails_native_closed() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let disk = KpbDisk::default();
    let (handle, token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
    let lease = handle
        .begin_native_primary_capture("mock".into(), "kpfua-n17".into(), 1, None)
        .await
        .unwrap();
    let (attempt, _items) = kpih_attempt_and_items();
    let before = kpih_stored_generation(&disk);
    let shell_lease = lease.clone();
    super::mutations::FAIL_AFTER_CAPTURE_ACK
        .with(|fault| fault.set(Some(NativeUnavailable::InvalidReference)));
    let refused = handle
        .append_native_evidence(
            "kpfua-n17".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::InvalidReference));
    assert!(
        kpih_stored_generation(&disk) > before,
        "the acknowledged write is on disk: before={before:?} now={:?}",
        kpih_stored_generation(&disk)
    );
    assert_eq!(
        shell_lease.reserve(1).err(),
        Some(NativeUnavailable::InvalidReference),
        "the shell's lease refuses further evidence for the rest of the turn"
    );
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::InvalidReference),
        "memory is behind the disk, so the actor must be unavailable, not silently available"
    );
    assert_eq!(
        handle
            .begin_native_primary_capture("mock".into(), "kpfua-later".into(), 2, None)
            .await
            .err(),
        Some(NativeUnavailable::InvalidReference),
        "no later capture starts on top of the divergence"
    );
    let warned = log.site("capture_install");
    assert_eq!(warned.len(), 1, "{:?}", log.all());
    assert!(warned[0].starts_with("WARN "), "{}", warned[0]);
    assert!(warned[0].contains("InvalidReference"), "{}", warned[0]);
    token.cancel();
}

#[path = "sonnet_dropped_pair_tests.rs"]
mod sonnet_dropped_pair;

// ============================================================================
// n17 pending (apex HANDOFF-apex-n17-pending.md@bce1e73): actor bootstrap rejects every
// owner-less Pending primary it finds on disk.
// ============================================================================

/// The n17 setup: a capture write is acknowledged and lands, then the install step fails, so
/// the disk keeps a `Pending` primary that no live lease owns once this actor is gone.
async fn n17p_leave_orphan_pending(disk: &KpbDisk, request: &str) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (handle, token) = kpih_spawn(disk, crate::actor::NativeTimeouts::PRODUCTION);
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), 1, None)
        .await
        .unwrap();
    let (attempt, _items) = kpih_attempt_and_items();
    super::mutations::FAIL_AFTER_CAPTURE_ACK
        .with(|fault| fault.set(Some(NativeUnavailable::InvalidReference)));
    let _ = handle
        .append_native_evidence(
            request.into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    token.cancel();
    assert_eq!(n17p_resolutions(disk), vec!["Pending".to_string()], "precondition: one orphan Pending");
}

/// `primary_resolution` of every primary record on disk, in ledger order.
fn n17p_resolutions(disk: &KpbDisk) -> Vec<String> {
    disk.checkpoint
        .lock()
        .unwrap()
        .as_ref()
        .map(|checkpoint| {
            checkpoint
                .ledger
                .transitions
                .iter()
                .filter_map(|t| t.get("primary_resolution").and_then(|v| v.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// T1: a restarted actor resolves the orphan `Rejected` with the Rejected-arm effects, in one write.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-t1").await;
    let before = kpih_stored_generation(&disk).unwrap();
    let (handle, token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
    let read = handle.read_native_history().await;
    println!("N17P_T1 read_ok={} resolutions={:?} generation={:?}", read.is_ok(), n17p_resolutions(&disk), kpih_stored_generation(&disk));
    assert!(read.is_ok(), "the restarted actor stays available: {:?}", read.err());
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()], "the orphan is Rejected on disk");
    assert_eq!(kpih_stored_generation(&disk), Some(before + 1), "exactly one write");
    let stored = disk.checkpoint.lock().unwrap().clone().unwrap();
    let marker = stored
        .ledger
        .lifecycle
        .terminal
        .get("n17p-t1:1")
        .expect("a terminal marker for the rejected attempt");
    assert_eq!(marker.outcome, NativeUnavailable::Cancelled);
    assert_eq!(stored.ledger.lifecycle.exchanges.get("n17p-t1").map(String::as_str), Some("Terminal"));
    assert!(
        stored.ledger.groups.iter().all(|group| group.state != "LivePending"),
        "no LivePending group is left behind: {:?}",
        stored.ledger.groups.iter().map(|g| g.state.clone()).collect::<Vec<_>>()
    );
    token.cancel();
}

/// T2: the pass is idempotent; a third actor finds nothing Pending and writes nothing.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_is_idempotent() {
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-t2").await;
    let (second, second_token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
    let _ = second.read_native_history().await;
    second_token.cancel();
    let after_second = kpih_stored_generation(&disk);
    let writes_after_second = disk.log.lock().unwrap().iter().filter(|w| w.starts_with('k')).count();
    let (third, third_token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
    assert!(third.read_native_history().await.is_ok());
    let writes_after_third = disk.log.lock().unwrap().iter().filter(|w| w.starts_with('k')).count();
    println!("N17P_T2 resolutions={:?} gen2={after_second:?} gen3={:?} writes2={writes_after_second} writes3={writes_after_third}", n17p_resolutions(&disk), kpih_stored_generation(&disk));
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()]);
    assert_eq!(kpih_stored_generation(&disk), after_second, "the third bootstrap writes nothing");
    assert_eq!(writes_after_third, writes_after_second, "no native write from the third actor");
    third_token.cancel();
}

/// T6: a failed reject write leaves the leak, never wedges: the actor stays available, the
/// record stays Pending, and one warning names the site.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_failed_write_does_not_wedge() {
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-t6").await;
    let before = kpih_stored_generation(&disk);
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    disk.fail_native.store(true, std::sync::atomic::Ordering::SeqCst);
    let (handle, token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
    let read = handle.read_native_history().await;
    let warned = log.site("orphan_primary_reject");
    println!("N17P_T6 read_ok={} resolutions={:?} warned={warned:?}", read.is_ok(), n17p_resolutions(&disk));
    assert!(read.is_ok(), "a failed orphan reject must not make native unavailable: {:?}", read.err());
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);
    assert_eq!(kpih_stored_generation(&disk), before);
    assert_eq!(warned.len(), 1, "{:?}", log.all());
    assert!(warned[0].starts_with("WARN "), "{}", warned[0]);
    token.cancel();
}

/// Count of native writes (`k`/`kc`) the fake disk has seen.
fn n17p_native_writes(disk: &KpbDisk) -> usize {
    disk.log.lock().unwrap().iter().filter(|w| w.starts_with('k')).count()
}

/// Group states on disk, in ledger order.
fn n17p_group_states(disk: &KpbDisk) -> Vec<String> {
    disk.checkpoint
        .lock()
        .unwrap()
        .as_ref()
        .map(|checkpoint| checkpoint.ledger.groups.iter().map(|g| g.state.clone()).collect())
        .unwrap_or_default()
}

/// Bytes of the `current` role of the generation reservation of the stored checkpoint.
fn n17p_reserved(disk: &KpbDisk) -> (u64, u64, u64) {
    let stored = disk.checkpoint.lock().unwrap().clone().unwrap();
    let current = stored.reservation().expect("reservation").current;
    (current.bytes().unwrap(), current.active_bytes, current.ledger_bytes)
}

/// A live actor `A` whose capture is acknowledged and Pending, with its outputs pushed into
/// history. Returns the handle, token and lease.
async fn n17p_live_pending(
    disk: &KpbDisk,
    request: &str,
) -> (
    crate::handle::ChatStateHandle,
    tokio_util::sync::CancellationToken,
    xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (handle, token) = kpih_spawn(disk, crate::actor::NativeTimeouts::PRODUCTION);
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), 1, None)
        .await
        .unwrap();
    let (attempt, items) = kpih_attempt_and_items();
    handle
        .append_native_evidence(
            request.into(),
            lease.clone(),
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await
        .unwrap();
    for item in &items {
        handle.push_model_output(item.clone());
    }
    handle.get_conversation().await;
    assert_eq!(n17p_resolutions(disk), vec!["Pending".to_string()], "precondition: A's live Pending");
    (handle, token, lease)
}

/// T3: a second process rejects A's live Pending; A's later Committed resolve is refused
/// `StaleHistory` and A fails closed (the CAS fence, apex finding 3).
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_cross_actor_reject_fails_live_resolve_closed() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    let (a, a_token, lease) = n17p_live_pending(&disk, "n17p-t3").await;
    let history = disk.history.lock().unwrap().clone();
    let b = kpb_actor_with(history, &disk, test_config()).await;
    assert_eq!(b.state.native.unavailable, None, "B bootstraps available");
    let resolved = a
        .resolve_native_primary(lease, crate::persistence::native::NativePrimaryDecision::Committed)
        .await;
    println!("N17P_T3 disk={:?} a_resolve={:?}", n17p_resolutions(&disk), resolved.as_ref().err());
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()], "B rejected the orphan");
    assert_eq!(resolved.err(), Some(NativeUnavailable::StaleHistory), "A's resolve is fenced");
    assert!(a.read_native_history().await.is_err(), "A is unavailable after the refusal");
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()], "the disk shows Rejected only");
    a_token.cancel();
}

/// T3b: the same actor's live Pending (shell gave up, lease kept) is not rejected by a later
/// owner registration; the late resolve still commits. Kills "snapshot at registration".
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_same_actor_live_pending_is_not_rejected() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    let config = kpb_messages_config();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        Vec::new(),
        config.clone(),
        Default::default(),
        Box::new(KpbPersistence(disk.clone())),
        event_tx,
        token.clone(),
        crate::actor::NativeTimeouts::PRODUCTION,
    );
    let lease = handle
        .begin_native_primary_capture("mock".into(), "n17p-t3b".into(), 1, None)
        .await
        .unwrap();
    let (attempt, items) = kpih_attempt_and_items();
    handle
        .append_native_evidence("n17p-t3b".into(), lease.clone(), NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)))
        .await
        .unwrap();
    for item in &items {
        handle.push_model_output(item.clone());
    }
    handle.get_conversation().await;
    let before = (kpih_stored_generation(&disk), n17p_native_writes(&disk));
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = handle
        .register_native_history_owner(
            "mock".into(),
            "n17p-owner".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    println!("N17P_T3B registration_ok={} disk={:?}", guard.is_ok(), n17p_resolutions(&disk));
    assert!(guard.is_ok(), "the second owner registration succeeds: {:?}", guard.as_ref().err());
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()], "A's live Pending is not rejected");
    assert_eq!((kpih_stored_generation(&disk), n17p_native_writes(&disk)), before, "registration wrote nothing");
    let resolved = handle
        .resolve_native_primary(lease, crate::persistence::native::NativePrimaryDecision::Committed)
        .await;
    assert!(
        matches!(resolved, Ok(crate::persistence::native::NativeAppendAck::Applied { .. })),
        "the late resolve commits: {resolved:?}"
    );
    assert_eq!(n17p_resolutions(&disk), vec!["Committed".to_string()]);
    token.cancel();
}

/// T4: with the switch off the bootstrap writes nothing; the first Selected owner registration
/// applies the held snapshot.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_held_until_selected_when_switch_false() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-t4").await;
    let writes = n17p_native_writes(&disk);
    let before = kpih_stored_generation(&disk);
    let config = kpb_messages_config();
    let mut actor = kpb_actor_held(Vec::new(), &disk, config.clone()).await;
    println!("N17P_T4 held resolutions={:?}", n17p_resolutions(&disk));
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()], "a held bootstrap rejects nothing");
    assert_eq!((kpih_stored_generation(&disk), n17p_native_writes(&disk)), (before, writes));
    let key = actor.state.native.issuer.registration_key();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let guard = actor
        .register_native_history_owner(
            key,
            "mock".into(),
            "n17p-owner".into(),
            kpb_domain(&config),
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await;
    assert!(guard.is_ok(), "registration succeeds: {:?}", guard.as_ref().err());
    println!("N17P_T4 registered resolutions={:?}", n17p_resolutions(&disk));
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()], "the Selected registration applies it");
    assert_eq!(kpih_stored_generation(&disk), before.map(|g| g + 1));
}

/// An orphan whose response stopped on a lone `server_tool_use` (no result): the group is
/// `LivePending`, the shape the planner refuses under a Fresh tail until the record is rejected.
async fn n17p_leave_live_group_orphan(disk: &KpbDisk, request: &str) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (handle, token) = kpih_spawn(disk, crate::actor::NativeTimeouts::PRODUCTION);
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), 1, None)
        .await
        .unwrap();
    let (mut attempt, _items) = kpih_attempt_and_items();
    attempt.blocks.truncate(1);
    attempt.view_roles.truncate(1);
    attempt.view_digests.truncate(1);
    attempt.source_stop_reason = Some("tool_use".into());
    super::mutations::FAIL_AFTER_CAPTURE_ACK
        .with(|fault| fault.set(Some(NativeUnavailable::InvalidReference)));
    let _ = handle
        .append_native_evidence(request.into(), lease, NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)))
        .await;
    token.cancel();
    assert_eq!(n17p_resolutions(disk), vec!["Pending".to_string()], "precondition: one orphan Pending");
}

/// T5: a Committed primary is never touched by the boot pass.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_leaves_committed_untouched() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    let (handle, token, lease) = n17p_live_pending(&disk, "n17p-t5").await;
    handle
        .resolve_native_primary(lease, crate::persistence::native::NativePrimaryDecision::Committed)
        .await
        .unwrap();
    token.cancel();
    assert_eq!(n17p_resolutions(&disk), vec!["Committed".to_string()], "precondition");
    let before = (kpih_stored_generation(&disk), n17p_native_writes(&disk));
    let history = disk.history.lock().unwrap().clone();
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let actor = kpb_actor_with(history, &disk, test_config()).await;
    println!("N17P_T5 resolutions={:?} unavailable={:?}", n17p_resolutions(&disk), actor.state.native.unavailable);
    assert_eq!(actor.state.native.unavailable, None::<NativeUnavailable>);
    assert_eq!(n17p_resolutions(&disk), vec!["Committed".to_string()]);
    assert_eq!((kpih_stored_generation(&disk), n17p_native_writes(&disk)), before, "no write");
    assert!(log.site("orphan_primary_reject").is_empty(), "a Committed record is never even attempted: {:?}", log.all());
}

/// T9: while native is unavailable (a failed `matches_history` at bootstrap sets it) the pass
/// writes nothing and warns nothing. Drives the pass directly with `unavailable` set.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_skipped_while_unavailable() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-t9").await;
    let before = (kpih_stored_generation(&disk), n17p_native_writes(&disk));
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let mut actor = kpb_actor_held(Vec::new(), &disk, test_config()).await;
    assert_eq!(actor.state.native.orphan_primaries.len(), 1, "precondition: a held snapshot");
    actor.state.native.unavailable = Some(NativeUnavailable::StaleHistory);
    actor.apply_native_orphan_primary_rejects(true).await;
    assert_eq!((kpih_stored_generation(&disk), n17p_native_writes(&disk)), before, "no write");
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);
    assert!(log.site("orphan_primary_reject").is_empty(), "skipped silently: {:?}", log.all());
}

/// T7 (I5 ReserveMonotone): the pass shrinks the generation reservation of the stored
/// checkpoint, strictly, and never grows any role.
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_reserve_shrinks() {
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-t7").await;
    let before = n17p_reserved(&disk);
    let _actor = kpb_actor_with(Vec::new(), &disk, test_config()).await;
    let after = n17p_reserved(&disk);
    println!("N17P_T7 before(bytes,active,ledger)={before:?} after={after:?} d={}", before.0 as i64 - after.0 as i64);
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()]);
    assert!(after.0 < before.0, "the reservation shrinks strictly: {before:?} -> {after:?}");
    assert!(after.1 <= before.1 && after.2 <= before.2, "no role grows: {before:?} -> {after:?}");
}

/// T8 (planner premise): the orphan's discovery group is LivePending on disk, which the
/// planner refuses under a Fresh tail (nsh `LivePending and Fresh`); after the pass it is
/// AbandonedPending with a terminal marker, the shape the planner omits (`OmitSendOnly`,
/// covered by the sampling-types planner tests).
#[tokio::test]
async fn n17p_restart_rejects_orphan_pending_primary_planner_group_abandoned() {
    let disk = KpbDisk::default();
    n17p_leave_live_group_orphan(&disk, "n17p-t8").await;
    let before = n17p_group_states(&disk);
    let _actor = kpb_actor_with(Vec::new(), &disk, test_config()).await;
    let after = n17p_group_states(&disk);
    let stored = disk.checkpoint.lock().unwrap().clone().unwrap();
    println!("N17P_T8 before={before:?} after={after:?} terminal={:?}", stored.ledger.lifecycle.terminal.keys().collect::<Vec<_>>());
    assert!(!before.is_empty() && before.iter().all(|s| s == "LivePending"), "precondition: {before:?}");
    assert!(after.iter().all(|s| s == "AbandonedPending"), "{after:?}");
    assert!(stored.ledger.lifecycle.terminal.contains_key("n17p-t8:1"));
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()], "the orphan record is Rejected");
    assert_eq!(
        stored.ledger.lifecycle.terminal.get("n17p-t8:1").map(|m| m.outcome.clone()),
        Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Cancelled),
        "the terminal marker is Cancelled"
    );
}

/// q2 (øp yes, 11:44 PM ET 12/13; apex pr79 addendum "q2 revised: recommend v_reloadAfterTimeout",
/// formal HANDOFF-formal-n17-ii-boot.md@99897b8): the boot reject write times out and then lands
/// late. The session's next command must see the disk's generation 2 with the record `Rejected`,
/// not the stale `Pending` memory the timed-out pass left behind.
#[tokio::test]
async fn n17p_q2_late_reject_after_timeout_next_command_sees_rejected() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let log = KpihWarnLog::default();
    let _subscriber = tracing::subscriber::set_default(log.clone());
    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "n17p-q2").await;
    let orphan_generation = kpih_stored_generation(&disk).unwrap();

    // The reject write is deferred past the settle limit, so the boot pass times out.
    disk.defer_native
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (handle, token) = kpih_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            cancel_settle: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    // No command is sent while the reject is still deferred: the fake disk serves a read ahead of
    // a deferred write, which production FIFO does not, so a command here would re-read the disk
    // before the late write lands (apex addendum, mock artifact). Wait past the settle limit.
    tokio::time::sleep(KPIH_SHORT_LIMIT * 3).await;
    assert_eq!(kpih_stored_generation(&disk), Some(orphan_generation), "precondition: the deferred reject has not landed");
    assert!(!log.site("orphan_primary_reject").is_empty(), "precondition: the reject timed out: {:?}", log.all());

    // The late write lands, as production FIFO orders it, before the next command.
    disk.release_deferred();
    assert_eq!(kpih_stored_generation(&disk), Some(orphan_generation + 1), "the late reject landed");
    assert_eq!(n17p_resolutions(&disk), vec!["Rejected".to_string()]);

    let read = handle.read_native_history().await;
    let seen = read.as_ref().ok().and_then(|r| r.checkpoint.as_ref().map(|c| c.record.generation));
    println!("N17P_Q2 read_err={:?} memory_generation={seen:?} disk_generation={:?}", read.as_ref().err(), kpih_stored_generation(&disk));
    assert!(read.is_ok(), "the next command's read is served, not refused: {:?}", read.as_ref().err());
    assert_eq!(seen, Some(orphan_generation + 1), "the next command sees the disk generation, not the stale one");
    let memory = read.unwrap().checkpoint.unwrap();
    let resolutions: Vec<String> = memory
        .ledger
        .transitions
        .iter()
        .filter_map(|t| t.get("primary_resolution").and_then(|v| v.as_str()).map(str::to_owned))
        .collect();
    assert_eq!(resolutions, vec!["Rejected".to_string()], "the next command sees the record Rejected, not stale Pending");
    token.cancel();
}

/// q2 apex item 6 setup: a direct actor (commands do not pass through `handle_command`, so
/// nothing reloads) whose boot reject write is deferred past the settle limit. The pass times
/// out and sets `reload_after_reject`; the late write is still deferred when the test acts.
async fn n17p_q2_item6_flagged_actor(disk: &KpbDisk, request: &str) -> ChatStateActor {
    n17p_leave_orphan_pending(disk, request).await;
    disk.defer_native
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let history = disk.history.lock().unwrap().clone();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(history, test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(KpbPersistence(disk.clone())),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts {
            cancel_settle: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.bootstrap_native_history().await;
    assert!(actor.state.native.reload_after_reject, "precondition: the reject timed out and set the flag");
    assert_eq!(actor.state.native.unavailable, None, "precondition: native stays available");
    actor
}

/// q2 apex item 6 (a): while `reload_after_reject` is set, `begin_native_capture` refuses
/// `Indeterminate` instead of starting a capture that would CAS on possibly stale memory.
#[tokio::test]
async fn n17p_q2_item6_capture_refuses_indeterminate_while_reload_after_reject() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    let mut actor = n17p_q2_item6_flagged_actor(&disk, "n17p-q2-6a").await;
    let result = actor.begin_native_capture(
        "mock".into(),
        "n17p-q2-6a-next".into(),
        2,
        None,
        crate::persistence::native::NativePrimaryPublication::Legacy,
    );
    println!("N17P_Q2_6A capture_err={:?} flag={}", result.as_ref().err(), actor.state.native.reload_after_reject);
    assert_eq!(
        result.err(),
        Some(NativeUnavailable::Indeterminate),
        "a capture is refused while memory may lag the disk"
    );
    disk.release_deferred();
}

/// q2 apex item 6 (b): while `reload_after_reject` is set, `write_native_cancel` holds and
/// queues no cancel write on possibly stale memory.
#[tokio::test]
async fn n17p_q2_item6_cancel_holds_while_reload_after_reject() {
    let disk = KpbDisk::default();
    let mut actor = n17p_q2_item6_flagged_actor(&disk, "n17p-q2-6b").await;
    let writes = n17p_native_writes(&disk);
    let queued = actor.write_native_cancel(
        &["n17p-q2-6b-call".to_string()],
        crate::persistence::native::NativeCancelResolution::UserCancelled,
        true,
    );
    println!("N17P_Q2_6B held={} writes_before={writes} writes_after={}", matches!(queued, super::mutations::NativeCancelQueued::Held), n17p_native_writes(&disk));
    assert!(
        matches!(queued, super::mutations::NativeCancelQueued::Held),
        "the cancel is held while memory may lag the disk"
    );
    assert_eq!(n17p_native_writes(&disk), writes, "no cancel write is queued while the flag is set");
    disk.release_deferred();
}

// ============================================================================
// Fleet compaction wedge repro & in-actor recovery tests (stage 1)
// ============================================================================

/// A FIFO-ordered persistence actor over `KpbDisk` that mirrors `SessionPersistence::run`:
/// every write and read executes sequentially in channel arrival order. When a write gate is
/// armed, the worker blocks on that gate until the test releases it, so any `read_native_history`
/// queued behind the write genuinely waits on the FIFO barrier instead of reading ahead.
enum FleetFifoOp {
    PersistMessage(ConversationItem),
    ReplaceHistory(Vec<ConversationItem>),
    ReadNativeHistory(
        tokio::sync::oneshot::Sender<
            Result<crate::persistence::native::NativeRead, S3lUnavailable>,
        >,
    ),
    PersistNativeGeneration(
        crate::persistence::native::NativeWrite,
        tokio::sync::oneshot::Sender<
            Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
        >,
    ),
    PersistNativeCheckpoint(
        crate::persistence::native::NativeWrite,
        tokio::sync::oneshot::Sender<
            Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
        >,
    ),
    PersistNativeRewrite(
        crate::persistence::native::NativeHistoryRewrite,
        tokio::sync::oneshot::Sender<Result<(), S3lUnavailable>>,
    ),
    ReadNativeReconcile(
        tokio::sync::oneshot::Sender<
            Result<crate::persistence::native::NativeReconcileRead, S3lUnavailable>,
        >,
    ),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FleetGateAction {
    /// Complete the write and advance disk (simulates a late-landing write after timeout).
    Land,
    /// Abort the write without modifying disk (simulates a timed-out write that never landed).
    Abort,
    /// Advance disk and still reply `Err(Indeterminate)` immediately (formal C2 `errPub`:
    /// authority published on disk, then `current.json` mirror fails with no timeout).
    LandThenErrIndeterminate,
    /// Advance disk and still reply `Err(Persistence)` immediately (compound post-publish
    /// `s3_recover_selected` error mapping to `Persistence` in `jsonl/mod.rs`).
    LandThenErrPersistence,
    /// Publish `authority.json` (new compound commit) WITHOUT materializing `chat_history.jsonl`,
    /// then reply `Err(Indeterminate)` (simulates post-publish materialization failure).
    PublishAuthorityOnlyThenErrIndeterminate,
    /// Fail without modifying disk, returning a specific `NativeUnavailable` reason.
    FailWith(S3lUnavailable),
}

#[derive(Clone)]
struct FleetFifoControl {
    disk: KpbDisk,
    authority_bytes: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<[u8]>>>>,
    drop_persist_messages: std::sync::Arc<std::sync::atomic::AtomicBool>,
    arm_next_read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    arm_next_native_write: std::sync::Arc<std::sync::atomic::AtomicBool>,
    arm_next_rewrite: std::sync::Arc<std::sync::atomic::AtomicBool>,
    gate_entered: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    gate_release: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<FleetGateAction>>>>,
}

impl FleetFifoControl {
    fn new(disk: KpbDisk) -> (Self, FleetFifoPersistence, tokio::task::JoinHandle<()>) {
        disk.acked.store(true, std::sync::atomic::Ordering::SeqCst);
        disk.legacy_heads
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let initial_authority_bytes = disk.checkpoint.lock().unwrap().as_ref().map(|cp| {
            let bytes = if cp.compound_lineage {
                serde_json::to_vec(&serde_json::json!({
                    "record_kind": "native_compound_commit",
                    "lineage": cp.record.lineage.id,
                    "high_water": cp.record.generation,
                }))
                .unwrap()
            } else {
                kpb_legacy_head_bytes(cp, "kpb-legacy")
            };
            std::sync::Arc::<[u8]>::from(bytes)
        });
        let control = Self {
            disk: disk.clone(),
            authority_bytes: std::sync::Arc::new(std::sync::Mutex::new(initial_authority_bytes)),
            drop_persist_messages: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            arm_next_read: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            arm_next_native_write: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            arm_next_rewrite: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gate_entered: std::sync::Arc::new(std::sync::Mutex::new(None)),
            gate_release: std::sync::Arc::new(std::sync::Mutex::new(None)),
        };
        let worker_control = control.clone();
        let (tx, mut rx) = mpsc::unbounded_channel::<FleetFifoOp>();
        let worker = tokio::spawn(async move {
            use std::sync::atomic::Ordering::SeqCst;
            while let Some(op) = rx.recv().await {
                match op {
                    FleetFifoOp::PersistMessage(item) => {
                        if !worker_control.drop_persist_messages.load(SeqCst) {
                            worker_control.disk.log.lock().unwrap().push("m");
                            worker_control.disk.history.lock().unwrap().push(item);
                        }
                    }
                    FleetFifoOp::ReplaceHistory(items) => {
                        worker_control.disk.log.lock().unwrap().push("h");
                        *worker_control.disk.history.lock().unwrap() = items;
                    }
                    FleetFifoOp::ReadNativeHistory(reply) => {
                        let action = if worker_control.arm_next_read.swap(false, SeqCst) {
                            worker_control.wait_gate().await
                        } else {
                            FleetGateAction::Land
                        };
                        let result = match action {
                            FleetGateAction::Land => {
                                let read = worker_control.read_checkpoint();
                                let history = worker_control.disk.history.lock().unwrap().clone();
                                if let Some(cp) = &read
                                    && let Err(reason) = cp.matches_history(&history)
                                {
                                    Err(reason)
                                } else {
                                    Ok(crate::persistence::native::NativeRead {
                                        lineage: "mock".into(),
                                        checkpoint: read,
                                    })
                                }
                            }
                            FleetGateAction::Abort => Err(S3lUnavailable::Indeterminate),
                            FleetGateAction::LandThenErrIndeterminate => {
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::LandThenErrPersistence => {
                                Err(S3lUnavailable::Persistence)
                            }
                            FleetGateAction::PublishAuthorityOnlyThenErrIndeterminate => {
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::FailWith(reason) => Err(reason),
                        };
                        let _ = reply.send(result);
                    }
                    FleetFifoOp::PersistNativeGeneration(write, reply) => {
                        worker_control.disk.log.lock().unwrap().push("k");
                        let action = if worker_control.arm_next_native_write.swap(false, SeqCst) {
                            worker_control.wait_gate().await
                        } else {
                            FleetGateAction::Land
                        };
                        let result = match action {
                            FleetGateAction::Land => worker_control.apply_native_write(write),
                            FleetGateAction::Abort => Err(S3lUnavailable::Persistence),
                            FleetGateAction::LandThenErrIndeterminate => {
                                let _ = worker_control.apply_native_write(write);
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::LandThenErrPersistence => {
                                let _ = worker_control.apply_native_write(write);
                                Err(S3lUnavailable::Persistence)
                            }
                            FleetGateAction::PublishAuthorityOnlyThenErrIndeterminate => {
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::FailWith(reason) => Err(reason),
                        };
                        let _ = reply.send(result);
                    }
                    FleetFifoOp::PersistNativeCheckpoint(write, reply) => {
                        worker_control.disk.log.lock().unwrap().push("kc");
                        let action = if worker_control.arm_next_native_write.swap(false, SeqCst) {
                            worker_control.wait_gate().await
                        } else {
                            FleetGateAction::Land
                        };
                        let result = match action {
                            FleetGateAction::Land => worker_control.apply_native_write(write),
                            FleetGateAction::Abort => Err(S3lUnavailable::Persistence),
                            FleetGateAction::LandThenErrIndeterminate => {
                                let _ = worker_control.apply_native_write(write);
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::LandThenErrPersistence => {
                                let _ = worker_control.apply_native_write(write);
                                Err(S3lUnavailable::Persistence)
                            }
                            FleetGateAction::PublishAuthorityOnlyThenErrIndeterminate => {
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::FailWith(reason) => Err(reason),
                        };
                        let _ = reply.send(result);
                    }
                    FleetFifoOp::PersistNativeRewrite(rewrite, reply) => {
                        worker_control.disk.log.lock().unwrap().push("rw");
                        let action = if worker_control.arm_next_rewrite.swap(false, SeqCst) {
                            worker_control.wait_gate().await
                        } else {
                            FleetGateAction::Land
                        };
                        let result = match action {
                            FleetGateAction::Land => worker_control.apply_rewrite(&rewrite),
                            FleetGateAction::Abort => Err(S3lUnavailable::Persistence),
                            FleetGateAction::LandThenErrIndeterminate => {
                                let _ = worker_control.apply_rewrite(&rewrite);
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::LandThenErrPersistence => {
                                let _ = worker_control.apply_rewrite(&rewrite);
                                Err(S3lUnavailable::Persistence)
                            }
                            FleetGateAction::PublishAuthorityOnlyThenErrIndeterminate => {
                                if let Some(write) = &rewrite.write {
                                    *worker_control.disk.authority.lock().unwrap() = Some(
                                        crate::persistence::native::digest(&write.authority_bytes),
                                    );
                                    *worker_control.authority_bytes.lock().unwrap() =
                                        Some(write.authority_bytes.clone());
                                }
                                Err(S3lUnavailable::Indeterminate)
                            }
                            FleetGateAction::FailWith(reason) => Err(reason),
                        };
                        let _ = reply.send(result);
                    }
                    FleetFifoOp::ReadNativeReconcile(reply) => {
                        let chat = crate::persistence::native::history_jsonl(
                            &worker_control.disk.history.lock().unwrap(),
                        )
                        .unwrap();
                        let _ = reply.send(Ok(crate::persistence::native::NativeReconcileRead {
                            authority: worker_control.authority_bytes.lock().unwrap().clone(),
                            chat: chat.into(),
                        }));
                    }
                }
            }
        });
        (
            control,
            FleetFifoPersistence {
                tx,
                disk,
            },
            worker,
        )
    }

    fn arm_read(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<FleetGateAction>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.gate_entered.lock().unwrap() = Some(entered_tx);
        *self.gate_release.lock().unwrap() = Some(release_rx);
        self.arm_next_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
        (entered_rx, release_tx)
    }

    fn arm_native_write(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<FleetGateAction>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.gate_entered.lock().unwrap() = Some(entered_tx);
        *self.gate_release.lock().unwrap() = Some(release_rx);
        self.arm_next_native_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
        (entered_rx, release_tx)
    }

    fn arm_rewrite(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<FleetGateAction>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.gate_entered.lock().unwrap() = Some(entered_tx);
        *self.gate_release.lock().unwrap() = Some(release_rx);
        self.arm_next_rewrite
            .store(true, std::sync::atomic::Ordering::SeqCst);
        (entered_rx, release_tx)
    }

    async fn wait_gate(&self) -> FleetGateAction {
        if let Some(entered) = self.gate_entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        let release = self.gate_release.lock().unwrap().take();
        match release {
            Some(rx) => rx.await.unwrap_or(FleetGateAction::Abort),
            None => FleetGateAction::Land,
        }
    }

    fn read_checkpoint(&self) -> Option<std::sync::Arc<S3lCheckpoint>> {
        let stored = self.disk.checkpoint.lock().unwrap().clone()?;
        let authority = self.disk.authority.lock().unwrap().clone();
        let mut read = (*stored).clone();
        read.authority_digest = authority.clone();
        if !read.compound_lineage {
            read.legacy_anchor = authority;
        }
        Some(std::sync::Arc::new(read))
    }

    fn apply_native_write(
        &self,
        write: crate::persistence::native::NativeWrite,
    ) -> Result<crate::persistence::native::NativeAppendAck, S3lUnavailable> {
        let mut stored = self.disk.checkpoint.lock().unwrap();
        if stored.as_ref().map_or(0, |c| c.record.generation) != write.previous_generation {
            return Err(S3lUnavailable::StaleHistory);
        }
        let ack = crate::persistence::native::NativeAppendAck::Applied {
            generation: write.checkpoint.record.generation,
            digest: crate::persistence::native::digest(&write.checkpoint.bytes),
        };
        let (authority_digest, raw_authority) = if write.checkpoint.compound_lineage {
            // Mirrors `jsonl/mod.rs:2860`: compound `native_checkpoint` writes a new authority.
            let raw = serde_json::to_vec(&serde_json::json!({
                "record_kind": "native_compound_commit",
                "lineage": write.checkpoint.record.lineage.id,
                "high_water": write.checkpoint.record.generation,
                "transaction": write.transaction,
            }))
            .unwrap();
            let digest = crate::persistence::native::digest(&raw);
            (digest, std::sync::Arc::<[u8]>::from(raw))
        } else {
            let raw = kpb_legacy_head_bytes(&write.checkpoint, &write.transaction);
            let digest = crate::persistence::native::digest(&raw);
            (digest, std::sync::Arc::<[u8]>::from(raw))
        };
        *self.disk.authority.lock().unwrap() = Some(authority_digest);
        *self.authority_bytes.lock().unwrap() = Some(raw_authority);
        *stored = Some(write.checkpoint);
        Ok(ack)
    }

    fn apply_rewrite(
        &self,
        rewrite: &crate::persistence::native::NativeHistoryRewrite,
    ) -> Result<(), S3lUnavailable> {
        let chat_bytes =
            crate::persistence::native::history_jsonl(&self.disk.history.lock().unwrap()).unwrap();
        if let Some(write) = &rewrite.write {
            if *self.disk.authority.lock().unwrap() != write.commit.previous_authority_digest {
                return Err(S3lUnavailable::StaleHistory);
            }
            if chat_bytes.len() as u64 != rewrite.before.byte_len
                || crate::persistence::native::digest(&chat_bytes) != rewrite.before.raw_digest
            {
                return Err(S3lUnavailable::StaleHistory);
            }
            self.disk.apply_rewrite(rewrite);
            *self.authority_bytes.lock().unwrap() = Some(write.authority_bytes.clone());
            Ok(())
        } else {
            // Plain rewrite mirrors `jsonl/mod.rs:2481-2517`:
            // refuse under a compound authority OR a legacy head that still describes chat;
            // allow under no authority OR a stale legacy head that no longer describes chat;
            // always enforce the `before` byte_len + raw_digest check.
            if let Some(cp) = self.disk.checkpoint.lock().unwrap().as_ref()
                && (cp.compound_lineage
                    || cp
                        .matches_history(&self.disk.history.lock().unwrap())
                        .is_ok())
            {
                return Err(S3lUnavailable::StaleHistory);
            }
            if chat_bytes.len() as u64 != rewrite.before.byte_len
                || crate::persistence::native::digest(&chat_bytes) != rewrite.before.raw_digest
            {
                return Err(S3lUnavailable::StaleHistory);
            }
            self.disk.apply_rewrite(rewrite);
            Ok(())
        }
    }
}

struct FleetFifoPersistence {
    tx: mpsc::UnboundedSender<FleetFifoOp>,
    disk: KpbDisk,
}

impl crate::ChatPersistence for FleetFifoPersistence {
    fn persist_message(&mut self, item: &ConversationItem) {
        let _ = self.tx.send(FleetFifoOp::PersistMessage(item.clone()));
    }
    fn persist_working_directory_switch_and_ack(
        &mut self,
        _: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        let (_, rx) = tokio::sync::oneshot::channel();
        rx
    }
    fn replace_history(&mut self, items: &[ConversationItem]) {
        let _ = self.tx.send(FleetFifoOp::ReplaceHistory(items.to_vec()));
    }
    fn acked_history_rewrites(&self) -> bool {
        self.disk.acked.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn persist_native_rewrite_and_ack(
        &mut self,
        rewrite: crate::persistence::native::NativeHistoryRewrite,
    ) -> tokio::sync::oneshot::Receiver<Result<(), S3lUnavailable>> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self
            .tx
            .send(FleetFifoOp::PersistNativeRewrite(rewrite, reply));
        rx
    }
    fn read_native_reconcile(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeReconcileRead, S3lUnavailable>,
    > {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(FleetFifoOp::ReadNativeReconcile(reply));
        rx
    }
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        let _ = self.tx.send(FleetFifoOp::ReplaceHistory(items.to_vec()));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(()));
        rx
    }
    fn flush(&mut self) {}
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeRead, S3lUnavailable>,
    > {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(FleetFifoOp::ReadNativeHistory(reply));
        rx
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self
            .tx
            .send(FleetFifoOp::PersistNativeGeneration(write, reply));
        rx
    }
    fn persist_native_checkpoint_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
        _pending: crate::persistence::native::NativePendingProtection,
    ) -> tokio::sync::oneshot::Receiver<
        Result<crate::persistence::native::NativeAppendAck, S3lUnavailable>,
    > {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self
            .tx
            .send(FleetFifoOp::PersistNativeCheckpoint(write, reply));
        rx
    }
}

fn fleet_fifo_spawn(
    disk: &KpbDisk,
    timeouts: crate::actor::NativeTimeouts,
) -> (
    FleetFifoControl,
    crate::handle::ChatStateHandle,
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        Vec::new(),
        test_config(),
        Default::default(),
        Box::new(persistence),
        event_tx,
        token.clone(),
        timeouts,
    );
    (control, handle, token, worker)
}

fn fleet_attempt_and_items(
    tool_id: &str,
) -> (
    xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence,
    Vec<ConversationItem>,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let call_id = format!("srvtoolu_{tool_id}");
    let raw = [
        serde_json::json!({
            "type": "server_tool_use",
            "id": call_id,
            "name": "tool_search_tool_regex",
            "input": {"query": tool_id}
        }),
        serde_json::json!({
            "type": "tool_search_tool_result",
            "tool_use_id": call_id,
            "content": {
                "type": "tool_search_tool_search_result",
                "tool_references": [
                    {"type": "tool_reference", "tool_name": "alpha__lookup"},
                    {"type": "tool_reference", "tool_name": "zeta__fetch"}
                ]
            }
        }),
    ];
    let mut attempt = NativeAttemptEvidence {
        attempt: 1,
        admitted: true,
        response_started: true,
        provider_response_id: Some(serde_json::json!(format!("msg_{tool_id}"))),
        source_stop_reason: Some("end_turn".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: raw
            .into_iter()
            .enumerate()
            .map(|(index, raw)| NativeCapturedBlock {
                wire_index: index as u32,
                arrival_ordinal: index as u64,
                raw: raw.to_string(),
                partial_json: None,
                state: NativeBlockState::ClosedFaithful,
            })
            .collect(),
        usage: std::collections::BTreeMap::from([
            ("input_tokens".into(), serde_json::json!(11)),
            ("output_tokens".into(), serde_json::json!(7)),
        ]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 100,
        failed_block: None,
        view_roles: vec![None, None],
        view_digests: Vec::new(),
    };
    let items: Vec<_> = attempt
        .blocks
        .iter()
        .map(
            |block| xai_grok_sampling_types::ConversationItem::Discovery {
                item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                    serde_json::from_str(&block.raw).unwrap(),
                )
                .unwrap(),
            },
        )
        .collect();
    attempt.view_roles = vec![Some((0, "Discovery".into())), Some((1, "Discovery".into()))];
    attempt.view_digests = items
        .iter()
        .map(|item| {
            crate::persistence::native::history_boundary(std::slice::from_ref(item))
                .unwrap()
                .digest
        })
        .collect();
    (attempt, items)
}

async fn fleet_commit_capture_turn(
    handle: &crate::handle::ChatStateHandle,
    request: &str,
    turn: u64,
    tool_id: &str,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), turn, None)
        .await
        .unwrap();
    let (attempt, items) = fleet_attempt_and_items(tool_id);
    handle
        .append_native_evidence(
            request.into(),
            lease.clone(),
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await
        .unwrap();
    for item in &items {
        handle.push_model_output(item.clone());
    }
    handle
        .append_native_evidence(request.into(), lease.clone(), NativeEvidenceEvent::End)
        .await
        .unwrap();
    handle.get_conversation().await;
    lease
}

/// Plain-authority session: a `primary_write` timeout whose write lands late on disk (gen 2)
/// previously wedged every later compaction (`CompactionInstall::NotAcked`) until restart.
/// With FIFO-barriered reload, the same actor stays closed while the write is still in flight,
/// then reloads disk gen 2 once drained, clears `unavailable`, and compacts cleanly without restart.
#[tokio::test]
async fn fleet_compaction_plain_authority_late_primary_recovers_in_same_actor() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );

    handle.push_user_message(ConversationItem::user("turn 1"));
    let lease = fleet_commit_capture_turn(&handle, "fleet-plain-1", 1, "t1").await;
    assert_eq!(kpih_stored_generation(&disk), Some(1));
    assert!(!disk.stored().compound_lineage);

    // Primary write times out while blocked on the FIFO persistence worker.
    let (entered, release) = control.arm_native_write();
    let refused = handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();

    // FIFO barrier: while the timed-out write is still blocked on the FIFO worker, reload_read
    // queues behind it and cannot return early; native stays Indeterminate.
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Indeterminate),
        "FIFO barrier must keep actor Indeterminate while the queued write is still in flight"
    );

    // The slow primary write finishes late on disk (plain gen 2).
    release.send(FleetGateAction::Land).unwrap();
    // Wait until disk reflects gen 2 before issuing the next command.
    tokio::time::timeout(Duration::from_secs(2), async {
        while kpih_stored_generation(&disk) != Some(2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!disk.stored().compound_lineage);

    // Ordinary turns continue, then compaction runs in the SAME actor without restart.
    handle.push_user_message(ConversationItem::user("turn 2 after stall"));
    let snapshot = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    let compacted = vec![ConversationItem::user("[compacted plain summary]")];
    let installed = handle.install_compaction(compacted.clone(), snapshot).await;
    assert_eq!(
        installed,
        crate::CompactionInstall::Installed,
        "plain-authority session wedged by a late-landing primary_write must recover and compact in the same actor"
    );
    assert_eq!(kpih_stored_generation(&disk), Some(3));
    assert!(disk.stored().compound_lineage);
    assert_eq!(handle.get_conversation().await.len(), compacted.len());
    let read = handle.read_native_history().await;
    assert!(
        read.is_ok(),
        "unavailable should be cleared after FIFO reload matches history: {read:?}"
    );
    assert_eq!(
        read.unwrap().checkpoint.map(|c| c.record.generation),
        Some(3)
    );

    token.cancel();
    worker.abort();
}

/// Compound-authority session: compaction #1 lands (compound gen 3), then turn 2's compound
/// `primary_write` times out and lands late (compound gen 5). Compaction #2 in the SAME actor
/// must reload gen 5 behind the FIFO barrier and succeed without restart.
#[tokio::test]
async fn fleet_compaction_compound_authority_late_primary_recovers_in_same_actor() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );

    // Turn 1 capture + primary commit cleanly (plain gen 1 -> gen 2).
    handle.push_user_message(ConversationItem::user("compound turn 1"));
    let lease1 = fleet_commit_capture_turn(&handle, "fleet-compound-1", 1, "c1").await;
    handle
        .resolve_native_primary(lease1, NativePrimaryDecision::Committed)
        .await
        .unwrap();
    assert_eq!(kpih_stored_generation(&disk), Some(2));

    // Compaction #1 establishes compound lineage (compound rewrite gen 3).
    let snap1 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compacted #1]")], snap1)
            .await,
        crate::CompactionInstall::Installed
    );
    assert_eq!(kpih_stored_generation(&disk), Some(3));
    assert!(disk.stored().compound_lineage);

    // Turn 2 capture commits cleanly (compound gen 4).
    handle.push_user_message(ConversationItem::user("compound turn 2"));
    let lease2 = fleet_commit_capture_turn(&handle, "fleet-compound-2", 2, "c2").await;
    assert_eq!(kpih_stored_generation(&disk), Some(4));
    assert!(disk.stored().compound_lineage);

    // Turn 2 primary write times out and lands late as compound gen 5.
    let (entered, release) = control.arm_native_write();
    let refused = handle
        .resolve_native_primary(lease2, NativePrimaryDecision::Committed)
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();
    release.send(FleetGateAction::Land).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while kpih_stored_generation(&disk) != Some(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(disk.stored().compound_lineage);

    // Compaction #2 in the SAME actor recovers and advances disk to compound gen 6.
    handle.push_user_message(ConversationItem::user("compound turn 3"));
    let snap2 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    let installed = handle
        .install_compaction(vec![ConversationItem::user("[compacted #2]")], snap2)
        .await;
    assert_eq!(
        installed,
        crate::CompactionInstall::Installed,
        "compound-authority session wedged by a late-landing primary_write must recover and compact in the same actor"
    );
    assert_eq!(kpih_stored_generation(&disk), Some(6));
    let read = handle.read_native_history().await;
    assert!(read.is_ok(), "unavailable should clear after reload: {read:?}");
    assert_eq!(
        read.unwrap().checkpoint.map(|c| c.record.generation),
        Some(6)
    );

    token.cancel();
    worker.abort();
}

/// Control: when a timed-out `primary_write` never lands on disk, disk stays at gen 1 matching
/// memory. Compaction commits cleanly AND after the FIFO reload clears `unavailable`, native reads
/// work again in the same actor.
#[tokio::test]
async fn fleet_compaction_primary_timeout_never_landed_control_and_recovers() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );

    handle.push_user_message(ConversationItem::user("control turn 1"));
    let lease = fleet_commit_capture_turn(&handle, "fleet-ctrl-1", 1, "ctrl").await;
    assert_eq!(kpih_stored_generation(&disk), Some(1));

    let (entered, release) = control.arm_native_write();
    let refused = handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();
    // Queued write drains without landing on disk.
    release.send(FleetGateAction::Abort).unwrap();

    let snapshot = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[control compacted]")], snapshot)
            .await,
        crate::CompactionInstall::Installed
    );
    // C4 rejects the dead lease's still-Pending primary (gen 1 -> gen 2) before compaction (gen 3).
    assert_eq!(kpih_stored_generation(&disk), Some(3));
    let read = handle.read_native_history().await;
    assert!(
        read.is_ok(),
        "after non-landing write drains and disk matches conversation, unavailable must clear: {read:?}"
    );
    assert_eq!(
        read.unwrap().checkpoint.map(|c| c.record.generation),
        Some(3)
    );

    token.cancel();
    worker.abort();
}

/// Late-landing `capture_write` timeout: once the queued capture write drains on the FIFO
/// persistence channel and matches conversation, the same actor reloads it, clears `unavailable`,
/// and compacts cleanly without restart.
#[tokio::test]
async fn fleet_compaction_late_capture_write_recovers_in_same_actor() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            capture_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );

    handle.push_user_message(ConversationItem::user("capture stall turn 1"));
    let lease = handle
        .begin_native_primary_capture("mock".into(), "fleet-cap-1".into(), 1, None)
        .await
        .unwrap();
    let (attempt, items) = fleet_attempt_and_items("cap1");

    let (entered, release) = control.arm_native_write();
    let refused = handle
        .append_native_evidence(
            "fleet-cap-1".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();
    release.send(FleetGateAction::Land).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while kpih_stored_generation(&disk) != Some(1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    for item in &items {
        handle.push_model_output(item.clone());
    }
    let snapshot = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    let read = handle.read_native_history().await;
    assert!(
        read.is_ok(),
        "late-landing capture_write must reload and clear unavailable once drained: {read:?}"
    );
    // C4 rejects the dead lease's Pending primary from gen 1 -> gen 2 on reload.
    let reloaded = read.unwrap().checkpoint.unwrap();
    assert_eq!(reloaded.record.generation, 2);
    assert!(reloaded.pending_primary_keys().is_empty());
    let installed = handle
        .install_compaction(vec![ConversationItem::user("[compacted after capture]")], snapshot)
        .await;
    assert_eq!(
        installed,
        crate::CompactionInstall::Installed,
        "compaction must succeed after late-landing capture_write reloads"
    );
    assert_eq!(kpih_stored_generation(&disk), Some(3));

    token.cancel();
    worker.abort();
}

/// Compaction rewrite timeout (formal C3):
/// (a) If the timed-out rewrite never lands, the disk still matches memory's conversation, so
///     after the FIFO barrier drains, the actor recovers and clears `unavailable`.
/// (b) If the timed-out rewrite lands late, the actor adopts the landed rewrite (installing the
///     compacted image plus any post-timeout tail, advancing memory's checkpoint, and clearing
///     `unavailable`) so a later compaction in the same actor succeeds without restart.
#[tokio::test]
async fn fleet_compaction_rewrite_timeout_never_landed_recovers_and_landed_adopts() {
    use crate::persistence::native::NativePrimaryDecision;

    // (a) Rewrite times out and never lands -> disk still matches conversation -> recovers.
    {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("rewrite abort turn 1"));
        let lease = fleet_commit_capture_turn(&handle, "fleet-rw-abort", 1, "rwa").await;
        handle
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await
            .unwrap();
        assert_eq!(kpih_stored_generation(&disk), Some(2));

        let (entered, release) = control.arm_rewrite();
        let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        let install_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(vec![ConversationItem::user("[compacted abort]")], snap)
                    .await
            }
        });
        entered.await.unwrap();
        // Wait for settle_native_rewrite's 5s write + 5s reconcile timeout to expire and fail closed.
        let outcome = install_task.await.unwrap();
        assert_ne!(outcome, crate::CompactionInstall::Installed);

        // Drain the timed-out rewrite without landing it on disk.
        release.send(FleetGateAction::Abort).unwrap();

        let read = handle.read_native_history().await;
        assert!(
            read.is_ok(),
            "non-landing rewrite timeout must reload and clear unavailable: {read:?}"
        );
        let snap2 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        assert_eq!(
            handle
                .install_compaction(vec![ConversationItem::user("[compacted retry]")], snap2)
                .await,
            crate::CompactionInstall::Installed
        );
        assert_eq!(kpih_stored_generation(&disk), Some(3));
        token.cancel();
        worker.abort();
    }

    // (b) Rewrite times out and lands late -> C3 adopts the landed rewrite (+ tail) and a later
    //     compaction in the same actor succeeds without restart.
    {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("rewrite land turn 1"));
        let lease = fleet_commit_capture_turn(&handle, "fleet-rw-land", 1, "rwl").await;
        handle
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await
            .unwrap();
        assert_eq!(kpih_stored_generation(&disk), Some(2));

        let (entered, release) = control.arm_rewrite();
        let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        let install_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(vec![ConversationItem::user("[compacted landed]")], snap)
                    .await
            }
        });
        entered.await.unwrap();
        let outcome = install_task.await.unwrap();
        assert_ne!(outcome, crate::CompactionInstall::Installed);

        // The rewrite lands late on disk (compacted gen 3), while memory still has the uncompacted items.
        release.send(FleetGateAction::Land).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while kpih_stored_generation(&disk) != Some(3) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // A turn message appended before reload must be preserved as tail on top of the adopted image.
        handle.push_user_message(ConversationItem::user("after late rewrite"));
        let conv = handle.get_conversation().await;
        assert_eq!(
            conv.len(),
            2,
            "C3 adoption must install the landed compacted image plus the post-timeout tail: {conv:?}"
        );

        let read = handle.read_native_history().await;
        assert!(
            read.is_ok(),
            "C3 adoption must clear unavailable after adopting the landed rewrite: {read:?}"
        );
        assert_eq!(
            read.unwrap().checkpoint.map(|c| c.record.generation),
            Some(3)
        );

        // A later compaction in the SAME actor succeeds and advances disk to gen 4.
        let snap2 = crate::CompactionSnapshot::of(&conv);
        assert_eq!(
            handle
                .install_compaction(vec![ConversationItem::user("[compacted again]")], snap2)
                .await,
            crate::CompactionInstall::Installed,
            "a later compaction in the same actor must succeed after C3 adoption"
        );
        assert_eq!(kpih_stored_generation(&disk), Some(4));
        token.cancel();
        worker.abort();
    }
}

/// Formal C5: when the re-read disk does NOT match memory's conversation and is NOT memory's
/// own timed-out rewrite (e.g. a foreign divergence), the actor must stay failed closed.
#[tokio::test]
async fn fleet_compaction_foreign_disk_mismatch_stays_failed_closed() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    handle.push_user_message(ConversationItem::user("mismatch turn 1"));
    let lease = fleet_commit_capture_turn(&handle, "fleet-mm-1", 1, "mm1").await;

    let (entered, release) = control.arm_native_write();
    let refused = handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();
    release.send(FleetGateAction::Land).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while kpih_stored_generation(&disk) != Some(2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Simulate a foreign compound rewrite landing on disk (not our timed-out rewrite),
    // so disk's history boundary no longer matches memory's conversation.
    let current = control.read_checkpoint().unwrap();
    let before_items = disk.history.lock().unwrap().clone();
    let foreign_after = vec![ConversationItem::user("[foreign compacted]")];
    let foreign_write = current
        .prepare_rewrite(&before_items, &foreign_after)
        .unwrap();
    let foreign_rewrite = crate::persistence::native::NativeHistoryRewrite::new(
        &before_items,
        &foreign_after,
        Some(foreign_write),
    )
    .unwrap();
    disk.apply_rewrite(&foreign_rewrite);
    assert_eq!(kpih_stored_generation(&disk), Some(3));

    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Indeterminate),
        "C5: foreign disk mismatch must stay failed closed"
    );
    assert_eq!(
        handle
            .begin_native_primary_capture("mock".into(), "fleet-mm-2".into(), 2, None)
            .await
            .err(),
        Some(NativeUnavailable::Indeterminate),
        "C5: captures must remain closed on foreign disk mismatch"
    );
    token.cancel();
    worker.abort();
}

/// Formal C4: a late-landing `capture_write` whose Discovery group is still live pending
/// (no `End` event, non-terminal stop_reason) leaves an orphan Pending primary owned by a dead
/// (unavailable) lease. Reload must reject that orphan Pending primary so compaction does not
/// refuse `Incomplete` at `prepare_rewrite_from`.
#[tokio::test]
async fn fleet_compaction_late_capture_live_pending_discovery_rejected_on_reload() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            capture_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );

    handle.push_user_message(ConversationItem::user("live pending discovery turn"));
    let lease = handle
        .begin_native_primary_capture("mock".into(), "fleet-c4-1".into(), 1, None)
        .await
        .unwrap();
    let (mut attempt, items) = fleet_attempt_and_items("c4");
    // Make the Discovery group genuinely live pending (`tool_use` / non-terminal, never Ended).
    attempt.source_stop_reason = Some("tool_use".into());

    let (entered, release) = control.arm_native_write();
    let refused = handle
        .append_native_evidence(
            "fleet-c4-1".into(),
            lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();
    release.send(FleetGateAction::Land).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while kpih_stored_generation(&disk) != Some(1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    for item in &items {
        handle.push_model_output(item.clone());
    }
    let conv = handle.get_conversation().await;
    // Reload + C4 orphan reject should resolve the dead lease's Pending primary (gen 1 -> gen 2).
    let read = handle.read_native_history().await;
    assert!(read.is_ok(), "C4 reload must recover: {read:?}");
    let cp = read.unwrap().checkpoint.unwrap();
    assert!(
        cp.pending_primary_keys().is_empty(),
        "C4 must reject orphan Pending primary owned by a dead lease, left: {:?}",
        cp.pending_primary_keys()
    );

    // Compaction dropping the Discovery items now succeeds instead of failing Incomplete (:613).
    let snap = crate::CompactionSnapshot::of(&conv);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compacted after c4]")], snap)
            .await,
        crate::CompactionInstall::Installed,
        "C4: compaction must succeed once orphan live pending Discovery primary is rejected"
    );

    token.cancel();
    worker.abort();
}

/// Formal C2 (`errPub`): storage publishes `authority.json` (gen 2) and then fails writing the
/// `current.json` mirror, returning `Err(NativeUnavailable::Indeterminate)` immediately without
/// any timeout. The same actor must still reload gen 2, clear `unavailable`, and compact cleanly.
#[tokio::test]
async fn fleet_compaction_post_publish_indeterminate_error_without_timeout_recovers() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts::PRODUCTION,
    );
    handle.push_user_message(ConversationItem::user("c2 errPub turn 1"));
    let lease = fleet_commit_capture_turn(&handle, "fleet-c2-1", 1, "c2").await;
    assert_eq!(kpih_stored_generation(&disk), Some(1));

    // Publish gen 2 on disk and return Err(Indeterminate) immediately (no timeout!).
    let (entered, release) = control.arm_native_write();
    let resolve_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .resolve_native_primary(lease, NativePrimaryDecision::Committed)
                .await
        }
    });
    entered.await.unwrap();
    release
        .send(FleetGateAction::LandThenErrIndeterminate)
        .unwrap();
    assert_eq!(
        resolve_task.await.unwrap().err(),
        Some(NativeUnavailable::Indeterminate)
    );
    assert_eq!(kpih_stored_generation(&disk), Some(2));

    let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compacted after c2]")], snap)
            .await,
        crate::CompactionInstall::Installed,
        "C2: post-publish Indeterminate without timeout must reload and compact in the same actor"
    );
    assert_eq!(kpih_stored_generation(&disk), Some(3));
    assert!(handle.read_native_history().await.is_ok());

    token.cancel();
    worker.abort();
}

// =========================================================================
// Round 2 Audit Repro Tests (Findings 1–7)
// =========================================================================

fn fleet_fifo_spawn_with_history(
    history: Vec<ConversationItem>,
    disk: &KpbDisk,
    timeouts: crate::actor::NativeTimeouts,
) -> (
    FleetFifoControl,
    crate::handle::ChatStateHandle,
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        history,
        test_config(),
        Default::default(),
        Box::new(persistence),
        event_tx,
        token.clone(),
        timeouts,
    );
    (control, handle, token, worker)
}

/// Finding 1 (high): a compaction rewrite timeout under an earlier known-bad `unavailable` state
/// (e.g. `Capacity` or `Fidelity`) must NEVER overwrite the known-bad latch with `Indeterminate`
/// or allow the subsequent FIFO reload to clear `unavailable` back to `None`.
#[tokio::test]
async fn fleet_r2_known_bad_not_overwritten_by_rewrite_timeout() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    handle.push_user_message(ConversationItem::user("kb turn 1"));
    let lease1 = fleet_commit_capture_turn(&handle, "fleet-r2-kb-1", 1, "kb1").await;
    handle
        .resolve_native_primary(lease1, NativePrimaryDecision::Committed)
        .await
        .unwrap();
    assert_eq!(kpih_stored_generation(&disk), Some(2));

    // Trip a known-bad state (`Capacity`) on a second turn's capture write refusal.
    let lease2 = handle
        .begin_native_primary_capture("mock".into(), "fleet-r2-kb-2".into(), 2, None)
        .await
        .unwrap();
    let (attempt2, _items2) = fleet_attempt_and_items("kb2");
    let (entered_cap, release_cap) = control.arm_native_write();
    let cap_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .append_native_evidence(
                    "fleet-r2-kb-2".into(),
                    lease2,
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt2)),
                )
                .await
        }
    });
    entered_cap.await.unwrap();
    release_cap
        .send(FleetGateAction::FailWith(NativeUnavailable::Capacity))
        .unwrap();
    assert_eq!(cap_task.await.unwrap().err(), Some(NativeUnavailable::Capacity));
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Capacity),
        "precondition: actor is in known-bad Capacity state"
    );

    // Now run a compaction rewrite whose persistence times out (unknown outcome) and never lands.
    let (entered_rw, release_rw) = control.arm_rewrite();
    let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    let rw_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .install_compaction(vec![ConversationItem::user("[compacted under kb]")], snap)
                .await
        }
    });
    entered_rw.await.unwrap();
    let outcome = rw_task.await.unwrap();
    assert_ne!(outcome, crate::CompactionInstall::Installed);
    release_rw.send(FleetGateAction::Abort).unwrap();

    // Next command triggers the FIFO reload: disk matches memory, so reload must finish (allowing
    // later compactions) WITHOUT overwriting or clearing the known-bad `Capacity` latch.
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Capacity),
        "Finding 1: rewrite timeout must never overwrite or clear an earlier known-bad Capacity latch"
    );
    let snap2 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compacted retry under kb]")], snap2)
            .await,
        crate::CompactionInstall::Installed,
        "compaction must still succeed once reload verifies disk under known-bad Capacity"
    );
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Capacity),
        "known-bad Capacity must remain closed after compaction"
    );
    token.cancel();
    worker.abort();
}

/// Finding 1 (high): a lease issued BEFORE a known-bad state must NOT bypass `unavailable` in
/// `append_native_evidence`, must NOT write to storage under known-bad, and must NOT overwrite
/// the known-bad latch with `Indeterminate` on timeout.
#[tokio::test]
async fn fleet_r2_pre_issued_lease_cannot_bypass_known_bad_or_overwrite_on_timeout() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Build an actor directly with a pre-issued lease AND a known-bad `Fidelity` latch.
    let disk2 = KpbDisk::default();
    let (control2, persistence2, worker2) = FleetFifoControl::new(disk2.clone());
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(Vec::new(), test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(persistence2),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts {
            capture_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.bootstrap_native_history().await;
    let pre_lease = actor
        .begin_native_capture(
            "mock".into(),
            "fleet-r2-pre-kb".into(),
            1,
            None,
            crate::persistence::native::NativePrimaryPublication::Deferred,
        )
        .unwrap();
    // Simulate actor latching known-bad `Fidelity` while `pre_lease` was already issued.
    actor.state.native.unavailable = Some(NativeUnavailable::Fidelity);

    let writes_before = disk2.log.lock().unwrap().len();
    let (entered, release) = control2.arm_native_write();
    let (attempt, _items) = fleet_attempt_and_items("prekb");
    let res = actor
        .append_native_evidence(
            "fleet-r2-pre-kb".into(),
            pre_lease,
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await;
    assert_eq!(
        res.err(),
        Some(NativeUnavailable::Fidelity),
        "Finding 1: pre-issued lease must be refused with the active known-bad reason"
    );
    assert_eq!(
        actor.state.native.unavailable,
        Some(NativeUnavailable::Fidelity),
        "Finding 1: pre-issued lease must never overwrite known-bad Fidelity with Indeterminate"
    );
    assert!(
        !actor.state.native.reload_after_reject,
        "Finding 1: refused pre-issued lease must not set reload_after_reject"
    );
    assert_eq!(
        disk2.log.lock().unwrap().len(),
        writes_before,
        "Finding 1: pre-issued lease must not perform a storage write under known-bad"
    );
    drop(entered);
    drop(release);
    worker2.abort();
}

/// Finding 2 (medium): the shell marks a lease unavailable after its 6 s ack timeout while the
/// actor's 30 s capture write still succeeds and sets `owner.primary_pending`. A later reload
/// clearing `unavailable` must NOT reject that live actor-owned Pending primary as an orphan.
#[tokio::test]
async fn fleet_r2_shell_6s_timeout_live_pending_primary_not_rejected_as_orphan() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            capture_write: Duration::from_secs(5),
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    handle.push_user_message(ConversationItem::user("shell 6s timeout turn 1"));
    let lease1 = handle
        .begin_native_primary_capture("mock".into(), "fleet-r2-6s-1".into(), 1, None)
        .await
        .unwrap();
    let (attempt1, items1) = fleet_attempt_and_items("s6s");
    // Gate capture write so we can simulate the shell's 6 s timeout marking `lease1` unavailable
    // BEFORE the actor finishes installing `owner.primary_pending` (just like sampling_events.rs:541).
    let (entered_cap, release_cap) = control.arm_native_write();
    let cap_task = tokio::spawn({
        let handle = handle.clone();
        let lease1 = lease1.clone();
        async move {
            handle
                .append_native_evidence(
                    "fleet-r2-6s-1".into(),
                    lease1,
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1)),
                )
                .await
        }
    });
    entered_cap.await.unwrap();
    // Shell 6 s ack wait expires -> marks lease unavailable!
    lease1.unavailable(NativeUnavailable::Indeterminate);
    // Actor's 30 s capture write still succeeds and installs `owner.primary_pending`!
    release_cap.send(FleetGateAction::Land).unwrap();
    assert!(cap_task.await.unwrap().is_ok());
    for item in &items1 {
        handle.push_model_output(item.clone());
    }
    assert_eq!(kpih_stored_generation(&disk), Some(1));
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);

    // Now trigger a separate unknown-outcome failure (e.g. a rewrite timeout that aborts) so that
    // the FIFO reload clears `unavailable` and runs the C4 orphan filter while `lease1` is STILL
    // live-owned in the actor with `primary_pending == Some(...)`!
    let (entered_rw, release_rw) = control.arm_rewrite();
    let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    let rw_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .install_compaction(vec![ConversationItem::user("[temp rw]")], snap)
                .await
        }
    });
    entered_rw.await.unwrap();
    let outcome = rw_task.await.unwrap();
    assert_ne!(outcome, crate::CompactionInstall::Installed);
    release_rw.send(FleetGateAction::Abort).unwrap();

    // Trigger FIFO reload (clears `unavailable` and runs C4 orphan filter).
    let read = handle.read_native_history().await;
    assert!(read.is_ok(), "reload must recover: {read:?}");
    assert_eq!(
        n17p_resolutions(&disk),
        vec!["Pending".to_string()],
        "Finding 2: C4 must NOT reject a live actor-owned Pending primary just because shell marked lease unavailable"
    );

    // The live turn now commits its primary and must SUCCEED!
    let resolved = handle
        .resolve_native_primary(lease1, NativePrimaryDecision::Committed)
        .await;
    assert!(
        resolved.is_ok(),
        "Finding 2: live Pending primary must still commit after reload: {resolved:?}"
    );
    assert_eq!(n17p_resolutions(&disk), vec!["Committed".to_string()]);
    token.cancel();
    worker.abort();
}

/// Finding 2 (medium): when `resolve_native_primary` fails (timeout/error) and never lands,
/// its failure arms must clear `owner.primary_pending` so the subsequent FIFO reload rejects the
/// unresolved `Pending` primary as an orphan (even without checking `lease.is_unavailable()`).
#[tokio::test]
async fn fleet_r2_resolve_primary_timeout_never_landed_clears_primary_pending_and_rejects_orphan() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    handle.push_user_message(ConversationItem::user("resolve abort turn 1"));
    let lease = fleet_commit_capture_turn(&handle, "fleet-r2-res-abort", 1, "rab").await;
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);

    let (entered, release) = control.arm_native_write();
    let err = handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await
        .err();
    assert_eq!(err, Some(NativeUnavailable::Indeterminate));
    entered.await.unwrap();
    release.send(FleetGateAction::Abort).unwrap();

    // Next command reloads behind FIFO barrier: because resolve failed and cleared
    // `owner.primary_pending`, C4 must reject the orphaned `Pending` record on disk!
    let read = handle.read_native_history().await;
    assert!(read.is_ok(), "reload must recover: {read:?}");
    assert_eq!(
        n17p_resolutions(&disk),
        vec!["Rejected".to_string()],
        "Finding 2: unresolved Pending primary after failed resolve must be rejected as orphan on reload"
    );
    token.cancel();
    worker.abort();
}

/// Finding 3 (Gap A, high):
/// (a) While `reload_after_reject` is set, `resolve_native_primary` and `append_native_evidence`
///     must refuse transiently (`Err(Indeterminate)`) without writing to storage or latching a
///     known-bad error (`StaleHistory`).
/// (b) Even if BOTH `reload_after_reject == true` and a known-bad `unavailable` hold simultaneously,
///     the reload MUST still run to sync disk into memory (clearing `reload_after_reject` without
///     clearing `unavailable`) so compaction commits instead of returning `NotAcked(ReloadPending)`
///     forever.
#[tokio::test]
async fn fleet_r2_gap_a_orphan_reject_timeout_plus_known_bad_does_not_wedge_compaction() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // (a) Direct actor: `reload_after_reject == true` must guard `resolve_native_primary` and
    //     `append_native_evidence` from writing and latching StaleHistory.
    let disk = KpbDisk::default();
    let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(Vec::new(), test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(persistence),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts {
            primary_write: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.bootstrap_native_history().await;
    actor.push_message(ConversationItem::user("gap a turn 1"));
    let lease = actor
        .begin_native_capture(
            "mock".into(),
            "fleet-r2-gapa-1".into(),
            1,
            None,
            crate::persistence::native::NativePrimaryPublication::Deferred,
        )
        .unwrap();
    let (attempt, items) = fleet_attempt_and_items("gapa1");
    actor
        .append_native_evidence(
            "fleet-r2-gapa-1".into(),
            lease.clone(),
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
        )
        .await
        .unwrap();
    for item in &items {
        actor.push_model_output(item.clone());
    }
    // Simulate an orphan-reject timeout setting `reload_after_reject = true` with `unavailable = None`.
    actor.state.native.reload_after_reject = true;
    let writes_before = disk.log.lock().unwrap().len();
    // `resolve_native_primary` must refuse transiently WITHOUT writing or setting `unavailable`!
    let res = actor
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await;
    assert_eq!(
        res.err(),
        Some(NativeUnavailable::Indeterminate),
        "Gap A: resolve_native_primary must refuse Indeterminate while reload is pending"
    );
    assert_eq!(
        actor.state.native.unavailable, None,
        "Gap A: resolve_native_primary guard must not latch a known-bad unavailable"
    );
    assert_eq!(
        disk.log.lock().unwrap().len(),
        writes_before,
        "Gap A: resolve_native_primary must not write while reload is pending"
    );

    // (b) Even if both `reload_after_reject == true` and a known-bad `StaleHistory` somehow hold
    //     together, reload MUST run (syncing disk without clearing `StaleHistory`) so compaction
    //     commits instead of returning `NotAcked(ReloadPending)` forever.
    actor.state.native.unavailable = Some(NativeUnavailable::StaleHistory);
    actor.state.native.reload_after_reject = true;
    // Wait for prior `PersistMessage` ops in worker queue to drain so disk matches memory.
    tokio::time::sleep(Duration::from_millis(20)).await;
    actor.reload_after_reject_timeout().await;
    assert!(
        !actor.state.native.reload_after_reject,
        "Gap A: reload must run and clear reload_after_reject even under known-bad StaleHistory"
    );
    assert_eq!(
        actor.state.native.unavailable,
        Some(NativeUnavailable::StaleHistory),
        "Gap A / C6: reload under known-bad StaleHistory must NOT clear unavailable"
    );
    actor.replace_conversation(vec![ConversationItem::user("[compacted gap a]")], true);
    let settled = actor.settle_native_rewrite_detailed().await;
    assert!(
        settled.is_ok(),
        "Gap A: compaction must commit instead of wedging on ReloadPending: {settled:?}"
    );
    drop(control);
    worker.abort();
}

/// Finding 4 (Gap B, high): plain rewrite (no native checkpoint on disk) that times out and lands
/// late must be adopted via `read_native_reconcile()`, NOT silently skipped by `direct_match`
/// (`is_none_or`). Leaving memory on the old history while disk holds the compacted chat wedges
/// every subsequent plain compaction on the `before` digest check.
#[tokio::test]
async fn fleet_r2_gap_b_plain_rewrite_no_checkpoint_timeout_landed_adopts_and_next_compaction_succeeds() {
    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    // No native capture -> no checkpoint on disk -> plain rewrite route (`write: None`).
    handle.push_user_message(ConversationItem::user("plain msg 1"));
    handle.push_user_message(ConversationItem::user("plain msg 2"));
    handle.push_user_message(ConversationItem::user("plain msg 3"));
    let initial = handle.get_conversation().await;
    assert_eq!(initial.len(), 3);
    assert_eq!(kpih_stored_generation(&disk), None);

    let (entered, release) = control.arm_rewrite();
    let snap = crate::CompactionSnapshot::of(&initial);
    let rw_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .install_compaction(vec![ConversationItem::user("[plain compacted 1]")], snap)
                .await
        }
    });
    entered.await.unwrap();
    let outcome = rw_task.await.unwrap();
    assert_ne!(outcome, crate::CompactionInstall::Installed);

    // Late landing on disk: chat_history.jsonl now holds `[plain compacted 1]` (len 1).
    release.send(FleetGateAction::Land).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while disk.history.lock().unwrap().len() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Push a post-timeout tail message and read conversation: reload must adopt the landed plain
    // rewrite (`[plain compacted 1]`) + tail (`plain tail`), NOT keep the 3 old messages!
    handle.push_user_message(ConversationItem::user("plain tail"));
    let conv = handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        2,
        "Gap B: reload must adopt landed plain rewrite + tail instead of keeping old 3-item history: {conv:?}"
    );
    assert!(
        handle.read_native_history().await.is_ok(),
        "Gap B: unavailable must clear after adopting landed plain rewrite with no authority"
    );

    // Next plain compaction MUST succeed (previously failed `before` check with StaleHistory forever).
    let snap2 = crate::CompactionSnapshot::of(&conv);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[plain compacted 2]")], snap2)
            .await,
        crate::CompactionInstall::Installed,
        "Gap B: subsequent plain compaction must succeed after adopting late plain rewrite"
    );
    token.cancel();
    worker.abort();
}

/// Finding 4 (Gap B, high): plain rewrite over a stale non-compound legacy head on disk
/// (`authority.json` exists, non-compound, does not describe chat).
/// - Leg (a) landed: adopts via `read_native_reconcile()` without failing on `read_native_history()`,
///   keeps native closed (`StaleHistory`), and next plain compaction succeeds.
/// - Leg (b) not landed: confirms `before` on disk, clears `reload_after_reject` while keeping
///   native closed (`StaleHistory`), and next plain compaction succeeds.
#[tokio::test]
async fn fleet_r2_gap_b_plain_rewrite_stale_legacy_head_landed_and_not_landed() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    for landed in [true, false] {
        let (base, _cp_items, _) = kpb_completed();
        assert!(!base.compound_lineage);
        let disk = KpbDisk::with(&base);
        // Diverge chat_history.jsonl from the non-compound legacy head so the head is stale.
        let stale_chat = vec![
            ConversationItem::user("diverged msg 1"),
            ConversationItem::user("diverged msg 2"),
        ];
        *disk.history.lock().unwrap() = stale_chat.clone();

        let (control, handle, token, worker) = fleet_fifo_spawn_with_history(
            stale_chat.clone(),
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        // Bootstrap sees stale legacy head -> known-bad StaleHistory -> plain rewrite route.
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::StaleHistory),
            "precondition (landed={landed}): stale legacy head fails bootstrap as StaleHistory"
        );

        let (entered, release) = control.arm_rewrite();
        let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        let rw_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(
                        vec![ConversationItem::user("[stale-head compacted 1]")],
                        snap,
                    )
                    .await
            }
        });
        entered.await.unwrap();
        let outcome = rw_task.await.unwrap();
        assert_ne!(outcome, crate::CompactionInstall::Installed);

        release
            .send(if landed {
                FleetGateAction::Land
            } else {
                FleetGateAction::Abort
            })
            .unwrap();
        if landed {
            tokio::time::timeout(Duration::from_secs(2), async {
                while disk.history.lock().unwrap().len() != 1 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        let conv = handle.get_conversation().await;
        if landed {
            assert_eq!(
                conv.len(),
                1,
                "Gap B stale-head (landed=true): must adopt landed plain rewrite"
            );
        } else {
            assert_eq!(
                conv.len(),
                2,
                "Gap B stale-head (landed=false): must preserve uncompacted history"
            );
        }
        // Native must stay closed (`StaleHistory`) in BOTH legs!
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::StaleHistory),
            "Gap B stale-head (landed={landed}): stale legacy head must keep native closed"
        );
        // And subsequent plain compaction MUST commit cleanly in BOTH legs!
        let snap2 = crate::CompactionSnapshot::of(&conv);
        assert_eq!(
            handle
                .install_compaction(
                    vec![ConversationItem::user("[stale-head compacted 2]")],
                    snap2,
                )
                .await,
            crate::CompactionInstall::Installed,
            "Gap B stale-head (landed={landed}): next plain compaction must succeed"
        );
        token.cancel();
        worker.abort();
    }
}

/// Finding 4 (Gap B, high): plain rewrite whose `image_bytes` is a strict prefix of `before`
/// (e.g. pruning trailing item `[m1, m2]` -> `[m1]`) that times out and does NOT land must NOT
/// be falsely adopted just because `read.chat` begins with `image_bytes`.
#[tokio::test]
async fn fleet_r2_gap_b_plain_rewrite_prefix_of_before_does_not_falsely_adopt() {
    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    let m1 = ConversationItem::user("prefix item 1");
    let m2 = ConversationItem::user("prefix item 2");
    handle.push_user_message(m1.clone());
    handle.push_user_message(m2.clone());
    let initial = handle.get_conversation().await;
    assert_eq!(initial.len(), 2);

    // Compact `[m1, m2]` -> `[m1]` (strict prefix of `before`), time out, and ABORT (never land).
    let (entered, release) = control.arm_rewrite();
    let snap = crate::CompactionSnapshot::of(&initial);
    let rw_task = tokio::spawn({
        let handle = handle.clone();
        let m1_clone = m1.clone();
        async move { handle.install_compaction(vec![m1_clone], snap).await }
    });
    entered.await.unwrap();
    let outcome = rw_task.await.unwrap();
    assert_ne!(outcome, crate::CompactionInstall::Installed);
    release.send(FleetGateAction::Abort).unwrap();

    // Reload must recognize `before` on disk (2 items) and NOT falsely adopt the 1-item prefix!
    let conv = handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        2,
        "Gap B prefix-of-before: non-landed strict-prefix plain rewrite must NOT be falsely adopted: {conv:?}"
    );
    assert!(handle.read_native_history().await.is_ok());
    let snap2 = crate::CompactionSnapshot::of(&conv);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compacted after prefix]")], snap2)
            .await,
        crate::CompactionInstall::Installed
    );
    token.cancel();
    worker.abort();
}

async fn fleet_commit_live_pending_client_turn(
    handle: &crate::handle::ChatStateHandle,
    request: &str,
    turn: u64,
) {
    let attempt = s3l_attempt(
        S3lProfile::Observed,
        1,
        "tool_use",
        vec![
            s3l_json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}}),
            s3l_json!({"type":"tool_use","id":"c1","name":"alpha__lookup","input":{}}),
        ],
    );
    let items = s3l_output_items(&attempt);
    let lease = handle
        .begin_native_primary_capture("mock".into(), request.into(), turn, None)
        .await
        .unwrap();
    handle
        .append_native_evidence(
            request.into(),
            lease.clone(),
            xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(
                attempt,
            ),
        )
        .await
        .unwrap();
    for item in &items {
        handle.push_model_output(item.clone());
    }
    handle
        .append_native_evidence(
            request.into(),
            lease.clone(),
            xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::End,
        )
        .await
        .unwrap();
    handle
        .resolve_native_primary(
            lease,
            crate::persistence::native::NativePrimaryDecision::Committed,
        )
        .await
        .unwrap();
}

/// Finding 5a (Consult C2): optimistic `write_native_cancel` + `settle_native_cancel_ack` failure
/// (active on Inactive rows, `NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE == true`) must set
/// reload and recover cleanly whether the cancel write never landed (disk gen N < optimistic gen N+1)
/// or landed late (disk gen N+1 with `legacy_anchor` restored).
#[tokio::test]
async fn fleet_r2_c2_optimistic_cancel_ack_failure_reloads_and_recovers() {
    for landed in [false, true] {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                cancel_settle: KPIH_SHORT_LIMIT,
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        fleet_commit_live_pending_client_turn(&handle, "fleet-r2-cancel-1", 1).await;
        let base_gen = kpih_stored_generation(&disk).unwrap();
        assert_eq!(base_gen, 2);
        assert!(
            handle.read_native_history().await.is_ok(),
            "precondition (landed={landed}): healthy after live-pending turn"
        );

        // Arm the next native write (the optimistic cancel triggered by pushing a user message over
        // the dangling tool call `c1`).
        let (entered, release) = control.arm_native_write();
        handle.push_user_message(ConversationItem::user("new user message cancelling c1"));
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .expect("cancel write must reach gate")
            .unwrap();
        // Next command forces `settle_native_cancel_ack()` in prelude; `cancel_settle` expires.
        let read_during_stall = handle.read_native_history().await;
        assert!(
            read_during_stall.is_err(),
            "precondition (landed={landed}): cancel_ack timeout fails closed while write is in flight"
        );

        release
            .send(if landed {
                FleetGateAction::Land
            } else {
                FleetGateAction::Abort
            })
            .unwrap();
        if landed {
            tokio::time::timeout(Duration::from_secs(2), async {
                while kpih_stored_generation(&disk) != Some(base_gen + 1) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        // Next command must run FIFO reload, clear `unavailable`, and allow compaction to commit!
        let recovered = handle.read_native_history().await;
        assert!(
            recovered.is_ok(),
            "Finding 5a (landed={landed}): optimistic cancel ack failure must reload and recover: {recovered:?}"
        );
        let expected_gen = if landed { base_gen + 1 } else { base_gen };
        assert_eq!(
            recovered.unwrap().checkpoint.map(|c| c.record.generation),
            Some(expected_gen)
        );
        let conv = handle.get_conversation().await;
        let snap = crate::CompactionSnapshot::of(&conv);
        // When `landed == false`, the cancel write aborted so `s1` is still `LivePending` on disk;
        // production compaction retains live-pending Discovery items (`retain_live_pending_discovery_items`).
        let mut compacted = if !landed {
            handle.live_pending_discovery_items(conv.len()).await
        } else {
            Vec::new()
        };
        compacted.push(ConversationItem::user("[compacted after cancel recovery]"));
        assert_eq!(
            handle.install_compaction(compacted, snap).await,
            crate::CompactionInstall::Installed,
            "Finding 5a (landed={landed}): compaction must succeed after cancel-ack recovery"
        );
        token.cancel();
        worker.abort();
    }
}

/// Finding 5b (Consult C2): bootstrap read timeout or lock-busy (`Indeterminate` / `Persistence`)
/// must set reload so the next command re-reads disk, establishes `lineage` + `checkpoint` +
/// generation floors, clears `unavailable`, and lets compaction commit as compound (not plain ->
/// `StaleHistory`).
#[tokio::test]
async fn fleet_r2_c2_bootstrap_timeout_recovers_and_compacts() {
    use crate::persistence::native::NativePrimaryDecision;

    // Populate a real on-disk session (gen 2, non-compound plain authority, matching history).
    let disk = KpbDisk::default();
    {
        let (_control0, handle0, token0, worker0) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle0.push_user_message(ConversationItem::user("boot timeout turn 1"));
        let lease = fleet_commit_capture_turn(&handle0, "fleet-r2-boot-1", 1, "bt1").await;
        handle0
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await
            .unwrap();
        assert_eq!(kpih_stored_generation(&disk), Some(2));
        token0.cancel();
        worker0.abort();
    }
    let persisted_history = disk.history.lock().unwrap().clone();

    let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
    // Arm bootstrap read BEFORE spawning the second actor so `bootstrap_native_history` times out!
    let (entered, release) = control.arm_read();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        persisted_history,
        test_config(),
        Default::default(),
        Box::new(persistence),
        event_tx,
        token.clone(),
        crate::actor::NativeTimeouts {
            bootstrap_read: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    entered.await.unwrap();
    // Wait for bootstrap_read timeout to expire before releasing the stalled bootstrap read.
    tokio::time::sleep(KPIH_SHORT_LIMIT * 3).await;
    release.send(FleetGateAction::Abort).unwrap();

    // Next command must trigger FIFO reload, populate lineage + checkpoint, and clear `unavailable`!
    let read = handle.read_native_history().await;
    assert!(
        read.is_ok(),
        "Finding 5b: bootstrap read timeout must reload and recover: {read:?}"
    );
    assert_eq!(
        read.unwrap().checkpoint.map(|c| c.record.generation),
        Some(2)
    );

    let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compacted after boot tmo]")], snap)
            .await,
        crate::CompactionInstall::Installed,
        "Finding 5b: compaction must commit cleanly after bootstrap timeout recovery"
    );
    assert_eq!(kpih_stored_generation(&disk), Some(3));
    token.cancel();
    worker.abort();
}

/// Finding 5c (Consult C2): compound post-publish errors:
/// - In `jsonl/mod.rs` (`fleet_r2_compound_post_publish_s3_recover_maps_to_indeterminate`),
///   post-publish `s3_recover_selected` `Persistence` errors are mapped to `Indeterminate`
///   (unknown outcome), so the actor reloads, clears `unavailable`, rejects any orphan primary,
///   and compacts (tested in Leg 1 below).
/// - Even if a storage backend returns `Err(Persistence)` directly after advancing disk, the actor
///   STILL reloads disk so compaction commits cleanly while keeping known-bad `Persistence` closed
///   (owner policy: clear only unknown outcomes; tested in Leg 2 below).
#[tokio::test]
async fn fleet_r2_c2_compound_post_publish_persistence_error_reloads_and_recovers() {
    use crate::persistence::native::NativePrimaryDecision;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts::PRODUCTION,
    );
    handle.push_user_message(ConversationItem::user("compound post-pub turn 1"));
    let lease1 = fleet_commit_capture_turn(&handle, "fleet-r2-pp-1", 1, "pp1").await;
    handle
        .resolve_native_primary(lease1, NativePrimaryDecision::Committed)
        .await
        .unwrap();
    // Establish compound lineage via a compaction rewrite (gen 3, compound_lineage = true).
    let snap0 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(vec![ConversationItem::user("[compound base]")], snap0)
            .await,
        crate::CompactionInstall::Installed
    );
    assert_eq!(kpih_stored_generation(&disk), Some(3));

    // Leg 1: compound capture post-publish error mapped to Indeterminate (matching `jsonl/mod.rs`
    // `post_publish_unknown_outcome`) reloads, clears unavailable, and rejects orphan (gen 4 -> 5).
    handle.push_user_message(ConversationItem::user("compound post-pub turn 2"));
    let lease2 = handle
        .begin_native_primary_capture("mock".into(), "fleet-r2-pp-2".into(), 2, None)
        .await
        .unwrap();
    let (attempt2, _items2) = fleet_attempt_and_items("pp2");
    let (entered_cap, release_cap) = control.arm_native_write();
    let cap_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .append_native_evidence(
                    "fleet-r2-pp-2".into(),
                    lease2,
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt2)),
                )
                .await
        }
    });
    entered_cap.await.unwrap();
    release_cap
        .send(FleetGateAction::LandThenErrIndeterminate)
        .unwrap();
    assert_eq!(
        cap_task.await.unwrap().err(),
        Some(NativeUnavailable::Indeterminate)
    );
    assert_eq!(kpih_stored_generation(&disk), Some(4));

    let read = handle.read_native_history().await;
    assert!(
        read.is_ok(),
        "Finding 5c (capture): post-publish Indeterminate must reload and clear unavailable: {read:?}"
    );
    assert_eq!(kpih_stored_generation(&disk), Some(5));

    // Leg 2: even if a storage backend returns `Err(Persistence)` after advancing disk on a
    // compound primary resolve, the actor MUST still reload disk so compaction commits cleanly
    // while keeping known-bad `Persistence` closed (owner policy: clear only unknown outcomes).
    let lease3 = fleet_commit_capture_turn(&handle, "fleet-r2-pp-3", 3, "pp3").await;
    let gen_before_res = kpih_stored_generation(&disk).unwrap();
    let (entered_res, release_res) = control.arm_native_write();
    let res_task = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle
                .resolve_native_primary(lease3, NativePrimaryDecision::Committed)
                .await
        }
    });
    entered_res.await.unwrap();
    release_res
        .send(FleetGateAction::LandThenErrPersistence)
        .unwrap();
    assert_eq!(
        res_task.await.unwrap().err(),
        Some(NativeUnavailable::Persistence)
    );
    assert_eq!(kpih_stored_generation(&disk), Some(gen_before_res + 1));

    let snap1 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
    assert_eq!(
        handle
            .install_compaction(
                vec![ConversationItem::user("[compacted after compound pp]")],
                snap1
            )
            .await,
        crate::CompactionInstall::Installed,
        "Finding 5c (primary): post-publish Persistence must reload disk so compaction commits"
    );
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Persistence),
        "owner policy: known-bad Persistence stays closed after reload and compaction"
    );
    token.cancel();
    worker.abort();
}

/// Finding 6 (C6): when a capture write is acknowledged on disk (gen N+1) but the post-ack
/// install fails (whether with a known-bad reason like `InvalidReference` OR with `Indeterminate`),
/// the actor MUST reload disk so compaction commits cleanly, and MUST NEVER clear `unavailable`
/// (preserving `InstallFailClosed` / C6).
#[tokio::test]
async fn fleet_r2_c6_capture_install_failure_reloads_for_compaction_but_never_clears_unavailable() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    for reason in [
        NativeUnavailable::InvalidReference,
        NativeUnavailable::Indeterminate,
    ] {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts::PRODUCTION,
        );
        handle.push_user_message(ConversationItem::user("c6 install fail turn 1"));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-r2-c6".into(), 1, None)
            .await
            .unwrap();
        let (attempt, _items) = fleet_attempt_and_items("c6f");
        super::mutations::FAIL_AFTER_CAPTURE_ACK.with(|fault| fault.set(Some(reason)));
        let err = handle
            .append_native_evidence(
                "fleet-r2-c6".into(),
                lease,
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
            )
            .await
            .err();
        assert_eq!(err, Some(reason));
        assert_eq!(
            kpih_stored_generation(&disk),
            Some(1),
            "precondition ({reason:?}): disk advanced to gen 1"
        );

        // Next command must reload disk gen 1 into memory WITHOUT clearing `unavailable`!
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(reason),
            "Finding 6 ({reason:?}): capture install failure must NEVER clear unavailable"
        );

        // Compaction MUST commit cleanly (advancing disk to gen 2) despite unavailable staying set!
        let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        assert_eq!(
            handle
                .install_compaction(
                    vec![ConversationItem::user("[compacted after c6 install fail]")],
                    snap
                )
                .await,
            crate::CompactionInstall::Installed,
            "Finding 6 ({reason:?}): compaction must commit after reloading disk from capture install failure"
        );
        assert_eq!(kpih_stored_generation(&disk), Some(2));
        // Unavailable STILL stays closed after compaction!
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(reason),
            "Finding 6 ({reason:?}): unavailable must remain closed after compaction"
        );
        token.cancel();
        worker.abort();
    }
}

/// Finding 7a: `ChatStateActor::run` must settle `cancel_ack` BEFORE `settle_native_rewrite()`
/// when a single command queues BOTH a cancel transition write (optimistic, unanchored) AND a
/// history rewrite (`IntegrityRepair`), otherwise `settle_native_rewrite` routes plain over the
/// legacy head and is refused with `StaleHistory`.
#[tokio::test]
async fn fleet_r2_run_settles_cancel_ack_before_pending_rewrite() {
    let disk = KpbDisk::default();
    let (_control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts::PRODUCTION,
    );
    fleet_commit_live_pending_client_turn(&handle, "fleet-r2-7a-1", 1).await;
    let base_len = handle.get_conversation().await.len();
    assert_eq!(kpih_stored_generation(&disk), Some(2));
    assert!(handle.read_native_history().await.is_ok());

    // Push an assistant message without triggering integrity repair (`push_assistant_response` does
    // not call `ensure_conversation_integrity`), so dangling `c1` is now BEFORE the tail!
    handle.push_assistant_response(ConversationItem::assistant("trailing after dangling call"));
    let before_conv = handle.get_conversation().await;
    assert_eq!(before_conv.len(), base_len + 1);

    // Now push a user message -> `ensure_conversation_integrity` repairs `c1` in the middle,
    // queueing BOTH `cancel_ack` (gen 3, non-compound, `legacy_anchor = None`) AND `pending_rewrite`
    // (`IntegrityRepair`) inside the single `handle_command` call!
    // `ChatStateActor::run` immediately runs post-command settle: it MUST settle `cancel_ack` FIRST
    // so `legacy_anchor` is populated before `settle_native_rewrite()` runs!
    handle.push_user_message(ConversationItem::user("user after dangling middle call"));
    // Wait for actor loop to process the push and settle both writes.
    let conv_after = handle.get_conversation().await;
    let disk_after = disk.history.lock().unwrap().clone();
    assert_eq!(
        conv_after.len(),
        disk_after.len(),
        "Finding 7a: ChatStateActor::run must settle cancel_ack before pending_rewrite so the compound rewrite commits on disk (mem={} disk={})",
        conv_after.len(),
        disk_after.len()
    );
    assert!(
        handle.read_native_history().await.is_ok(),
        "Finding 7a: native history must stay healthy after cancel_ack + IntegrityRepair rewrite"
    );
    // Gen 1 (capture) -> Gen 2 (primary commit) -> Gen 3 (cancel) -> Gen 4 (compound rewrite).
    assert_eq!(kpih_stored_generation(&disk), Some(4));
    token.cancel();
    worker.abort();
}

/// Finding 7b: when `apply_native_orphan_primary_rejects` encounters an error/timeout on orphan #1
/// of 2, it previously dropped orphan #2 via `std::mem::take` and the subsequent reload never
/// rescanned `pending_primary_keys()` because `was_unavailable` was `false`. Reload must rescan
/// whenever `unavailable.is_none()` so ALL remaining orphans are rejected.
#[tokio::test]
async fn fleet_r2_orphan_reject_error_does_not_drop_remaining_orphans() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let disk = KpbDisk::default();
    // Leave TWO orphan Pending primaries on disk in one actor session (before closing it):
    // Capture 1 succeeds (leaving primary #1 Pending on disk), then Capture 2 succeeds on disk
    // (leaving BOTH primary #1 and primary #2 Pending on disk).
    {
        let (handle, token) = kpih_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        let lease1 = handle
            .begin_native_primary_capture("mock".into(), "fleet-r2-orph-1".into(), 1, None)
            .await
            .unwrap();
        let (attempt1, _) = fleet_attempt_and_items("orph1");
        handle
            .append_native_evidence(
                "fleet-r2-orph-1".into(),
                lease1.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1)),
            )
            .await
            .unwrap();
        // End lease1 so its reserved byte budget is freed for lease2, without resolving primary #1!
        handle
            .append_native_evidence(
                "fleet-r2-orph-1".into(),
                lease1,
                NativeEvidenceEvent::End,
            )
            .await
            .unwrap();
        let lease2 = handle
            .begin_native_primary_capture("mock".into(), "fleet-r2-orph-2".into(), 2, None)
            .await
            .unwrap();
        let (attempt2, _) = fleet_attempt_and_items("orph2");
        handle
            .append_native_evidence(
                "fleet-r2-orph-2".into(),
                lease2,
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt2)),
            )
            .await
            .unwrap();
        token.cancel();
    }
    assert_eq!(
        n17p_resolutions(&disk),
        vec!["Pending".to_string(), "Pending".to_string()],
        "precondition: two orphan Pending primaries on disk"
    );

    let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
    // Gate the FIRST orphan-reject write during bootstrap so it times out and aborts, setting
    // `reload_after_reject = true` with `unavailable = None`!
    let (entered, release) = control.arm_native_write();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let history = disk.history.lock().unwrap().clone();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        history,
        test_config(),
        Default::default(),
        Box::new(persistence),
        event_tx,
        token.clone(),
        crate::actor::NativeTimeouts {
            cancel_settle: KPIH_SHORT_LIMIT,
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    entered.await.unwrap();
    tokio::time::sleep(KPIH_SHORT_LIMIT * 3).await;
    // Let the first reject write abort (or land): either way, orphan #2 was dropped by mem::take!
    release.send(FleetGateAction::Abort).unwrap();

    // Next command triggers reload (`unavailable == None`): it must rescan and reject BOTH orphans!
    let read = handle.read_native_history().await;
    assert!(read.is_ok(), "reload must succeed: {read:?}");
    assert_eq!(
        n17p_resolutions(&disk),
        vec!["Rejected".to_string(), "Rejected".to_string()],
        "Finding 7b: reload with unavailable == None must rescan and reject ALL remaining orphans"
    );
    token.cancel();
    worker.abort();
}

/// Round 2 follow-up (Bug 1): stale non-compound legacy head on disk must NOT permanently wedge
/// compaction on `ReloadPending` when Branch B receives `Err(StaleHistory)` (e.g., after a
/// bootstrap timeout, OR after a non-landing plain rewrite whose first Branch B `read_native_history`
/// timed out transiently). Meanwhile, a foreign-lineage stale legacy head MUST stay failed closed.
#[tokio::test]
async fn fleet_r2_stale_legacy_head_bootstrap_timeout_and_retry_do_not_wedge_compaction() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Leg A: bootstrap timeout over a same-lineage stale non-compound legacy head.
    {
        let (base, _cp_items, _) = kpb_completed();
        assert!(!base.compound_lineage);
        let disk = KpbDisk::with(&base);
        let stale_chat = vec![
            ConversationItem::user("boot stale msg 1"),
            ConversationItem::user("boot stale msg 2"),
        ];
        *disk.history.lock().unwrap() = stale_chat.clone();

        let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
        let (entered, release) = control.arm_read();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let token = tokio_util::sync::CancellationToken::new();
        let handle = ChatStateActor::spawn_with_native_timeouts(
            stale_chat.clone(),
            test_config(),
            Default::default(),
            Box::new(persistence),
            event_tx,
            token.clone(),
            crate::actor::NativeTimeouts {
                bootstrap_read: KPIH_SHORT_LIMIT,
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        entered.await.unwrap();
        tokio::time::sleep(KPIH_SHORT_LIMIT * 3).await;
        release.send(FleetGateAction::Land).unwrap();

        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::StaleHistory),
            "Leg A: stale legacy head after bootstrap timeout must latch known-bad StaleHistory"
        );
        let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        assert_eq!(
            handle
                .install_compaction(
                    vec![ConversationItem::user("[compacted after boot timeout]")],
                    snap
                )
                .await,
            crate::CompactionInstall::Installed,
            "Leg A: compaction must NOT wedge on ReloadPending after bootstrap timeout over same-lineage stale legacy head"
        );
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::StaleHistory),
            "Leg A: native must remain closed as StaleHistory"
        );
        token.cancel();
        worker.abort();
    }

    // Leg B: non-landing plain rewrite over stale legacy head where the first reload's
    // `read_native_history()` times out transiently (after Branch A cleared `timed_out_rewrite`).
    {
        let (base, _cp_items, _) = kpb_completed();
        let disk = KpbDisk::with(&base);
        let stale_chat = vec![
            ConversationItem::user("retry stale msg 1"),
            ConversationItem::user("retry stale msg 2"),
        ];
        *disk.history.lock().unwrap() = stale_chat.clone();

        let (control, handle, token, worker) = fleet_fifo_spawn_with_history(
            stale_chat.clone(),
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::StaleHistory),
        );

        let (entered_rw, release_rw) = control.arm_rewrite();
        let snap = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        let rw_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(vec![ConversationItem::user("[aborted stale rw]")], snap)
                    .await
            }
        });
        entered_rw.await.unwrap();
        assert_ne!(rw_task.await.unwrap(), crate::CompactionInstall::Installed);

        // Arm the FIRST Branch B `read_native_history()` so it times out transiently while Branch A
        // succeeds and clears `timed_out_rewrite`!
        let (entered_rd, release_rd) = control.arm_read();
        release_rw.send(FleetGateAction::Abort).unwrap();

        let first_reload = tokio::spawn({
            let handle = handle.clone();
            async move { handle.read_native_history().await }
        });
        entered_rd.await.unwrap();
        tokio::time::sleep(KPIH_SHORT_LIMIT * 3).await;
        release_rd.send(FleetGateAction::Land).unwrap();
        assert_eq!(
            first_reload.await.unwrap().err(),
            Some(NativeUnavailable::StaleHistory),
        );

        // Second reload (disk healthy) MUST recover reload_after_reject so compaction succeeds!
        let snap2 = crate::CompactionSnapshot::of(&handle.get_conversation().await);
        assert_eq!(
            handle
                .install_compaction(
                    vec![ConversationItem::user("[recovered after transient read]")],
                    snap2
                )
                .await,
            crate::CompactionInstall::Installed,
            "Leg B: transient read_native_history timeout after Branch A must NOT wedge compaction on ReloadPending"
        );
        token.cancel();
        worker.abort();
    }

    // Leg C (safety control): foreign-lineage stale legacy head MUST stay failed closed!
    {
        let (base, _cp_items, _) = kpb_completed();
        let disk = KpbDisk::with(&base);
        let stale_chat = vec![
            ConversationItem::user("foreign stale msg 1"),
            ConversationItem::user("foreign stale msg 2"),
        ];
        *disk.history.lock().unwrap() = stale_chat.clone();

        let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
        *control.authority_bytes.lock().unwrap() = Some(std::sync::Arc::<[u8]>::from(
            serde_json::to_vec(&serde_json::json!({
                "lineage": "foreign-session",
                "high_water": base.record.generation,
                "transaction": "foreign-tx",
            }))
            .unwrap(),
        ));
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(stale_chat, test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
        actor.state.native.unavailable_clearable = true;
        actor.state.native.reload_after_reject = true;
        actor.reload_after_reject_timeout().await;
        assert!(
            actor.state.native.reload_after_reject,
            "Leg C: foreign-lineage stale legacy head must keep reload_after_reject=true"
        );
        assert_eq!(
            actor.state.native.unavailable,
            Some(NativeUnavailable::Indeterminate)
        );
        worker.abort();
    }
}

/// Round 2 follow-up (Bug 2 + untested !intact edge cases):
/// - Plain rewrite where `before` is a strict prefix of `image_bytes` (`img_len > before_byte_len`,
///   e.g. IntegrityRepair) that lands on disk while memory's prefix changed (`!intact`) MUST trip
///   the defect latch (`DEFECT_LOG_COUNT`, `unavailable_clearable == false`, `reload_after_reject == true`)
///   and NEVER clear `unavailable` or silently revert memory.
/// - Compound rewrite that lands on disk while `!intact` MUST likewise fail closed with defect latch.
#[tokio::test]
async fn fleet_r2_not_intact_plain_strict_prefix_before_and_compound_fail_closed() {
    use crate::persistence::native::{
        DEFECT_LOG_COUNT, NativeHistoryRewrite, NativePrimaryDecision, NativeRewriteIntent,
        NativeTimedOutRewrite, canonical_before, history_boundary, history_jsonl,
    };
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Leg A: plain rewrite with `before` as a strict prefix of `image_bytes` (`img_len > before_len`).
    {
        let before = vec![ConversationItem::user("prefix item 1")];
        let after = vec![
            ConversationItem::user("prefix item 1"),
            ConversationItem::user("appended repair item 2"),
        ];
        let disk = KpbDisk::default();
        *disk.history.lock().unwrap() = after.clone();
        let (_control, persistence, worker) = FleetFifoControl::new(disk.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mutated_mem = vec![ConversationItem::user("unguarded mutated history")];
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(mutated_mem.clone(), test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
        actor.state.native.unavailable_clearable = true;
        actor.state.native.reload_after_reject = true;
        actor.state.native.timed_out_rewrite = Some(NativeTimedOutRewrite {
            intent: NativeRewriteIntent {
                kind: "integrity_repair",
                base_len: before.len(),
                base_boundary: history_boundary(&before).unwrap(),
                image: after.clone(),
                compaction: false,
                reseed: false,
                strip_backup: false,
            },
            before_len: before.len(),
            before_boundary: Some(history_boundary(&before).unwrap()),
            after: after.clone(),
            rewrite: NativeHistoryRewrite {
                before: canonical_before(&before).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: None,
            },
        });
        let defects_before = DEFECT_LOG_COUNT.load(SeqCst);
        actor.reload_after_reject_timeout().await;
        assert!(
            DEFECT_LOG_COUNT.load(SeqCst) > defects_before,
            "Leg A: landed plain rewrite with before strict-prefix of image under !intact must increment DEFECT_LOG_COUNT"
        );
        assert!(
            actor.state.native.reload_after_reject,
            "Leg A: must stay failed closed with reload_after_reject=true"
        );
        assert_eq!(
            actor.state.native.unavailable,
            Some(NativeUnavailable::Indeterminate),
            "Leg A: must NOT clear unavailable on !intact defect"
        );
        assert!(
            !actor.state.native.unavailable_clearable,
            "Leg A: defect must latch unavailable_clearable=false"
        );
        assert_eq!(
            actor.state.conversation.len(),
            mutated_mem.len(),
            "Leg A: NoSilentRevert — must not overwrite memory"
        );
        worker.abort();
    }

    // Leg B: compound rewrite landed on disk under !intact.
    {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("compound intact 1"));
        let lease = fleet_commit_capture_turn(&handle, "fleet-r2-intact-1", 1, "ci1").await;
        handle
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await
            .unwrap();
        let before = handle.get_conversation().await;

        let (entered, release) = control.arm_rewrite();
        let snap = crate::CompactionSnapshot::of(&before);
        let rw_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(vec![ConversationItem::user("[compound compacted]")], snap)
                    .await
            }
        });
        entered.await.unwrap();
        assert_ne!(rw_task.await.unwrap(), crate::CompactionInstall::Installed);
        release.send(FleetGateAction::Land).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while kpih_stored_generation(&disk) != Some(3) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let landed_auth = control.authority_bytes.lock().unwrap().clone().unwrap();
        let landed_cp = disk.checkpoint.lock().unwrap().clone().unwrap();
        token.cancel();
        worker.abort();

        let (control2, persistence2, worker2) = FleetFifoControl::new(disk.clone());
        *control2.authority_bytes.lock().unwrap() = Some(landed_auth.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mutated = vec![ConversationItem::user("mutated prefix after compound")];
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(mutated.clone(), test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence2),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
        actor.state.native.unavailable_clearable = true;
        actor.state.native.reload_after_reject = true;
        let commit: NativeCompoundCommit = serde_json::from_slice(&landed_auth).unwrap();
        let after = vec![ConversationItem::user("[compound compacted]")];
        actor.state.native.timed_out_rewrite = Some(NativeTimedOutRewrite {
            intent: NativeRewriteIntent {
                kind: "compaction",
                base_len: before.len(),
                base_boundary: history_boundary(&before).unwrap(),
                image: after.clone(),
                compaction: true,
                reseed: true,
                strip_backup: false,
            },
            before_len: before.len(),
            before_boundary: Some(history_boundary(&before).unwrap()),
            after: after.clone(),
            rewrite: NativeHistoryRewrite {
                before: canonical_before(&before).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: Some(crate::persistence::native::NativeRewriteWrite {
                    commit,
                    authority_bytes: landed_auth,
                    checkpoint: landed_cp,
                    image_bytes: history_jsonl(&after).unwrap().into(),
                    pending: crate::persistence::native::NativePendingProtection::default(),
                }),
            },
        });
        let defects_before = DEFECT_LOG_COUNT.load(SeqCst);
        actor.reload_after_reject_timeout().await;
        assert!(
            DEFECT_LOG_COUNT.load(SeqCst) > defects_before,
            "Leg B: landed compound rewrite under !intact must increment DEFECT_LOG_COUNT"
        );
        assert!(actor.state.native.reload_after_reject);
        assert!(!actor.state.native.unavailable_clearable);
        assert_eq!(
            actor.state.native.unavailable,
            Some(NativeUnavailable::Indeterminate)
        );
        assert_eq!(
            history_jsonl(&actor.state.conversation).unwrap(),
            history_jsonl(&mutated).unwrap(),
            "Leg B: NoSilentRevert — memory must not revert"
        );
        worker2.abort();
    }
}

/// Round 2 follow-up (Bug 3): Plain rewrite Sub-branch A2 must enforce C5 lineage matching and
/// C5 generation monotonicity (refusing adoption if disk's non-compound authority has a foreign
/// lineage, OR if disk wiped authority while `confirmed_generation > 0`).
#[tokio::test]
async fn fleet_r2_plain_rewrite_c5_foreign_lineage_and_wiped_authority_fail_closed() {
    use crate::persistence::native::{
        NativeHistoryRewrite, NativeRewriteIntent, NativeTimedOutRewrite, canonical_before,
        history_boundary, history_jsonl,
    };
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let before = vec![
        ConversationItem::user("c5 plain 1"),
        ConversationItem::user("c5 plain 2"),
    ];
    let after = vec![ConversationItem::user("[c5 plain compacted]")];

    // Leg A: foreign-lineage non-compound authority on disk during plain rewrite adoption.
    {
        let disk = KpbDisk::default();
        *disk.history.lock().unwrap() = after.clone();
        let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
        *control.authority_bytes.lock().unwrap() = Some(std::sync::Arc::<[u8]>::from(
            serde_json::to_vec(&serde_json::json!({
                "lineage": "foreign-session",
                "high_water": 2,
                "transaction": "foreign-tx",
            }))
            .unwrap(),
        ));
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(before.clone(), test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
        actor.state.native.unavailable_clearable = true;
        actor.state.native.reload_after_reject = true;
        actor.state.native.timed_out_rewrite = Some(NativeTimedOutRewrite {
            intent: NativeRewriteIntent {
                kind: "compaction",
                base_len: before.len(),
                base_boundary: history_boundary(&before).unwrap(),
                image: after.clone(),
                compaction: true,
                reseed: true,
                strip_backup: false,
            },
            before_len: before.len(),
            before_boundary: Some(history_boundary(&before).unwrap()),
            after: after.clone(),
            rewrite: NativeHistoryRewrite {
                before: canonical_before(&before).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: None,
            },
        });
        actor.reload_after_reject_timeout().await;
        assert!(
            actor.state.native.reload_after_reject,
            "Leg A: foreign-lineage authority must refuse plain adoption and keep reload_after_reject=true"
        );
        assert_eq!(
            actor.state.conversation.len(),
            before.len(),
            "Leg A: must not adopt under foreign lineage"
        );
        worker.abort();
    }

    // Leg B: authority wiped from disk (`read.authority == None`) while `confirmed_generation > 0`.
    {
        let disk = KpbDisk::default();
        *disk.history.lock().unwrap() = after.clone();
        let (_control, persistence, worker) = FleetFifoControl::new(disk.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(before.clone(), test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.confirmed_generation = 2;
        actor.state.native.unavailable = Some(NativeUnavailable::StaleHistory);
        actor.state.native.unavailable_clearable = false;
        actor.state.native.reload_after_reject = true;
        actor.state.native.timed_out_rewrite = Some(NativeTimedOutRewrite {
            intent: NativeRewriteIntent {
                kind: "compaction",
                base_len: before.len(),
                base_boundary: history_boundary(&before).unwrap(),
                image: after.clone(),
                compaction: true,
                reseed: true,
                strip_backup: false,
            },
            before_len: before.len(),
            before_boundary: Some(history_boundary(&before).unwrap()),
            after: after.clone(),
            rewrite: NativeHistoryRewrite {
                before: canonical_before(&before).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: None,
            },
        });
        actor.reload_after_reject_timeout().await;
        assert!(
            actor.state.native.reload_after_reject,
            "Leg B: wiped authority with confirmed_generation > 0 must refuse plain adoption (C5 monotonicity)"
        );
        assert_eq!(
            actor.state.conversation.len(),
            before.len(),
            "Leg B: must not adopt after authority wipe"
        );
        worker.abort();
    }
}

/// Round 2 follow-up (Bug 4): `apply_native_orphan_primary_rejects` receiving an explicit
/// `Err(NativeUnavailable::Indeterminate)` (e.g. lock-busy timeout or post-publish unknown outcome)
/// MUST treat it as an unknown outcome and re-queue the key so the next reload rejects it,
/// rather than permanently dropping the key.
#[tokio::test]
async fn fleet_r2_orphan_reject_indeterminate_requeues_and_rejects_on_reload() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    n17p_leave_orphan_pending(&disk, "fleet-r2-orph-indet").await;
    assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);

    let (control, persistence, worker) = FleetFifoControl::new(disk.clone());
    let (entered, release) = control.arm_native_write();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let history = disk.history.lock().unwrap().clone();
    let handle = ChatStateActor::spawn_with_native_timeouts(
        history,
        test_config(),
        Default::default(),
        Box::new(persistence),
        event_tx,
        token.clone(),
        crate::actor::NativeTimeouts::PRODUCTION,
    );
    entered.await.unwrap();
    release
        .send(FleetGateAction::FailWith(NativeUnavailable::Indeterminate))
        .unwrap();

    let read = handle.read_native_history().await;
    assert!(read.is_ok(), "reload must succeed: {read:?}");
    assert_eq!(
        n17p_resolutions(&disk),
        vec!["Rejected".to_string()],
        "Bug 4: Err(Indeterminate) on orphan reject must re-queue the key for the reload pass"
    );
    token.cancel();
    worker.abort();
}

/// Round 2 follow-up (prior untested edge cases):
/// - Leg A: Branch A item-level tail replay when a post-timeout `PersistenceMsg::Chat` append was
///   dropped before `read_native_reconcile()` (verifies `later[kept..]` re-appends missing items).
/// - Leg B: External chat divergence on `read.chat` during Branch A adoption fails closed.
#[tokio::test]
async fn fleet_r2_branch_a_reappends_dropped_tail_and_refuses_external_chat_divergence() {
    use crate::persistence::native::{NativePrimaryDecision, history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Leg A: dropped post-timeout tail item is re-appended on compound Branch A adoption.
    {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("tail replay 1"));
        let lease = fleet_commit_capture_turn(&handle, "fleet-r2-tail-1", 1, "tr1").await;
        handle
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await
            .unwrap();
        let before_items = handle.get_conversation().await;
        let snap = crate::CompactionSnapshot::of(&before_items);

        let (entered, release) = control.arm_rewrite();
        let rw_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(vec![ConversationItem::user("[compacted tail base]")], snap)
                    .await
            }
        });
        entered.await.unwrap();
        assert_ne!(rw_task.await.unwrap(), crate::CompactionInstall::Installed);

        release.send(FleetGateAction::Land).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while kpih_stored_generation(&disk) != Some(3) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let landed_auth = control.authority_bytes.lock().unwrap().clone().unwrap();
        let landed_cp = disk.checkpoint.lock().unwrap().clone().unwrap();
        token.cancel();
        worker.abort();

        let (control2, persistence2, worker2) = FleetFifoControl::new(disk.clone());
        *control2.authority_bytes.lock().unwrap() = Some(landed_auth.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let tail_item = ConversationItem::user("dropped post-timeout tail");
        let mut mem_with_tail = before_items.clone();
        mem_with_tail.push(tail_item.clone());
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(mem_with_tail, test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence2),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
        actor.state.native.unavailable_clearable = true;
        actor.state.native.reload_after_reject = true;
        let commit: NativeCompoundCommit = serde_json::from_slice(&landed_auth).unwrap();
        let after = vec![ConversationItem::user("[compacted tail base]")];
        actor.state.native.timed_out_rewrite = Some(crate::persistence::native::NativeTimedOutRewrite {
            intent: crate::persistence::native::NativeRewriteIntent {
                kind: "compaction",
                base_len: before_items.len(),
                base_boundary: crate::persistence::native::history_boundary(&before_items).unwrap(),
                image: after.clone(),
                compaction: true,
                reseed: true,
                strip_backup: false,
            },
            before_len: before_items.len(),
            before_boundary: Some(crate::persistence::native::history_boundary(&before_items).unwrap()),
            after: after.clone(),
            rewrite: crate::persistence::native::NativeHistoryRewrite {
                before: crate::persistence::native::canonical_before(&before_items).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: Some(crate::persistence::native::NativeRewriteWrite {
                    commit,
                    authority_bytes: landed_auth,
                    checkpoint: landed_cp,
                    image_bytes: history_jsonl(&after).unwrap().into(),
                    pending: crate::persistence::native::NativePendingProtection::default(),
                }),
            },
        });
        assert_eq!(disk.history.lock().unwrap().len(), 1, "precondition: tail missing on disk");
        actor.reload_after_reject_timeout().await;
        assert!(!actor.state.native.reload_after_reject);
        assert_eq!(actor.state.native.unavailable, None);
        assert_eq!(actor.state.conversation.len(), 2);
        let _ = actor.persistence.read_native_reconcile().await;
        assert_eq!(
            history_jsonl(&disk.history.lock().unwrap()).unwrap(),
            history_jsonl(&actor.state.conversation).unwrap(),
            "Leg A: Branch A must re-append dropped tail items so disk matches memory"
        );
        worker2.abort();
    }

    // Leg B: external writer appended an unrelated item to disk -> Branch A fails closed.
    {
        let before = vec![
            ConversationItem::user("ext div 1"),
            ConversationItem::user("ext div 2"),
        ];
        let after = vec![ConversationItem::user("[ext div compacted]")];
        let disk = KpbDisk::default();
        *disk.history.lock().unwrap() = vec![
            ConversationItem::user("[ext div compacted]"),
            ConversationItem::user("FOREIGN EXTERNAL WRITER ITEM"),
        ];
        let (_control, persistence, worker) = FleetFifoControl::new(disk.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(before.clone(), test_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.state.native.lineage = Some("mock".into());
        actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
        actor.state.native.unavailable_clearable = true;
        actor.state.native.reload_after_reject = true;
        actor.state.native.timed_out_rewrite = Some(crate::persistence::native::NativeTimedOutRewrite {
            intent: crate::persistence::native::NativeRewriteIntent {
                kind: "compaction",
                base_len: before.len(),
                base_boundary: crate::persistence::native::history_boundary(&before).unwrap(),
                image: after.clone(),
                compaction: true,
                reseed: true,
                strip_backup: false,
            },
            before_len: before.len(),
            before_boundary: Some(crate::persistence::native::history_boundary(&before).unwrap()),
            after: after.clone(),
            rewrite: crate::persistence::native::NativeHistoryRewrite {
                before: crate::persistence::native::canonical_before(&before).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: None,
            },
        });
        actor.reload_after_reject_timeout().await;
        assert!(
            actor.state.native.reload_after_reject,
            "Leg B: external chat divergence must keep reload_after_reject=true"
        );
        assert_eq!(
            actor.state.native.unavailable,
            Some(NativeUnavailable::Indeterminate)
        );
        assert_eq!(actor.state.conversation.len(), before.len());
        worker.abort();
    }
}

/// Review regression: when `resolve_native_primary` refuses a live `primary_pending` because
/// `unavailable` or `reload_after_reject` is set, the caller (`sampler_turn.rs`) marks the lease
/// unavailable and never retries resolution. `resolve_native_primary` must clear
/// `owner.primary_pending` and enqueue the orphan key so the subsequent FIFO reload rejects it
/// (both when `unavailable` clears AND when `reload_after_reject` clears with `unavailable == None`).
#[tokio::test]
async fn fleet_r2_resolve_primary_refusal_under_unavailable_or_reload_pending_rejects_orphan_on_reload()
{
    use crate::persistence::native::{NativePrimaryDecision, NativePrimaryPublication};
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Leg A: `unavailable == Some(Indeterminate)` + `reload_after_reject == true`.
    {
        let disk = KpbDisk::default();
        let (_control, persistence, worker) = FleetFifoControl::new(disk.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(Vec::new(), kpb_messages_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.bootstrap_native_history().await;
        actor.push_user_message(ConversationItem::user("resolve refusal leg A"));
        let lease = actor
            .begin_native_capture(
                "mock".into(),
                "fleet-r2-res-ref-a".into(),
                1,
                None,
                NativePrimaryPublication::Deferred,
            )
            .unwrap();
        let (attempt, items) = fleet_attempt_and_items("rra");
        actor
            .append_native_evidence(
                "fleet-r2-res-ref-a".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
            )
            .await
            .unwrap();
        for item in items {
            actor.push_model_output(item);
        }
        assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);

        // Simulate a transient clearable `Indeterminate` + `reload_after_reject` still active when
        // `resolve_native_primary` runs (e.g., prelude reload timed out transiently).
        actor.fail_native_io(NativeUnavailable::Indeterminate, true);
        let res = actor
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await;
        assert_eq!(res, Err(NativeUnavailable::Indeterminate));

        // Now disk is healthy and reload succeeds, clearing `unavailable`.
        actor.reload_after_reject_timeout().await;
        assert!(!actor.state.native.reload_after_reject);
        assert_eq!(actor.state.native.unavailable, None);
        assert_eq!(
            n17p_resolutions(&disk),
            vec!["Rejected".to_string()],
            "Leg A: Pending primary refused under unavailable must be rejected as orphan on reload"
        );
        worker.abort();
    }

    // Leg B: `unavailable == None` + `reload_after_reject == true` (e.g., after an orphan-reject
    // timeout; reload runs with `cleared_unavailable == false`).
    {
        let disk = KpbDisk::default();
        let (_control, persistence, worker) = FleetFifoControl::new(disk.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = ChatStateActor {
            state: super::state::ChatState::new(Vec::new(), kpb_messages_config()),
            pruning_config: Default::default(),
            persistence: Box::new(persistence),
            cmd_rx: rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            actor_nonce: 1,
            native_timeouts: crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        };
        actor.bootstrap_native_history().await;
        actor.push_user_message(ConversationItem::user("resolve refusal leg B"));
        let lease = actor
            .begin_native_capture(
                "mock".into(),
                "fleet-r2-res-ref-b".into(),
                1,
                None,
                NativePrimaryPublication::Deferred,
            )
            .unwrap();
        let (attempt, items) = fleet_attempt_and_items("rrb");
        actor
            .append_native_evidence(
                "fleet-r2-res-ref-b".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
            )
            .await
            .unwrap();
        for item in items {
            actor.push_model_output(item);
        }
        assert_eq!(n17p_resolutions(&disk), vec!["Pending".to_string()]);

        // `reload_after_reject = true` with `unavailable = None`.
        actor.state.native.reload_after_reject = true;
        let res = actor
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await;
        assert_eq!(res, Err(NativeUnavailable::Indeterminate));

        // Reload succeeds with `cleared_unavailable == false` -> must still reject the orphaned key.
        actor.reload_after_reject_timeout().await;
        assert!(!actor.state.native.reload_after_reject);
        assert_eq!(actor.state.native.unavailable, None);
        assert_eq!(
            n17p_resolutions(&disk),
            vec!["Rejected".to_string()],
            "Leg B: Pending primary refused under reload_after_reject (unavailable=None) must be rejected on reload"
        );
        worker.abort();
    }
}

/// Review regression: in Sub-branch A2 (`!intact`, no authority on disk), if memory changed (e.g.,
/// via `restore_snapshot` or a dropped `replace_history`) while disk STILL holds old `before`
/// (`starts_with_before == true`, `matches_now == false`), reload must NOT drop `timed_out_rewrite`
/// and clear `reload_after_reject` / `unavailable` while memory and disk are silently diverged.
#[tokio::test]
async fn fleet_r2_not_intact_plain_no_authority_stale_before_stays_failed_closed() {
    use crate::persistence::native::history_jsonl;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let before = vec![
        ConversationItem::user("stale before 1"),
        ConversationItem::user("stale before 2"),
    ];
    let after = vec![ConversationItem::user("[compacted stale before]")];
    let memory_rewound = vec![ConversationItem::user("stale before 1")];

    let disk = KpbDisk::default();
    // Disk still holds old `before` (2 items), no authority file.
    *disk.history.lock().unwrap() = before.clone();

    let (_control, persistence, worker) = FleetFifoControl::new(disk.clone());
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(memory_rewound.clone(), test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(persistence),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.state.native.lineage = Some("mock".into());
    actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
    actor.state.native.unavailable_clearable = true;
    actor.state.native.reload_after_reject = true;
    actor.state.native.timed_out_rewrite =
        Some(crate::persistence::native::NativeTimedOutRewrite {
            intent: crate::persistence::native::NativeRewriteIntent {
                kind: "compaction",
                base_len: before.len(),
                base_boundary: crate::persistence::native::history_boundary(&before).unwrap(),
                image: after.clone(),
                compaction: true,
                reseed: true,
                strip_backup: false,
            },
            before_len: before.len(),
            before_boundary: Some(crate::persistence::native::history_boundary(&before).unwrap()),
            after: after.clone(),
            rewrite: crate::persistence::native::NativeHistoryRewrite {
                before: crate::persistence::native::canonical_before(&before).unwrap(),
                image_bytes: history_jsonl(&after).unwrap().into(),
                pre_strip_backup: false,
                write: None,
            },
        });

    actor.reload_after_reject_timeout().await;
    assert!(
        actor.state.native.reload_after_reject,
        "!intact with disk still holding stale before != memory must keep reload_after_reject=true"
    );
    assert_eq!(
        actor.state.native.unavailable,
        Some(NativeUnavailable::Indeterminate),
        "!intact with disk still holding stale before != memory must not clear unavailable"
    );
    assert!(
        actor.state.native.timed_out_rewrite.is_some(),
        "!intact with disk still holding stale before != memory must keep timed_out_rewrite"
    );
    worker.abort();
}

/// Hold-boost regression: `native_primary_capture_status` reports the actor-side capture
/// failure even after `End` + FIFO reload clears `unavailable` and C4 rejects the orphan
/// Pending primary, while still returning `Ok(())` when the shell's 6 s timeout fired on
/// a slow capture write that succeeded in the actor.
#[tokio::test]
async fn fleet_r2_capture_status_preserves_failure_across_reload_and_allows_slow_success() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Case 1: capture write times out (`Indeterminate`), lands late on disk, `End` + FIFO
    // reload clears `unavailable`, yet `native_primary_capture_status` still reports
    // `Err(Indeterminate)` so the shell refuses before pushing unlinked Discovery items.
    {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                capture_write: KPIH_SHORT_LIMIT,
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("capture fail turn 1"));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-status-1".into(), 1, None)
            .await
            .unwrap();
        let (attempt, _items) = fleet_attempt_and_items("cap_status_fail");
        let (entered, release) = control.arm_native_write();
        let refused = handle
            .append_native_evidence(
                "fleet-cap-status-1".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
            )
            .await;
        assert_eq!(refused.err(), Some(NativeUnavailable::Indeterminate));
        entered.await.unwrap();
        release.send(FleetGateAction::Land).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while kpih_stored_generation(&disk) != Some(1) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // Stream End triggers FIFO reload (clearing `unavailable` and C4-rejecting gen 1 -> 2).
        let end = handle
            .append_native_evidence(
                "fleet-cap-status-1".into(),
                lease.clone(),
                NativeEvidenceEvent::End,
            )
            .await;
        assert!(end.is_ok(), "End must succeed after reload: {end:?}");
        let (read, epoch_after_reload) = handle.read_native_history_with_epoch().await;
        assert!(read.is_ok(), "round 2 reload must clear unavailable: {read:?}");
        assert_eq!(read.unwrap().checkpoint.unwrap().record.generation, 2);
        assert!(
            epoch_after_reload > 0,
            "unavailable_epoch must advance across Indeterminate + reload clear"
        );

        // Even though `unavailable` is now cleared, this lease's capture failed!
        let status = handle.native_primary_capture_status(lease.clone(), true).await;
        assert_eq!(
            status,
            Err(NativeUnavailable::Indeterminate),
            "capture failure must remain visible to the owning turn after FIFO reload"
        );
        // resolve_native_primary also surfaces the recorded capture failure (not StaleHistory).
        let resolve_err = handle
            .resolve_native_primary(
                lease,
                crate::persistence::native::NativePrimaryDecision::Rejected,
            )
            .await
            .err();
        assert_eq!(resolve_err, Some(NativeUnavailable::Indeterminate));
        token.cancel();
        worker.abort();
    }

    // Case 2: shell's 6 s wait marks `lease.unavailable(Indeterminate)`, but the actor's
    // 30 s capture write succeeds -> `native_primary_capture_status` must return `Ok(())`
    // and `unavailable_epoch` must remain 0.
    {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                capture_write: Duration::from_secs(5),
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("slow capture ok turn 1"));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-status-2".into(), 1, None)
            .await
            .unwrap();
        let (attempt, _items) = fleet_attempt_and_items("cap_status_ok");
        let (entered, release) = control.arm_native_write();
        let cap_task = tokio::spawn({
            let handle = handle.clone();
            let lease = lease.clone();
            async move {
                handle
                    .append_native_evidence(
                        "fleet-cap-status-2".into(),
                        lease,
                        NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt)),
                    )
                    .await
            }
        });
        entered.await.unwrap();
        lease.unavailable(NativeUnavailable::Indeterminate);
        release.send(FleetGateAction::Land).unwrap();
        assert!(cap_task.await.unwrap().is_ok());

        let (read, epoch) = handle.read_native_history_with_epoch().await;
        assert!(read.is_ok());
        assert_eq!(epoch, 0, "slow-but-succeeding capture must not bump unavailable_epoch");
        let status = handle.native_primary_capture_status(lease, true).await;
        assert_eq!(
            status,
            Ok(()),
            "slow capture write that succeeded in actor must report Ok(())"
        );
        token.cancel();
        worker.abort();
    }

    // Case 3: `ConflictingObservation` records `owner.capture_failure` even though
    // `self.state.native.unavailable` stays `None`, so both `native_primary_capture_status`
    // and `resolve_native_primary` surface `ConflictingObservation`.
    {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle.push_user_message(ConversationItem::user("conflicting observation capture status"));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-conflict".into(), 1, None)
            .await
            .unwrap();
        let (mut attempt1, _items1) = fleet_attempt_and_items("cap_conflict_1");
        attempt1.attempt = 1;
        attempt1.admitted = false;
        assert!(
            handle
                .append_native_evidence(
                    "fleet-cap-conflict".into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1)),
                )
                .await
                .is_ok()
        );
        let (mut attempt1_diff, _items2) = fleet_attempt_and_items("cap_conflict_2");
        attempt1_diff.attempt = 1;
        attempt1_diff.admitted = false;
        let conflict = handle
            .append_native_evidence(
                "fleet-cap-conflict".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1_diff)),
            )
            .await;
        assert_eq!(conflict.err(), Some(NativeUnavailable::ConflictingObservation));
        assert!(
            handle.read_native_history().await.is_ok(),
            "ConflictingObservation does not poison global native history"
        );
        assert_eq!(
            handle.native_primary_capture_status(lease.clone(), false).await,
            Err(NativeUnavailable::ConflictingObservation),
            "native_primary_capture_status must report ConflictingObservation"
        );
        assert_eq!(
            handle
                .resolve_native_primary(
                    lease,
                    crate::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await
                .err(),
            Some(NativeUnavailable::ConflictingObservation)
        );
        token.cancel();
        worker.abort();
    }

    // Case 4: Cleanly finished non-admitted lease returns `Ok(())` when `expects_primary == false`,
    // whereas an uncaptured `expects_primary == true` lease (e.g., sampler dropped attempt on
    // `Capacity`) must refuse with `Err(...)`.
    {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle.push_user_message(ConversationItem::user("plain vs uncaptured discovery"));
        let plain_lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-plain".into(), 1, None)
            .await
            .unwrap();
        assert!(
            handle
                .append_native_evidence(
                    "fleet-cap-plain".into(),
                    plain_lease.clone(),
                    NativeEvidenceEvent::End,
                )
                .await
                .is_ok()
        );
        assert_eq!(
            handle.native_primary_capture_status(plain_lease, false).await,
            Ok(()),
            "cleanly finished non-admitted lease must succeed when expects_primary is false"
        );

        let dropped_lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-dropped".into(), 1, None)
            .await
            .unwrap();
        dropped_lease.unavailable(NativeUnavailable::Capacity);
        assert!(
            handle
                .append_native_evidence(
                    "fleet-cap-dropped".into(),
                    dropped_lease.clone(),
                    NativeEvidenceEvent::End,
                )
                .await
                .is_ok()
        );
        assert_eq!(
            handle.native_primary_capture_status(dropped_lease, true).await,
            Err(NativeUnavailable::Indeterminate),
            "uncaptured discovery primary must refuse even if actor never saw Attempt"
        );
        token.cancel();
        worker.abort();
    }

    // Case 5: If attempt 1 installed `owner.primary_pending` cleanly and a later conflicting
    // observation on the same lease sets `owner.capture_failure`, `native_primary_capture_status`
    // refuses AND resolving the lease as `Rejected` cleanly rejects the live `Pending` primary
    // on disk rather than stranding it.
    {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle.push_user_message(ConversationItem::user(
            "pending primary rejected after late conflict",
        ));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-pending-conflict".into(), 1, None)
            .await
            .unwrap();
        let (mut attempt1, _items1) = fleet_attempt_and_items("cap_pending_1");
        attempt1.attempt = 1;
        attempt1.admitted = true;
        assert!(
            handle
                .append_native_evidence(
                    "fleet-cap-pending-conflict".into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1)),
                )
                .await
                .is_ok()
        );
        let (mut attempt1_conflict, _items2) = fleet_attempt_and_items("cap_pending_2");
        attempt1_conflict.attempt = 1;
        attempt1_conflict.admitted = true;
        assert_eq!(
            handle
                .append_native_evidence(
                    "fleet-cap-pending-conflict".into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1_conflict)),
                )
                .await
                .err(),
            Some(NativeUnavailable::ConflictingObservation)
        );
        assert_eq!(
            handle.native_primary_capture_status(lease.clone(), true).await,
            Err(NativeUnavailable::ConflictingObservation)
        );
        assert!(
            handle
                .resolve_native_primary(
                    lease,
                    crate::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await
                .is_ok(),
            "early-return rejection must clear an installed primary_pending"
        );
        let read = handle.read_native_history().await.unwrap();
        let checkpoint = read.checkpoint.expect("checkpoint should exist");
        assert!(
            checkpoint.pending_primary_keys().is_empty(),
            "rejected primary must not remain Pending on disk"
        );
        token.cancel();
        worker.abort();
    }

    // Case 6: Non-clearable `Capacity` on attempt 1 (which does not set `lease.unavailable` or
    // global `self.state.native.unavailable`) must NOT be wiped if a subsequent attempt 2 on the
    // same lease installs `owner.primary_pending` cleanly; and calling `lease.finish()` +
    // `resolve_native_primary(..., Rejected)` still cleanly rejects attempt 2's `Pending` primary.
    {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle.push_user_message(ConversationItem::user(
            "non-clearable capacity failure preserved across later attempt",
        ));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-capacity-sticky".into(), 1, None)
            .await
            .unwrap();
        let (mut oversized_attempt1, _items1) = fleet_attempt_and_items("cap_sticky_1");
        oversized_attempt1.attempt = 1;
        oversized_attempt1.admitted = false;
        oversized_attempt1.source_stop_reason = Some("x".repeat((NATIVE_RESPONSE_BYTES as usize) + 64));
        assert_eq!(
            handle
                .append_native_evidence(
                    "fleet-cap-capacity-sticky".into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(oversized_attempt1)),
                )
                .await
                .err(),
            Some(NativeUnavailable::Capacity)
        );
        // Attempt 2 on the same lease installs cleanly, yet must NOT wipe non-clearable Capacity.
        let (mut attempt2, _items2) = fleet_attempt_and_items("cap_sticky_2");
        attempt2.attempt = 2;
        attempt2.admitted = true;
        let a2_res = handle
            .append_native_evidence(
                "fleet-cap-capacity-sticky".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt2)),
            )
            .await;
        assert!(a2_res.is_ok(), "attempt 2 install failed unexpectedly: {a2_res:?}");
        assert_eq!(
            handle.native_primary_capture_status(lease.clone(), true).await,
            Err(NativeUnavailable::Capacity),
            "subsequent attempt install must not wipe non-clearable Capacity"
        );
        lease.finish();
        assert!(
            handle
                .resolve_native_primary(
                    lease,
                    crate::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await
                .is_ok(),
            "finished lease must still reject its installed primary_pending on disk"
        );
        let read = handle.read_native_history().await.unwrap();
        let checkpoint = read.checkpoint.expect("checkpoint should exist");
        assert!(
            checkpoint.pending_primary_keys().is_empty(),
            "attempt 2 primary must not remain Pending on disk"
        );
        token.cancel();
        worker.abort();
    }

    // Case 7: If `native_primary_capture_status(..., true)` refuses before any `Attempt` reaches
    // the actor (e.g. `STREAM_DRAIN_TIMEOUT` while `Attempt` is still in `sampler_event_rx`),
    // calling `lease.finish()` fences off a late `Attempt` so it cannot strand a `Pending` primary.
    {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle.push_user_message(ConversationItem::user(
            "late attempt fenced after early-return finish",
        ));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-cap-late-fence".into(), 1, None)
            .await
            .unwrap();
        assert_eq!(
            handle.native_primary_capture_status(lease.clone(), true).await,
            Err(NativeUnavailable::Indeterminate)
        );
        lease.finish();
        assert_eq!(
            handle
                .resolve_native_primary(
                    lease.clone(),
                    crate::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await
                .err(),
            Some(NativeUnavailable::StaleHistory)
        );
        let (mut late_attempt, _items) = fleet_attempt_and_items("cap_late_fence");
        late_attempt.attempt = 1;
        late_attempt.admitted = true;
        assert_eq!(
            handle
                .append_native_evidence(
                    "fleet-cap-late-fence".into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(late_attempt)),
                )
                .await
                .err(),
            Some(NativeUnavailable::StaleHistory),
            "late Attempt after lease.finish() must be rejected before writing Pending primary"
        );
        let read = handle.read_native_history().await.unwrap();
        assert!(
            read.checkpoint
                .as_ref()
                .is_none_or(|cp| cp.pending_primary_keys().is_empty()),
            "fenced late Attempt must never leave a Pending primary on disk"
        );
        token.cancel();
        worker.abort();
    }
}

/// Formal hold-boost finding 1: a non-admitted lease that buffered an attempt and then
/// recorded a capture failure is kept past `End` so the status query can read the failure.
/// Its buffered attempts can never be published once the lease is finished, so they must
/// not keep `native_source_unretained()` true and block compaction.
#[tokio::test]
async fn fleet_hold_boost_failed_lease_kept_past_end_does_not_strand_pending() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    {
        let disk = KpbDisk::default();
        let (_control, handle, token, worker) =
            fleet_fifo_spawn(&disk, crate::actor::NativeTimeouts::PRODUCTION);
        handle.push_user_message(ConversationItem::user("failed lease pending conflict"));
        let lease = handle
            .begin_native_primary_capture("mock".into(), "fleet-hb-pending-conflict".into(), 1, None)
            .await
            .unwrap();
        let (mut attempt1, _items1) = fleet_attempt_and_items("hb_pending_1");
        attempt1.attempt = 1;
        attempt1.admitted = false;
        handle
            .append_native_evidence(
                "fleet-hb-pending-conflict".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1)),
            )
            .await
            .unwrap();
        assert!(
            handle.native_source_unretained().await,
            "precondition: a buffered attempt is unretained source"
        );
        let (mut attempt1_diff, _items2) = fleet_attempt_and_items("hb_pending_2");
        attempt1_diff.attempt = 1;
        attempt1_diff.admitted = false;
        let conflict = handle
            .append_native_evidence(
                "fleet-hb-pending-conflict".into(),
                lease.clone(),
                NativeEvidenceEvent::Attempt(std::sync::Arc::new(attempt1_diff)),
            )
            .await;
        assert_eq!(conflict.err(), Some(NativeUnavailable::ConflictingObservation));
        let end = handle
            .append_native_evidence(
                "fleet-hb-pending-conflict".into(),
                lease.clone(),
                NativeEvidenceEvent::End,
            )
            .await;
        assert!(end.is_ok(), "End: {end:?}");
        assert_eq!(
            handle.native_primary_capture_status(lease.clone(), false).await,
            Err(NativeUnavailable::ConflictingObservation),
            "the kept lease must still report its capture failure after End"
        );
        assert!(
            !handle.native_source_unretained().await,
            "a finished failed lease's buffered attempts can never be published"
        );
        token.cancel();
        worker.abort();
    }

    // Known-bad is not driven here: a second open primary lease is refused with
    // Capacity, and the End rule does not depend on why `capture_failure` is set.
    // Under known-bad, begin returns before collecting finished leases, so a
    // stranded pending would refuse compaction until the latch clears.
}

/// PR #90 review F04 regression: when a timed-out compound rewrite did NOT land on disk,
/// `reload_after_reject_timeout` must verify the prior authority survived AND reconcile full
/// `before + tail` against disk before clearing `timed_out_rewrite`:
/// - Leg 1: missing post-timeout tail (`NotCommitted` append) is replayed and verified before
///   recovery clears.
/// - Leg 2: if the replayed tail append ALSO fails (`NotCommitted`), recovery stays failed closed
///   until a later replay actually lands on disk.
/// - Leg 3: divergent external suffix on disk keeps recovery failed closed.
/// - Leg 4: wiped or foreign authority on disk keeps recovery failed closed.
#[tokio::test]
async fn pr90_f04_non_landed_compound_reconciles_missing_tail_and_rejects_divergence_and_authority_mismatch() {
    use crate::persistence::native::{NativePrimaryDecision, history_jsonl};
    use std::sync::atomic::Ordering::SeqCst;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Helper: set up a committed gen-2 session, time out a compound compaction rewrite while
    // holding the rewrite gate on the FIFO worker, and return the held gate release handle so the
    // caller can push post-timeout tail items or mutate disk before the non-landed rewrite drains.
    async fn setup_held_compound_timeout() -> (
        FleetFifoControl,
        crate::ChatStateHandle,
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<()>,
        Vec<ConversationItem>,
        tokio::sync::oneshot::Sender<FleetGateAction>,
    ) {
        let disk = KpbDisk::default();
        let (control, handle, token, worker) = fleet_fifo_spawn(
            &disk,
            crate::actor::NativeTimeouts {
                reload_read: KPIH_SHORT_LIMIT,
                ..crate::actor::NativeTimeouts::PRODUCTION
            },
        );
        handle.push_user_message(ConversationItem::user("f04 base message"));
        let lease = fleet_commit_capture_turn(&handle, "pr90-f04-base", 1, "f04r1").await;
        handle
            .resolve_native_primary(lease, NativePrimaryDecision::Committed)
            .await
            .unwrap();
        let before_items = handle.get_conversation().await;
        let snap = crate::CompactionSnapshot::of(&before_items);

        let (entered, release) = control.arm_rewrite();
        let rw_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .install_compaction(vec![ConversationItem::user("[f04 compacted]")], snap)
                    .await
            }
        });
        entered.await.unwrap();
        assert_ne!(rw_task.await.unwrap(), crate::CompactionInstall::Installed);
        (control, handle, token, worker, before_items, release)
    }

    // Leg 1 + Leg 2: dropped post-timeout tail (`NotCommitted`); while appends keep failing,
    // recovery stays failed closed; once appends succeed, replay commits the tail and recovers.
    {
        let (control, handle, token, worker, before_items, release) =
            setup_held_compound_timeout().await;
        // While the rewrite gate is still held, append a user message whose persistence will be
        // dropped (`NotCommitted`). The pre-command reload times out against the held gate so
        // `timed_out_rewrite` stays pending while `tail` enters memory.
        control.drop_persist_messages.store(true, SeqCst);
        let tail = ConversationItem::user("f04 post-timeout user message");
        handle.push_user_message(tail.clone());
        assert_eq!(
            handle.get_conversation().await.len(),
            before_items.len() + 1,
            "precondition: tail message entered memory while rewrite was still timed out"
        );
        // Now abort the rewrite (never landed); the queued `PersistMessage(tail)` drains and is
        // dropped (`NotCommitted`), leaving disk at `before` while memory has `before + [tail]`.
        release.send(FleetGateAction::Abort).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            control.disk.history.lock().unwrap().len(),
            before_items.len(),
            "precondition: post-timeout tail missing on disk"
        );
        // Trigger reload while `drop_persist_messages` is still true -> replay also fails ->
        // must stay failed closed (`Indeterminate`) and NOT clear recovery.
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::Indeterminate),
            "Leg 2: must stay failed closed when replayed tail append also fails NotCommitted"
        );
        assert_eq!(
            control.disk.history.lock().unwrap().len(),
            before_items.len(),
            "Leg 2: tail still absent on disk"
        );

        // Now allow appends to succeed: next command replays the missing tail, verifies it on
        // disk, clears `timed_out_rewrite` + `reload_after_reject` + `unavailable`, and recovers!
        control.drop_persist_messages.store(false, SeqCst);
        let recovered = handle.read_native_history().await;
        assert!(
            recovered.is_ok(),
            "Leg 1: must recover once missing tail replay commits on disk: {recovered:?}"
        );
        let mem = handle.get_conversation().await;
        assert_eq!(mem.len(), before_items.len() + 1);
        assert_eq!(
            history_jsonl(&control.disk.history.lock().unwrap()).unwrap(),
            history_jsonl(&mem).unwrap(),
            "Leg 1: disk history must contain the replayed post-timeout tail"
        );
        token.cancel();
        worker.abort();
    }

    // Leg 3: divergent external suffix on disk after non-landed compound rewrite -> fails closed.
    {
        let (control, handle, token, worker, _before_items, release) =
            setup_held_compound_timeout().await;
        release.send(FleetGateAction::Abort).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        control
            .disk
            .history
            .lock()
            .unwrap()
            .push(ConversationItem::user("FOREIGN EXTERNAL SUFFIX"));
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::Indeterminate),
            "Leg 3: divergent suffix on disk must keep non-landed compound recovery failed closed"
        );
        token.cancel();
        worker.abort();
    }

    // Leg 4: wiped or foreign authority on disk after non-landed compound rewrite -> fails closed.
    for replacement in [
        None,
        Some(std::sync::Arc::<[u8]>::from(
            br#"{"lineage":"foreign","high_water":99}"#.to_vec(),
        )),
    ] {
        let (control, handle, token, worker, _before_items, release) =
            setup_held_compound_timeout().await;
        release.send(FleetGateAction::Abort).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        *control.authority_bytes.lock().unwrap() = replacement;
        assert_eq!(
            handle.read_native_history().await.err(),
            Some(NativeUnavailable::Indeterminate),
            "Leg 4: missing or foreign authority must keep non-landed compound recovery failed closed"
        );
        token.cancel();
        worker.abort();
    }
}

/// PR #90 review P1-1 regression: `native_rewrite_landed` must NOT return `Some(true)` for a
/// compound rewrite when `authority.json` matches `write.authority_bytes` but `chat_history.jsonl`
/// has NOT been materialized (`read.chat != rewrite.image_bytes`). It must fail closed into
/// `OutcomeUnknown` (`timed_out_rewrite`), leave memory at `before`, and adopt `after` only once
/// `read_native_reconcile` observes materialized `chat == after`.
#[tokio::test]
async fn pr90_p1_1_native_rewrite_landed_refuses_unmaterialized_compound_mirror_and_adopts_after_materialization() {
    use crate::persistence::native::{NativePrimaryDecision, history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::*;

    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    handle.push_user_message(ConversationItem::user("p1-1 base message"));
    let lease = fleet_commit_capture_turn(&handle, "pr90-p1-1-base", 1, "p11r1").await;
    handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await
        .unwrap();
    let before_items = handle.get_conversation().await;
    let snap = crate::CompactionSnapshot::of(&before_items);
    let after_items = vec![ConversationItem::user("[p1-1 compacted]")];

    // Publish ONLY `authority.json` and return `Err(Indeterminate)` immediately without
    // materializing `chat_history.jsonl`.
    let (entered, release) = control.arm_rewrite();
    let rw_task = tokio::spawn({
        let handle = handle.clone();
        let after_items = after_items.clone();
        async move { handle.install_compaction(after_items, snap).await }
    });
    entered.await.unwrap();
    release
        .send(FleetGateAction::PublishAuthorityOnlyThenErrIndeterminate)
        .unwrap();
    let install = rw_task.await.unwrap();
    assert_ne!(
        install,
        crate::CompactionInstall::Installed,
        "unmaterialized compound rewrite must NOT be reported as Installed"
    );
    assert_eq!(
        history_jsonl(&handle.get_conversation().await).unwrap(),
        history_jsonl(&before_items).unwrap(),
        "memory must stay at `before` while disk chat is still unmaterialized"
    );
    // While disk chat is still unmaterialized, reload stays failed closed.
    assert_eq!(
        handle.read_native_history().await.err(),
        Some(NativeUnavailable::Indeterminate)
    );

    // Now simulate recovery materializing `chat_history.jsonl` to `after_items` on disk.
    *disk.history.lock().unwrap() = after_items.clone();
    let recovered = handle.read_native_history().await;
    assert!(
        recovered.is_ok(),
        "once chat_history.jsonl is materialized, reload must adopt the landed rewrite: {recovered:?}"
    );
    assert_eq!(
        history_jsonl(&handle.get_conversation().await).unwrap(),
        history_jsonl(&after_items).unwrap(),
        "memory must adopt `after_items` after materialization"
    );
    token.cancel();
    worker.abort();
}

/// PR #90 review P2-1 regression: in Sub-branch A2 (`!intact` plain rewrite), `matches_now` must
/// still be enforced when a non-compound legacy authority exists on disk. Otherwise Branch B's
/// `matches_history` only validates the legacy checkpoint's prefix `[0..2]` and misses a diverged
/// item at index 3.
#[tokio::test]
async fn pr90_p2_1_not_intact_plain_with_legacy_authority_refuses_diverged_tail() {
    use crate::persistence::native::{NativePrimaryDecision, canonical_before, history_boundary, history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::*;

    // Create a non-compound legacy checkpoint covering `[0..2]`.
    let disk = KpbDisk::default();
    let (control, handle, token, worker) = fleet_fifo_spawn(
        &disk,
        crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
    );
    handle.push_user_message(ConversationItem::user("p2-1 item 0"));
    let lease = fleet_commit_capture_turn(&handle, "pr90-p2-1-gen1", 1, "p21r1").await;
    handle
        .resolve_native_primary(lease, NativePrimaryDecision::Committed)
        .await
        .unwrap();
    let mut base_items = handle.get_conversation().await;
    let covered_prefix = base_items.len();
    assert!(covered_prefix >= 2, "precondition: legacy gen covers prefix");
    let legacy_auth = control.authority_bytes.lock().unwrap().clone().unwrap();
    token.cancel();
    worker.abort();

    // Disk chat has `[0..covered_prefix + 2]`; memory mutates the final tail item (`!intact`,
    // while `[0..covered_prefix]` stays identical so Branch B's `matches_history` would pass).
    base_items.push(ConversationItem::user("p2-1 tail item a"));
    base_items.push(ConversationItem::user("p2-1 tail item b ON DISK"));
    *disk.history.lock().unwrap() = base_items.clone();
    let mut mutated_mem = base_items.clone();
    let tail_idx = mutated_mem.len() - 1;
    mutated_mem[tail_idx] = ConversationItem::user("p2-1 tail item b MUTATED IN MEMORY");

    let (control2, persistence2, worker2) = FleetFifoControl::new(disk.clone());
    *control2.authority_bytes.lock().unwrap() = Some(legacy_auth);
    let (_tx, rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: super::state::ChatState::new(mutated_mem, test_config()),
        pruning_config: Default::default(),
        persistence: Box::new(persistence2),
        cmd_rx: rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        actor_nonce: 1,
        native_timeouts: crate::actor::NativeTimeouts {
            reload_read: KPIH_SHORT_LIMIT,
            ..crate::actor::NativeTimeouts::PRODUCTION
        },
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
    };
    actor.state.native.lineage = Some("mock".into());
    actor.state.native.checkpoint = None;
    actor.state.native.unavailable = Some(NativeUnavailable::Indeterminate);
    actor.state.native.unavailable_clearable = true;
    actor.state.native.reload_after_reject = true;
    let after = vec![ConversationItem::user("[p2-1 plain compacted]")];
    actor.state.native.timed_out_rewrite = Some(crate::persistence::native::NativeTimedOutRewrite {
        intent: crate::persistence::native::NativeRewriteIntent {
            kind: "compaction",
            base_len: base_items.len(),
            base_boundary: history_boundary(&base_items).unwrap(),
            image: after.clone(),
            compaction: true,
            reseed: true,
            strip_backup: false,
        },
        before_len: base_items.len(),
        before_boundary: Some(history_boundary(&base_items).unwrap()),
        after: after.clone(),
        rewrite: crate::persistence::native::NativeHistoryRewrite {
            before: canonical_before(&base_items).unwrap(),
            image_bytes: history_jsonl(&after).unwrap().into(),
            pre_strip_backup: false,
            write: None,
        },
    });

    actor.reload_after_reject_timeout().await;
    assert!(
        actor.state.native.timed_out_rewrite.is_some(),
        "P2-1: !intact with legacy authority on disk and diverged tail must keep timed_out_rewrite"
    );
    assert!(
        actor.state.native.reload_after_reject,
        "P2-1: must keep reload_after_reject=true when tail item diverged"
    );
    assert_eq!(
        actor.state.native.unavailable,
        Some(NativeUnavailable::Indeterminate),
        "P2-1: must stay failed closed when tail item diverged"
    );
    worker2.abort();
}
