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
async fn sampled_compaction_rejects_new_tail_new_binding_and_cancel_without_publishing() {
    let mut h = TestHarness::with_conversation(vec![ConversationItem::user("source")]);
    let replacement = || vec![ConversationItem::assistant("stale summary")];
    let (opening, items) = h.handle.capture_turn_history().await.unwrap();
    let snapshot = crate::CompactionSnapshot::of(&items);
    h.handle.push_user_message(ConversationItem::user("interjection"));
    let token = tokio_util::sync::CancellationToken::new();
    assert_eq!(h.handle.install_compaction_at(
        replacement(), snapshot, opening.head, token.clone()
    ).await, crate::CompactionInstall::PrefixChanged);

    let (next, items) = h.handle.capture_turn_history().await.unwrap();
    let snapshot = crate::CompactionSnapshot::of(&items);
    h.handle.update_sampling_config(next.binding.config);
    assert_eq!(h.handle.install_compaction_at(
        replacement(), snapshot.clone(), next.head, token.clone()
    ).await, crate::CompactionInstall::OwnerChanged);
    let current = h.handle.capture_turn_snapshot().await.unwrap();
    token.cancel();
    assert_eq!(h.handle.install_compaction_at(
        replacement(), snapshot, current.head, token
    ).await, crate::CompactionInstall::NotAcked);
    assert_eq!(
        serde_json::to_value(h.handle.get_conversation().await).unwrap(),
        serde_json::to_value(items).unwrap()
    );
    assert_eq!(h.drain_persistence().len(), 1);
}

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
async fn review_2a_prompt_rewrites_outpace_history_and_skip_noops() {
    use xai_grok_sampling_types::{HistoryProjector, ReplayPlan};

    let mut items = vec![
        ConversationItem::system("old"),
        ConversationItem::user("hi"),
        ConversationItem::assistant("answer"),
    ];
    HistoryProjector::prefix_rewritten(&mut items, 7);
    let h = TestHarness::with_conversation(items);
    assert_eq!(h.handle.replace_system_head("new").await, Some(true));
    let (_, history) = h.handle.capture_turn_history().await.unwrap();
    assert_eq!(ReplayPlan::capture(&history).watermark(), 8);

    assert_eq!(h.handle.replace_system_head_guarded("new\n").await, Some(false));
    let (_, history) = h.handle.capture_turn_history().await.unwrap();
    assert_eq!(ReplayPlan::capture(&history).watermark(), 8);
    assert_eq!(h.handle.replace_system_head_guarded("other").await, Some(true));
    let (_, history) = h.handle.capture_turn_history().await.unwrap();
    assert_eq!(ReplayPlan::capture(&history).watermark(), 9);

    for _ in 0..2 {
        let request = h.handle.build_request(
            vec![],
            Some("<memory-context>remember</memory-context>".into()),
            true,
            None,
            "c".into(),
            "r".into(),
        ).await.unwrap();
        assert_eq!(ReplayPlan::capture(&request.items).watermark(), 10);
        let (_, history) = h.handle.capture_turn_history().await.unwrap();
        assert_eq!(ReplayPlan::capture(&history).watermark(), 10);
    }
}

#[tokio::test]
async fn review_2a_clearing_a_switch_override_changes_the_effective_prompt() {
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("canonical"),
        ConversationItem::assistant("answer"),
    ]);
    let snapshot = h.handle.capture_turn_snapshot().await.unwrap();
    let binding = snapshot.binding.clone();
    assert!(matches!(
        h.handle.publish_turn_binding(snapshot, 1, binding, Some("override".into())).await,
        Some(crate::SwitchInstall::Installed)
    ));
    assert_eq!(h.handle.replace_system_head_guarded("canonical").await, Some(false));
    let (snapshot, history) = h.handle.capture_turn_history().await.unwrap();
    assert_eq!(snapshot.system_prompt.as_deref(), Some("canonical"));
    assert_eq!(xai_grok_sampling_types::ReplayPlan::capture(&history).watermark(), 2);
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
async fn memory_is_frozen_on_acceptance_and_a_stale_pin_cannot_restore_revoked_data() {
    use crate::conversation_util::{is_memory_delta, memory_context};
    use xai_grok_sampling_types::SyntheticReason;
    const FROZEN: &str = "<memory-context>\nempty at first admission\n</memory-context>";
    let h = TestHarness::with_conversation(vec![
        ConversationItem::system("instructions"),
        ConversationItem::user("<memory-context>lookalike</memory-context>"),
    ]);
    let handle = &h.handle;
    let opened = handle.capture_turn_snapshot().await.unwrap();
    assert!(
        handle
            .accept_memory_update(opened.head, ConversationItem::system(FROZEN))
            .await
    );
    assert!(
        !handle
            .accept_memory_update(opened.head, ConversationItem::system(FROZEN))
            .await
    );
    let request = handle
        .build_request(
            vec![],
            Some("<memory-context>\nregenerated\n</memory-context>".into()),
            true,
            None,
            "session".into(),
            "retry".into(),
        )
        .await
        .unwrap();
    assert_eq!(memory_context(&request.items), Some(FROZEN));
    let current = handle.capture_turn_snapshot().await.unwrap();
    let binding = current.binding.clone();
    assert_eq!(
        handle
            .publish_turn_binding(current, 1, binding, Some("new instructions".into()))
            .await,
        Some(crate::SwitchInstall::Installed),
    );
    let (switched, history) = handle.capture_turn_history().await.unwrap();
    assert_eq!(memory_context(&history), Some(FROZEN));
    assert_eq!(
        history[0].text_content(),
        format!("new instructions\n\n{FROZEN}")
    );

    let mut delta = ConversationItem::user("<memory-delta>\n[]\n</memory-delta>");
    if let ConversationItem::User(user) = &mut delta {
        user.synthetic_reason = SyntheticReason::MemoryDelta;
    }
    assert!(
        !handle
            .accept_memory_update(opened.head, delta.clone())
            .await
    );
    assert!(
        handle
            .accept_memory_update(switched.head, delta.clone())
            .await
    );
    assert!(
        !handle
            .accept_memory_update(switched.head, delta.clone())
            .await
    );
    let history = handle.get_conversation().await;
    assert_eq!(
        history.iter().filter(|item| is_memory_delta(item)).count(),
        1
    );
    handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
        xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: "pending".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        },
    ]));
    let pending = handle.capture_turn_snapshot().await.unwrap();
    assert!(!handle.accept_memory_update(pending.head, delta).await);
    assert!(handle.has_dangling_tool_calls().await);
    handle.revoke_memory_context().await;
    let (request, _, _) = handle
        .build_pinned_conversation(
            &switched,
            None,
            crate::NativeToolCandidates::builtins_only(Vec::new()),
            None,
            true,
            None,
            "session".into(),
            "after-revocation".into(),
        )
        .await
        .unwrap();
    assert_eq!(request.items[0].text_content(), "new instructions");
    assert!(memory_context(&request.items).is_none());
    assert!(!request.items.iter().any(is_memory_delta));
    assert!(
        request
            .items
            .iter()
            .any(|item| item.text_content().contains("lookalike"))
    );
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
            replay: None,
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
            replay: None,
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
            replay: None,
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
                replay: None,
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
                replay: None,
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
                replay: None,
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
    let before = h.handle.get_conversation().await;
    let route = az_strict_responses_route();
    let projected = xai_grok_sampling_types::conversation::projection::project_switch_history(
        &before, "gpt-5.5", route.boundary(), None, &route,
    );
    assert_eq!(discovery_half_count(&projected.items), 2);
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

#[tokio::test]
async fn switch_projection_watermark_advances_only_for_changed_prompts_and_survives_append() {
    use xai_grok_sampling_types::{HistoryProjector, ReplayPlan};
    let mut canonical = vec![
        ConversationItem::system("first"),
        ConversationItem::user("question"),
        ConversationItem::assistant("answer"),
    ];
    HistoryProjector::prefix_rewritten(&mut canonical, 9);
    let harness = TestHarness::with_conversation(canonical.clone());
    let handle = &harness.handle;
    for (generation, prompt, sequence) in [(1, "second", 10), (2, "second", 10), (3, "first", 11)] {
        let expected = handle.capture_turn_snapshot().await.unwrap();
        let binding = expected.binding.clone();
        assert_eq!(
            handle.publish_turn_binding(expected, generation, binding, Some(prompt.into())).await,
            Some(crate::SwitchInstall::Installed)
        );
        let (_, projected) = handle.capture_turn_history().await.unwrap();
        assert_eq!(ReplayPlan::capture(&projected).watermark(), sequence);
        assert_eq!(
            serde_json::to_vec(&canonical).unwrap(),
            serde_json::to_vec(&handle.get_conversation().await).unwrap(),
        );
    }
    let head = handle.capture_turn_snapshot().await.unwrap().head;
    handle.push_attempt_response(
        vec![ConversationItem::assistant("new answer")], true, head,
        tokio_util::sync::CancellationToken::new(),
    ).await.unwrap();
    let persisted = handle.get_conversation().await;
    assert_eq!(ReplayPlan::capture(&persisted).watermark(), 11);
    assert_eq!(ReplayPlan::capture(persisted.get(..canonical.len()).unwrap()).watermark(), 9);
}

#[tokio::test]
async fn deferred_search_acknowledgement_requires_the_sampled_head_and_a_live_turn() {
    use xai_grok_sampling_types::{
        ConversationRequest, ToolExposure, ToolSpec, conversation::tool_search::ToolSearchItem,
    };
    for (changed, stopped) in [(true, false), (false, true), (false, false)] {
        let harness = TestHarness::with_conversation(vec![ConversationItem::user("weather")]);
        let handle = &harness.handle;
        let head = handle.capture_turn_snapshot().await.unwrap().head;
        let stop = tokio_util::sync::CancellationToken::new();
        if changed {
            handle.push_model_output(ConversationItem::assistant("another response"));
        }
        if stopped {
            stop.cancel();
        }
        let mut request = ConversationRequest::default();
        request.tools.push(ToolSpec {
            name: "forecast".into(),
            namespace: None,
            exposure: ToolExposure::Deferred,
            description: Some("weather".into()),
            parameters: serde_json::json!({"type":"object","properties":{}}),
        });
        let call = ToolSearchItem::search_call("search", "weather", Some(1)).with_instance(2);
        let result = request.deferred_answer(&call, ["forecast"]);
        let accepted = handle.push_attempt_response_status(
            vec![
                ConversationItem::Discovery { item: call },
                ConversationItem::Discovery { item: result },
            ],
            true,
            head,
            stop,
        ).await.expect("the live actor must acknowledge either decision");
        assert_eq!(accepted, !changed && !stopped);
        let history = handle.get_conversation().await;
        assert_eq!(history.len(), head.item_count + usize::from(changed) + 2 * usize::from(accepted));
        let bytes = serde_json::to_vec(&history).unwrap();
        request.items = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.visible_deferred_tools().contains("forecast"), accepted);
        if accepted {
            let text = String::from_utf8(bytes).unwrap();
            assert_eq!(text.matches("tool-search-v1 ").count(), 2);
            assert!(!text.contains("properties"));
        }
    }
}

#[tokio::test]
async fn switch_projection_overlay_acceptance_checks_head_and_stop_once_per_response() {
    use xai_grok_sampling_types::{ReplayPlan, ReplayWire};
    for (changed, stopped) in [(true, false), (false, true), (false, false)] {
        let harness = TestHarness::with_conversation(vec![ConversationItem::user("question")]);
        let handle = &harness.handle;
        let head = handle.capture_turn_snapshot().await.unwrap().head;
        let stop = tokio_util::sync::CancellationToken::new();
        if changed {
            handle.push_model_output(ConversationItem::assistant("different head"));
        }
        if stopped {
            stop.cancel();
        }
        let mut answer = ConversationItem::assistant("accepted");
        let ConversationItem::Assistant(assistant) = &mut answer else {
            unreachable!()
        };
        assistant.replay = Some(
            serde_json::from_value(serde_json::json!({
                "rejected_image": "fingerprint",
                "overlay": {"committed": [{
                    "block_hash": "digest",
                    "target_affinity": {
                        "provider_id": "provider", "wire": ReplayWire::Messages,
                        "endpoint_origin": "https://api.example.com", "wire_model_id": "model",
                        "account_scope": "scope", "enc_affinity_pin": "unset",
                        "responses_framing": "default", "thinking_enabled": true,
                        "replay_affecting_betas": []
                    }
                }]}
            }))
            .unwrap(),
        );
        handle
            .push_attempt_response(
                vec![ConversationItem::assistant("same response"), answer],
                true,
                head,
                stop,
            )
            .await
            .unwrap();
        let history = handle.get_conversation().await;
        let plan = ReplayPlan::capture(&history);
        assert_eq!(
            plan.overlay.committed().len(),
            usize::from(!changed && !stopped)
        );
        let Some(ConversationItem::Assistant(accepted)) = history.last() else {
            unreachable!()
        };
        assert_eq!(
            accepted.replay.as_ref().unwrap().rejected_image.is_some(),
            !changed && !stopped
        );
        assert_eq!(history.len(), head.item_count + usize::from(changed) + 2);
    }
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

    let (_, history) = h.handle.capture_turn_history().await.unwrap();
    let conv = xai_grok_sampling_types::conversation::projection::project_switch_history(
        &history, "glm-5.2", route.boundary(), None, &route,
    ).items;
    assert_eq!(h.handle.get_conversation().await.len(), 3);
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
    let (_, history) = h.handle.capture_turn_history().await.unwrap();
    let _ = xai_grok_sampling_types::conversation::projection::project_switch_history(
        &history, DECLINING_ROW, route.boundary(), None, &route,
    );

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
            route: None,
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
        crate::NativeToolCandidates::builtins_only(tools.clone()),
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
            crate::NativeToolCandidates::builtins_only(tools),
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
                        candidates,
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
                crate::NativeToolCandidates::builtins_only(bound_build_specs()),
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
        crate::NativeToolCandidates::builtins_only(Vec::new()),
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
    use xai_grok_sampling_types::{SearchAdmission, ToolExposure};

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
            // Each client row retains the permission-filtered registry. Only
            // the outbound projection decides which schemas are visible.
            selected.extend(mcp.iter().cloned().map(|mut tool| {
                tool.exposure = ToolExposure::Deferred;
                tool
            }));
            let (request, binding) = h
                .handle
                .build_request_with_binding(
                    candidates,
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
                bound_candidate_payload(&[], &mcp),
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
                has_searchable_tools: true,
            }),
            "the client registry is searchable before schema projection",
        );
        assert_eq!(request.tools.len(), mcp.len());
        assert!(
            request
                .tools
                .iter()
                .all(|tool| tool.exposure == xai_grok_sampling_types::ToolExposure::Deferred)
        );
        let mut projected = request.clone();
        projected.project_deferred_tools(&row.config.api_backend, false, false, false);
        assert!(
            projected
                .tools
                .iter()
                .all(|tool| mcp.iter().all(|entry| entry.name != tool.name))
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
                    crate::NativeToolCandidates::builtins_only(tools.clone()),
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
    crate::NativeToolCandidates::with_mcp_membership(specs, membership)
        .with_catalog_generation(generation)
}

fn f2_notices(events: &[ChatStateEvent]) -> Vec<&ChatStateEvent> {
    events
        .iter()
        .filter(|event| matches!(event, ChatStateEvent::McpToolRegistrationFailed { .. }))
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
    for name in [over_budget.as_str(), "crm__list"] {
        assert!(request.tools.iter().any(|tool| tool.name == name
            && tool.exposure == xai_grok_sampling_types::ToolExposure::Deferred));
    }
    let mut projected = request.clone();
    projected.project_deferred_tools(&ApiBackend::Responses, false, false, false);
    assert!(
        projected
            .tools
            .iter()
            .all(|tool| tool.name != over_budget && tool.name != "crm__list")
    );
    assert!(request.tools.iter().any(|tool| tool.name == "search_tool"));
    assert!(request.tools.iter().any(|tool| tool.name == "use_tool"));
    assert!(f2_notices(&harness.drain_events()).is_empty());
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
                    if let ContentBlock::Text { text, .. } = block
                        && text.contains(needle)
                    {
                        return true;
                    }
                }
            }
            MessageContent::Text(_) => {}
        }
    }
    false
}

fn f3_assert_history_keeps(conv: &[ConversationItem], id: &str) {
    assert_eq!(
        f3_history_server_tool_use_ids(conv),
        vec![id.to_owned()],
        "stored history is untouched; the drop is encoder-only: {conv:?}"
    );
}
#[tokio::test]
async fn unpaired_server_search_is_sent_as_text() {
    let item = ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "server_tool_use",
            "id": "srvtoolu_f3_summary",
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

    f3_assert_history_keeps(&h.handle.get_conversation().await, "srvtoolu_f3_summary");
    let request = h
        .handle
        .build_request(vec![], None, false, None, "c".into(), "r".into())
        .await
        .unwrap();
    let wire = xai_grok_sampling_types::conversation::build_messages_request(&request);
    assert!(
        f3_wire_server_tool_use_ids(&wire).is_empty(),
        "The encoder does not emit a raw ServerToolUse block: {wire:?}"
    );
    assert!(
        f3_wire_has_text(&wire, "[tool_search] \"invoice tools\""),
        "The encoder must still send the [tool_search] text summary: {wire:?}"
    );
    assert!(
        f3_wire_has_text(&wire, "never mind, just list files"),
        "the following user text still rides: {wire:?}"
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
            PersistenceRecord::ReplaceHistory(items) => disk = items.clone(),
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
/// and every encoder carries c1 once.
#[tokio::test]
async fn r3_c18_load_heals_saved_duplicates() {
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

/// A user-message batch drops a late tool result while retaining the peer note.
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

#[derive(Clone, Default)]
struct CheckedStore {
    history: std::sync::Arc<std::sync::Mutex<Vec<ConversationItem>>>,
    fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CheckedStore {
    fn matches(&self, history: &[ConversationItem]) -> bool {
        CompactionSnapshot::of(history).matches(&self.history.lock().unwrap())
    }

    fn actor(&self) -> ChatStateActor {
        let (events, _) = mpsc::unbounded_channel();
        ChatStateActor::embedded(
            Vec::new(),
            test_config(),
            Default::default(),
            Box::new(self.clone()),
            events,
        )
    }
}

impl crate::ChatPersistence for CheckedStore {
    fn persist_message(&mut self, item: &ConversationItem) {
        self.history.lock().unwrap().push(item.clone());
    }
    fn persist_working_directory_switch_and_ack(
        &mut self,
        _item: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<StrictAppendAck, crate::StrictAppendError>> {
        panic!("unexpected switch")
    }
    fn replace_history(&mut self, _: &[ConversationItem]) {
        panic!("unguarded replacement")
    }
    fn flush(&mut self) {}
    fn acked_history_rewrites(&self) -> bool {
        true
    }

    fn persist_history_rewrite_and_ack(
        &mut self,
        expected: CompactionSnapshot,
        items: Vec<ConversationItem>,
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut history = self.history.lock().unwrap();
        let result =
            if expected.matches(&history) && !self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                *history = items;
                Ok(())
            } else {
                Err(std::io::Error::other("rewrite refused"))
            };
        let _ = tx.send(result);
        rx
    }

    fn persist_attempt_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let result = if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            Err(std::io::Error::other("attempt refused"))
        } else {
            self.history.lock().unwrap().extend_from_slice(items);
            Ok(())
        };
        let _ = tx.send(result);
        rx
    }
}

#[tokio::test]
async fn checked_rewrite_refuses_stale_history_and_installs_only_after_ack() {
    use std::sync::atomic::Ordering::SeqCst;
    let disk = CheckedStore::default();
    let mut actor = disk.actor();
    actor.push_message(ConversationItem::user("before"));
    let before = CompactionSnapshot::of(&actor.state.conversation);
    let after = vec![ConversationItem::user("after")];
    disk.fail.store(true, SeqCst);
    actor.replace_conversation(after.clone(), true);
    assert!(!actor.settle_history_rewrite().await);
    assert!(before.matches(&actor.state.conversation));
    assert!(disk.matches(&actor.state.conversation));
    disk.fail.store(false, SeqCst);
    *disk.history.lock().unwrap() = vec![ConversationItem::user("same count, changed content")];
    actor.replace_conversation_guarded(after.clone());
    assert!(!actor.settle_history_rewrite().await);
    assert!(before.matches(&actor.state.conversation));
    *disk.history.lock().unwrap() = actor.state.conversation.clone();
    actor.replace_conversation(after.clone(), true);
    assert!(before.matches(&actor.state.conversation));
    assert!(actor.settle_history_rewrite().await);
    assert!(disk.matches(&after));
    assert!(disk.matches(&actor.state.conversation));
}

#[tokio::test]
async fn discovery_and_intents_install_once_after_a_successful_commit() {
    use std::sync::atomic::Ordering::SeqCst;
    let disk = CheckedStore::default();
    let mut actor = disk.actor();
    let items = vec![discovery_call_item(), discovery_output_item(), r3_call()];
    let head = actor.turn_head();
    for fail in [true, false] {
        disk.fail.store(fail, SeqCst);
        let (reply, result) = tokio::sync::oneshot::channel();
        actor
            .dispatch_embedded(crate::commands::ChatStateCommand::PushAttemptResponse {
                items: items.clone(),
                usage_reported: true,
                head,
                stop: tokio_util::sync::CancellationToken::new(),
                reply,
            })
            .await;
        assert_eq!(result.await.unwrap(), !fail);
        assert!(disk.matches(&actor.state.conversation));
        if fail {
            assert_eq!(actor.turn_head(), head);
            assert!(actor.state.conversation.is_empty());
        } else {
            assert!(disk.matches(&items));
        }
    }
}

fn pending_actor() -> (ChatStateActor, CheckedStore) {
    let disk = CheckedStore::default();
    let mut actor = disk.actor();
    actor.push_message(ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
            serde_json::json!({"type":"server_tool_use","id":"s1","name":"tool_search_tool_regex","input":{"query":"lookup"}})
        ).unwrap()
    });
    actor.push_message(ConversationItem::assistant_tool_calls(vec![
        kp_race_call("c1"),
        kp_race_call("c2"),
    ]));
    (actor, disk)
}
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
            expected: None,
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
    let (mut actor, _) = pending_actor();
    let history_len = actor.state.conversation.len();
    actor.push_tool_result(ConversationItem::tool_result(
        "c1",
        "kp-race result after the history read",
    ));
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

/// The pending search and its client result both survive the checked replacement.
#[tokio::test]
async fn kp_race_result_between_retention_read_and_checked_replace_survives() {
    let (mut actor, disk) = pending_actor();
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
    assert!(disk.matches(&actor.state.conversation));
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

/// A carried result stays next to its assistant before the summary.
#[tokio::test]
async fn kp_race_carried_result_goes_after_its_group_before_the_summary_on_the_checked_path() {
    let (mut actor, disk) = pending_actor();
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
    assert!(disk.matches(&actor.state.conversation));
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
/// that keeps a live pending group. The rewrite installs and the call and result survive.
#[tokio::test]
async fn kp_race_new_tool_call_in_the_window_survives_the_checked_replace() {
    let (mut actor, disk) = pending_actor();
    let (retained, snapshot) = kp_race_retention_read(&mut actor).await;
    let mut image = vec![ConversationItem::user("kp-race summary")];
    image.extend(retained);
    actor.push_message(ConversationItem::assistant_tool_calls(vec![kp_race_call(
        "c9",
    )]));
    actor.push_tool_result(ConversationItem::tool_result("c9", "window c9"));
    assert!(
        kp_race_replace(&mut actor, image, snapshot).await,
        "the compaction did not install"
    );
    let ids = kp_race_result_ids(&actor.state.conversation);
    assert_eq!(
        ids,
        vec!["c9".to_string()],
        "the window's call or result was dropped by the replace"
    );
    assert!(disk.matches(&actor.state.conversation));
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

#[path = "sonnet_dropped_pair_tests.rs"]
mod sonnet_dropped_pair;

#[tokio::test]
async fn rewind_waits_for_storage_before_moving_the_prompt_index() {
    use std::sync::atomic::Ordering::SeqCst;
    let disk = CheckedStore::default();
    let mut actor = disk.actor();
    actor.push_message(ConversationItem::user("first"));
    actor.push_message(ConversationItem::user("second"));
    actor.state.prompt_index = 2;
    actor.state.prompt_texts = vec!["first".into(), "second".into()];
    let head = actor.turn_head();
    disk.fail.store(true, SeqCst);
    assert!(!actor.truncate_to_prompt_index(1).await);
    assert_eq!(actor.state.prompt_index, 2);
    assert_eq!(actor.turn_head(), head);
    assert_eq!(actor.state.prompt_texts.len(), 2);
    assert!(disk.matches(&actor.state.conversation));
    disk.fail.store(false, SeqCst);
    assert!(actor.truncate_to_prompt_index(1).await);
    assert_eq!(actor.state.prompt_index, 1);
    assert_eq!(actor.state.prompt_texts, vec!["first"]);
    assert!(disk.matches(&actor.state.conversation));
    assert_eq!(actor.state.conversation.len(), 1);
}
