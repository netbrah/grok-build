//! Count cycles only after the conversation owner accepts every answer in a sampling step.

use super::turn::{
    MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS, MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS,
    MAX_CONSECUTIVE_TRUE_NOOPS, NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS,
    NUDGE_AFTER_IDENTICAL_TOOL_CALLS, execution_tool_name,
};
use super::{ConversationItem, SessionActor, acp};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use xai_chat_state::commands::ToolCallPosition;
use xai_grok_sampling_types::conversation::ToolCall;
use xai_grok_sampling_types::conversation::tool_search::{
    ToolSearchKind, ToolSearchStatus, partner_indices,
};

type Fingerprint = [u8; 32];

fn fingerprint(domain: &[u8], fields: &[&[u8]]) -> Fingerprint {
    let mut hash = Sha256::new();
    hash.update(b"grok.loop.v1");
    for field in std::iter::once(domain).chain(fields.iter().copied()) {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

fn canonical(mut value: serde_json::Value) -> Fingerprint {
    value.sort_all_objects();
    fingerprint(b"json", &[value.to_string().as_bytes()])
}

fn arguments(raw: &str) -> Fingerprint {
    serde_json::from_str(raw)
        .map(canonical)
        .unwrap_or_else(|_| fingerprint(b"raw", &[raw.trim().as_bytes()]))
}

fn pair(namespace: &str, name: &str, args: Fingerprint, result: Fingerprint) -> Fingerprint {
    let call = fingerprint(b"call", &[namespace.as_bytes(), name.as_bytes(), &args]);
    fingerprint(b"pair", &[&call, &result])
}

fn group(domain: &[u8], pairs: &[Fingerprint]) -> Fingerprint {
    fingerprint(domain, &[pairs.as_flattened()])
}

/// Reuse the protocol's one-to-one pairing, including ordered client and hosted searches.
/// Generated envelope IDs never enter the digest. Preserve nested provider content verbatim.
fn search_pairs(items: &[ConversationItem]) -> Option<Vec<Fingerprint>> {
    let searches: Vec<_> = items
        .iter()
        .filter_map(ConversationItem::discovery)
        .cloned()
        .collect();
    let mut partners = partner_indices(&searches);
    // Hosted Responses searches have no join key. Follow the protocol's
    // FIFO ordering for complete server pairs only. A client answer needs a key.
    let mut hosted = VecDeque::new();
    for (index, item) in searches.iter().enumerate() {
        if item.call_id().is_some() {
            continue;
        }
        if !item.is_server_executed() {
            return None;
        }
        match (item.kind(), item.status()) {
            (ToolSearchKind::Call, ToolSearchStatus::Completed) => hosted.push_back(index),
            (ToolSearchKind::Output, ToolSearchStatus::Completed | ToolSearchStatus::Error) => {
                let call = hosted.pop_front()?;
                *partners.get_mut(call)? = Some(index);
                *partners.get_mut(index)? = Some(call);
            }
            _ => return None,
        }
    }
    let mut pairs = Vec::new();
    for (index, partner) in partners.into_iter().enumerate() {
        let other = partner?;
        if other < index {
            continue;
        }
        let call = searches.get(index)?.raw();
        let name = call
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("tool_search");
        let input = call.get("arguments").or_else(|| call.get("input"))?;
        let args = match input.as_str() {
            Some(raw) => arguments(raw),
            None => canonical(input.clone()),
        };
        let mut answer = searches.get(other)?.raw().clone();
        let envelope = answer.as_object_mut()?;
        for generated in ["call_id", "id", "tool_use_id"] {
            envelope.remove(generated);
        }
        pairs.push(pair("discovery", name, args, canonical(answer)));
    }
    Some(pairs)
}

struct PendingCall {
    call: ToolCall,
    answer: Option<Fingerprint>,
}

struct Batch {
    branch: u64,
    entry: usize,
    calls: Vec<PendingCall>,
    // The dispatcher declares parallel groups before polling them. A serial
    // answer occupies its own group in execution order.
    groups: Vec<Vec<usize>>,
    searches: Option<Vec<Fingerprint>>,
    has_error: bool,
    single_effect: Option<Fingerprint>,
    storage_failed: bool,
}

impl Batch {
    fn position(&self, id: &str) -> Option<ToolCallPosition> {
        let ordinal = self
            .calls
            .iter()
            .position(|pending| pending.call.id.as_ref() == id)?;
        Some(ToolCallPosition {
            branch: self.branch,
            entry: self.entry,
            ordinal,
        })
    }

    fn accept(&mut self, ordinal: usize, name: Option<&str>, result: Fingerprint, is_error: bool) {
        let Some(pending) = self.calls.get_mut(ordinal) else {
            return;
        };
        if pending.answer.is_some() {
            return;
        }
        let call = &pending.call;
        let name = name
            .map(str::to_owned)
            .unwrap_or_else(|| execution_tool_name(call.namespace.as_deref(), &call.name));
        pending.answer = Some(pair(
            call.namespace.as_deref().unwrap_or_default(),
            &name,
            arguments(&call.arguments),
            fingerprint(b"answer", &[&[u8::from(is_error)], &result]),
        ));
        self.has_error |= is_error;
        if self.calls.len() == 1 {
            self.single_effect = Some(result);
        }
        if !self.groups.iter().any(|group| group.contains(&ordinal)) {
            self.groups.push(vec![ordinal]);
        }
    }

    fn completed(&self, kind: StepKind) -> Option<Step> {
        let mut parts = self.searches.clone()?;
        let has_search = !parts.is_empty();
        if self.calls.iter().any(|call| call.answer.is_none()) {
            return None;
        }
        for ordinals in &self.groups {
            let mut pairs = ordinals
                .iter()
                .map(|&ordinal| self.calls.get(ordinal)?.answer)
                .collect::<Option<Vec<_>>>()?;
            pairs.sort_unstable();
            parts.push(group(b"dispatch", &pairs));
        }
        if parts.is_empty() {
            return None;
        }
        let kind = if has_search || (kind == StepKind::TrueNoop && self.has_error) {
            StepKind::Ordinary
        } else {
            kind
        };
        Some(Step {
            digest: group(b"step", &parts),
            noop_effect: self.single_effect.filter(|_| kind == StepKind::TrueNoop),
            kind,
        })
    }
}

/// This scope ends with the dispatch future. A dropped or cancelled batch
/// cannot deliver any of its answers into a later step.
pub(super) struct PendingStep(Rc<RefCell<Batch>>);

tokio::task_local! {
    static CURRENT_BATCH: Rc<RefCell<Batch>>;
}

impl PendingStep {
    pub(super) fn new(head: xai_chat_state::TurnHead, items: &[ConversationItem]) -> Self {
        let assistant = items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(offset, item)| match item {
                ConversationItem::Assistant(message) => {
                    Some((head.item_count + offset, &message.tool_calls))
                }
                _ => None,
            });
        let (entry, calls) = assistant.map_or((head.item_count, Vec::new()), |(entry, calls)| {
            let calls = calls
                .iter()
                .cloned()
                .map(|call| PendingCall { call, answer: None })
                .collect();
            (entry, calls)
        });
        Self(Rc::new(RefCell::new(Batch {
            branch: head.branch,
            entry,
            calls,
            groups: Vec::new(),
            searches: search_pairs(items),
            storage_failed: false,
            has_error: false,
            single_effect: None,
        })))
    }

    pub(super) async fn scope<F: Future>(&self, future: F) -> F::Output {
        CURRENT_BATCH.scope(self.0.clone(), future).await
    }
}

impl SessionActor {
    pub(super) fn mark_parallel_tool_calls<'a>(&self, ids: impl Iterator<Item = &'a str>) {
        let _ = CURRENT_BATCH.try_with(|batch| {
            let mut batch = batch.borrow_mut();
            let ordinals: Vec<_> = ids
                .filter_map(|id| batch.position(id).map(|p| p.ordinal))
                .collect();
            if ordinals.len() > 1 {
                batch.groups.push(ordinals);
            }
        });
    }

    pub(super) async fn accept_tool_result(
        &self,
        call_id: &str,
        effective_name: Option<&str>,
        result: Fingerprint,
        item: ConversationItem,
    ) {
        let ticket = self.compaction.cancel.ticket();
        if !ticket.is_current() {
            return;
        }
        let position = match CURRENT_BATCH.try_with(|batch| batch.borrow().position(call_id)) {
            Ok(Some(position)) => position,
            Ok(None) => return,
            Err(_) => {
                // Direct invocations outside the sampling loop have no step to observe.
                self.chat_state_handle.push_tool_result(item);
                return;
            }
        };
        let is_error = matches!(&item, ConversationItem::ToolResult(tool) if tool.is_error);
        let accepted = self
            .chat_state_handle
            .accept_tool_result(item, position, Box::new(ticket))
            .await;
        CURRENT_BATCH.with(|batch| match accepted {
            Ok(true) => {
                batch
                    .borrow_mut()
                    .accept(position.ordinal, effective_name, result, is_error)
            }
            Ok(false) => {}
            Err(_) => batch.borrow_mut().storage_failed = true,
        });
    }

    pub(super) async fn accept_structured_output(&self, item: ConversationItem) {
        if let ConversationItem::ToolResult(result) = &item {
            let id = result.tool_call_id.clone();
            let digest = fingerprint(b"structured-output", &[result.content.as_bytes()]);
            self.accept_tool_result(&id, None, digest, item).await;
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StepKind {
    #[default]
    Ordinary,
    ReadOrPlan,
    TrueNoop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Step {
    digest: Fingerprint,
    // Varying shell descriptions cannot disguise four successful `true` calls.
    // A changed result still counts as progress.
    noop_effect: Option<Fingerprint>,
    kind: StepKind,
}

const MAX_PERIOD: usize = 4;
const HISTORY: usize = MAX_PERIOD * MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS as usize;

#[derive(Default)]
pub(super) struct LoopGuard {
    branch: Option<u64>,
    history: VecDeque<Step>,
    pub(super) tool_name: String,
    pub(super) run_len: u32,
    pub(super) period: usize,
    kind: StepKind,
    nudged_period: Option<usize>,
}

impl LoopGuard {
    pub(super) fn finish(
        &mut self,
        pending: PendingStep,
        tool_name: String,
        kind: StepKind,
    ) -> Result<(), acp::Error> {
        let batch = pending.0.borrow();
        if batch.storage_failed {
            return Err(crate::sampling::error::local_error(
                "tool_result_not_committed",
                "A tool result could not be saved. The session journal may be unavailable.",
            ));
        }
        if let Some(step) = batch.completed(kind) {
            if step.kind == StepKind::TrueNoop {
                xai_grok_telemetry::session_ctx::log_event(
                    xai_grok_telemetry::events::ShellTrueNoop {
                        tool_name: tool_name.clone(),
                    },
                );
            }
            self.observe(batch.branch, step);
            self.tool_name = tool_name;
        }
        Ok(())
    }

    pub(super) fn select_branch(&mut self, branch: u64) {
        if self.branch != Some(branch) {
            *self = Self {
                branch: Some(branch),
                ..Self::default()
            };
        }
    }

    fn observe(&mut self, branch: u64, step: Step) {
        self.select_branch(branch);
        if let Some(period) = self.nudged_period
            && self.history.iter().rev().nth(period - 1) != Some(&step)
        {
            self.nudged_period = None;
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(step);
        let tail = self.history.iter().rev();
        let noops = tail
            .clone()
            .take_while(|s| s.kind == StepKind::TrueNoop && s.noop_effect == step.noop_effect)
            .count();
        if noops >= 2 {
            self.kind = StepKind::TrueNoop;
            self.period = 1;
            self.run_len = noops as u32;
            return;
        }
        // Matching adjacent blocks means each step equals the one p places back.
        // Count only whole blocks, choosing the shortest period with two or more.
        let (period, repeats) = (1..=MAX_PERIOD)
            .find_map(|period| {
                let matches = tail
                    .clone()
                    .zip(tail.clone().skip(period))
                    .take_while(|(a, b)| a == b)
                    .count();
                (matches >= period).then_some((period, 1 + matches / period))
            })
            .unwrap_or((1, 1));
        self.period = period;
        self.run_len = repeats as u32;
        self.kind = if tail
            .take(period)
            .all(|step| step.kind == StepKind::ReadOrPlan)
        {
            StepKind::ReadOrPlan
        } else {
            StepKind::Ordinary
        };
    }

    pub(super) fn is_true_noop(&self) -> bool {
        self.kind == StepKind::TrueNoop
    }

    pub(super) fn is_problematically_repeating(&self) -> bool {
        self.kind == StepKind::ReadOrPlan
    }

    pub(super) fn take_nudge(&mut self) -> bool {
        let threshold = match self.kind {
            StepKind::TrueNoop => return false,
            StepKind::ReadOrPlan => NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS,
            StepKind::Ordinary => NUDGE_AFTER_IDENTICAL_TOOL_CALLS,
        };
        if self.nudged_period.is_none() && self.run_len >= threshold {
            self.nudged_period = Some(self.period);
            return true;
        }
        false
    }

    pub(super) fn hard_stop_threshold(&self) -> u32 {
        match self.kind {
            StepKind::TrueNoop => MAX_CONSECUTIVE_TRUE_NOOPS,
            StepKind::ReadOrPlan => MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS,
            StepKind::Ordinary => MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;

    fn step(value: u8, kind: StepKind) -> Step {
        Step {
            digest: [value; 32],
            noop_effect: (kind == StepKind::TrueNoop).then_some([0; 32]),
            kind,
        }
    }

    #[test]
    fn periods_one_through_four_nudge_once_and_stop_on_complete_cycles() {
        for (kind, nudge, stop) in [(StepKind::ReadOrPlan, 4, 8), (StepKind::Ordinary, 8, 12)] {
            for period in 1..=4 {
                let mut guard = LoopGuard::default();
                for n in 1..=stop * period {
                    guard.observe(1, step((n % period) as u8, kind));
                    assert_eq!(guard.take_nudge(), n == period * nudge);
                    assert!(!guard.take_nudge());
                    assert_eq!(
                        guard.run_len >= guard.hard_stop_threshold(),
                        n == period * stop
                    );
                }
                assert_eq!(guard.period, period);
            }
        }
    }

    #[test]
    fn period_five_is_outside_the_guard_and_mixed_cycles_get_the_ordinary_budget() {
        let mut guard = LoopGuard::default();
        for n in 0..100 {
            guard.observe(1, step(n % 5, StepKind::ReadOrPlan));
            assert!(!guard.take_nudge());
            assert!(guard.run_len < guard.hard_stop_threshold());
        }
        for cycle in 1..=12 {
            guard.observe(1, step(11, StepKind::ReadOrPlan));
            guard.observe(1, step(12, StepKind::Ordinary));
            assert_eq!(guard.take_nudge(), cycle == 8);
            assert_eq!(guard.run_len >= guard.hard_stop_threshold(), cycle == 12);
        }
    }

    #[test]
    fn silent_true_noops_stop_after_four_across_different_arguments() {
        let mut guard = LoopGuard::default();
        for n in 1..=4 {
            guard.observe(1, step(n, StepKind::TrueNoop));
            assert!(!guard.take_nudge());
            assert_eq!(guard.run_len >= guard.hard_stop_threshold(), n == 4);
        }
    }

    #[test]
    fn true_with_a_changed_effect_or_error_breaks_the_silent_streak() {
        let mut guard = LoopGuard::default();
        for n in 1..=10 {
            let pending = batch(vec![call("id", "{}")]);
            pending
                .0
                .borrow_mut()
                .accept(0, Some("bash"), [n; 32], n == 10);
            guard
                .finish(pending, "bash".into(), StepKind::TrueNoop)
                .unwrap();
            assert_eq!(guard.run_len, 1);
        }
        assert_eq!(
            guard.hard_stop_threshold(),
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        );
    }

    #[test]
    fn progress_and_branch_replacement_rearm_the_nudge() {
        let mut guard = LoopGuard::default();
        for branch in [1, 2] {
            for value in [1, 2] {
                for n in 1..=7 {
                    guard.observe(
                        branch,
                        step(
                            if branch == 1 { value } else { 3 - value },
                            StepKind::ReadOrPlan,
                        ),
                    );
                    assert_eq!(guard.take_nudge(), n == 4);
                }
            }
        }
    }

    fn call(id: &str, input: &str) -> ToolCall {
        ToolCall {
            namespace: None,
            name: "read".into(),
            id: id.into(),
            arguments: input.into(),
        }
    }

    fn batch(calls: Vec<ToolCall>) -> PendingStep {
        PendingStep::new(
            xai_chat_state::TurnHead {
                branch: 1,
                item_count: 4,
                history_revision: 8,
                switch_gen: 0,
                install_generation: 0,
            },
            &[ConversationItem::assistant_tool_calls(calls)],
        )
    }

    fn completed(calls: Vec<ToolCall>, results: &[u8], parallel: bool) -> Fingerprint {
        let pending = batch(calls);
        let mut batch = pending.0.borrow_mut();
        if parallel {
            batch.groups.push((0..results.len()).collect());
        }
        for (index, &value) in results.iter().enumerate() {
            batch.accept(index, None, [value; 32], false);
        }
        batch.completed(StepKind::Ordinary).unwrap().digest
    }

    #[test]
    fn parallel_permutations_keep_pairing_and_multiplicity_but_serial_order_matters() {
        let a = call("1", r#"{"path":"a"}"#);
        let b = call("2", r#"{"path":"b"}"#);
        let same_a = call("3", r#"{"path":"a"}"#);
        let ab = completed(vec![a.clone(), b.clone()], &[1, 2], true);
        assert_eq!(
            ab,
            completed(vec![b.clone(), same_a.clone()], &[2, 1], true)
        );
        assert_ne!(
            ab,
            completed(vec![b.clone(), same_a.clone()], &[1, 2], true)
        );
        assert_ne!(
            ab,
            completed(vec![a.clone(), same_a, b.clone()], &[1, 1, 2], true)
        );
        assert_ne!(
            completed(vec![a.clone(), b.clone()], &[1, 2], false),
            completed(vec![b, a], &[2, 1], false)
        );
    }

    #[test]
    fn call_identity_preserves_namespace_effective_name_arrays_and_raw_text() {
        let a = arguments(r#"{"a":1,"b":[{"x":2,"y":3},4]}"#);
        let b = arguments(r#"{"b":[{"y":3,"x":2},4],"a":1}"#);
        assert_eq!(a, b);
        assert_ne!(a, arguments(r#"{"b":[4,{"x":2,"y":3}],"a":1}"#));
        assert_eq!(arguments(" abc "), arguments("abc"));
        assert_ne!(arguments("abc"), arguments("acb"));
        let base = pair("a", "bc", a, [1; 32]);
        assert_ne!(base, pair("ab", "c", a, [1; 32]));
        assert_ne!(base, pair("a", "bc2", a, [1; 32]));
        assert_ne!(base, pair("b", "bc", a, [1; 32]));
    }

    #[test]
    fn same_preview_and_length_with_a_changing_middle_is_progress() {
        let mut guard = LoopGuard::default();
        for n in 1..=32 {
            let pending = batch(vec![call("id", "{}")]);
            let full = fingerprint(b"full-output", &[&[b'a'; 8192], &[n], &[b'z'; 8192]]);
            pending.0.borrow_mut().accept(0, Some("read"), full, false);
            guard
                .finish(pending, "read".into(), StepKind::ReadOrPlan)
                .unwrap();
            assert_eq!(guard.run_len, 1);
            assert!(!guard.take_nudge());
        }
        for n in 1..=8 {
            let pending = batch(vec![call("id", "{}")]);
            pending
                .0
                .borrow_mut()
                .accept(0, Some("read"), [0; 32], n == 8);
            guard
                .finish(pending, "read".into(), StepKind::ReadOrPlan)
                .unwrap();
        }
        assert_eq!(guard.run_len, 1, "error class is part of the result");
    }

    #[test]
    fn neutral_search_requires_a_pair_and_ignores_generated_ids_only() {
        let search = |id: &str, description: &str| {
            let call = ToolSearchItem::interactions_call(
                id,
                "tool_search",
                serde_json::json!({"query":"read"}),
                None,
            );
            let output = ToolSearchItem::interactions_answer(
                id,
                "tool_search",
                vec![serde_json::json!({"name":"read", "description":description})],
            );
            let items = [
                ConversationItem::Discovery { item: call },
                ConversationItem::Discovery { item: output },
            ];
            assert!(search_pairs(std::slice::from_ref(items.first().unwrap())).is_none());
            search_pairs(&items).unwrap()
        };
        assert_eq!(search("first", "read"), search("second", "read"));
        assert_ne!(search("first", "read"), search("second", "info"));
    }

    #[test]
    fn hosted_searches_require_ordered_terminal_pairs() {
        let item = |raw| ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(raw).unwrap(),
        };
        let call = item(serde_json::json!({
            "type":"tool_search_call", "execution":"server", "call_id":null,
            "arguments":{"query":"files"}, "status":"completed"
        }));
        let answer = |status| {
            item(serde_json::json!({
                "type":"tool_search_output", "execution":"server", "call_id":null,
                "tools":[], "status":status
            }))
        };
        assert!(search_pairs(&[call.clone(), answer("in_progress")]).is_none());
        assert!(search_pairs(&[answer("completed"), call.clone()]).is_none());
        assert!(search_pairs(&[call.clone(), call.clone(), answer("completed")]).is_none());
        let complete = search_pairs(&[call.clone(), answer("completed")]).unwrap();
        assert_eq!(complete.len(), 1);
        assert_ne!(complete, search_pairs(&[call, answer("error")]).unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tool_calls_skipped_after_an_earlier_result_are_fenced_and_counted() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for stopped in [false, true] {
                    let (actor, _gateway) = super::super::support::build_actor().await;
                    let head = actor
                        .chat_state_handle
                        .capture_turn_snapshot()
                        .await
                        .unwrap()
                        .head;
                    let items = vec![ConversationItem::assistant_tool_calls(vec![call(
                        "skipped", "{}",
                    )])];
                    let pending = PendingStep::new(head, &items);
                    actor
                        .chat_state_handle
                        .push_attempt_response(items, false, head, Default::default())
                        .await
                        .unwrap();
                    let worker = actor.compaction.cancel.worker();
                    worker
                        .scope(pending.scope(async {
                            if stopped {
                                actor.compaction.cancel.request_cancel();
                            }
                            let skipped = crate::sampling::types::ToolCallResponse {
                                id: "skipped".into(),
                                kind: "function".into(),
                                function: crate::sampling::types::ToolCallFunction::new(
                                    "lookup", "{}",
                                ),
                            };
                            actor
                                .execute_tool_calls_batch(
                                    &actor.turn_inventory(),
                                    vec![skipped],
                                    &mut vec![],
                                    &mut Some(super::super::ToolLoop::Cancelled),
                                    None,
                                    None,
                                )
                                .await
                                .unwrap();
                        }))
                        .await;
                    let mut guard = LoopGuard::default();
                    guard
                        .finish(pending, "lookup".into(), StepKind::Ordinary)
                        .unwrap();
                    assert_eq!(guard.run_len, if stopped { 0 } else { 1 });
                    assert_eq!(
                        actor.chat_state_handle.get_conversation().await.len(),
                        head.item_count + if stopped { 1 } else { 2 }
                    );
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_between_parallel_answers_never_completes_a_step() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _gateway) = super::super::support::build_actor().await;
                let mut guard = LoopGuard::default();
                let head = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap()
                    .head;
                let items = vec![ConversationItem::assistant_tool_calls(vec![
                    call("first", "1"),
                    call("second", "2"),
                ])];
                let pending = PendingStep::new(head, &items);
                actor
                    .chat_state_handle
                    .push_attempt_response(items, false, head, Default::default())
                    .await
                    .unwrap();
                let worker = actor.compaction.cancel.worker();
                worker
                    .scope(pending.scope(async {
                        actor.mark_parallel_tool_calls(["first", "second"].into_iter());
                        actor
                            .accept_tool_result(
                                "first",
                                None,
                                [1; 32],
                                ConversationItem::tool_result("first", "accepted"),
                            )
                            .await;
                        actor.compaction.cancel.request_cancel();
                        actor
                            .accept_tool_result(
                                "second",
                                None,
                                [2; 32],
                                ConversationItem::tool_result("second", "stale"),
                            )
                            .await;
                    }))
                    .await;
                guard
                    .finish(pending, "read".into(), StepKind::ReadOrPlan)
                    .unwrap();
                assert_eq!(guard.run_len, 0);
                let history = actor.chat_state_handle.get_conversation().await;
                assert_eq!(history.len(), head.item_count + 2);
                assert_eq!(history.last().unwrap().text_content(), "accepted");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn first_answer_receipts_join_by_position_and_incomplete_batches_do_not_count() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _gateway) = super::super::support::build_actor().await;
                let mut guard = LoopGuard::default();
                let mut previous = None;
                for n in 1..=4 {
                    let head = actor
                        .chat_state_handle
                        .capture_turn_snapshot()
                        .await
                        .unwrap()
                        .head;
                    let items = vec![ConversationItem::assistant_tool_calls(vec![
                        call("a", "1"),
                        call("b", "2"),
                    ])];
                    let pending = PendingStep::new(head, &items);
                    actor
                        .chat_state_handle
                        .push_attempt_response(items, false, head, Default::default())
                        .await
                        .unwrap();
                    if let Some(old) = previous {
                        let late = actor
                            .chat_state_handle
                            .accept_tool_result(
                                ConversationItem::tool_result("b", "old"),
                                old,
                                Box::new(actor.compaction.cancel.ticket()),
                            )
                            .await
                            .unwrap();
                        assert!(!late, "a reused ID is a different declaration");
                    }
                    previous = Some(ToolCallPosition {
                        branch: head.branch,
                        entry: head.item_count,
                        ordinal: 1,
                    });
                    pending
                        .scope(async {
                            actor.mark_parallel_tool_calls(["a", "b"].into_iter());
                            actor
                                .accept_tool_result(
                                    "b",
                                    None,
                                    [1; 32],
                                    ConversationItem::tool_result("b", "one"),
                                )
                                .await;
                            actor
                                .accept_tool_result(
                                    "b",
                                    None,
                                    [n; 32],
                                    ConversationItem::tool_result("b", "duplicate"),
                                )
                                .await;
                            actor
                                .accept_tool_result(
                                    "a",
                                    None,
                                    [2; 32],
                                    ConversationItem::tool_result("a", "two"),
                                )
                                .await;
                        })
                        .await;
                    guard
                        .finish(pending, "read".into(), StepKind::ReadOrPlan)
                        .unwrap();
                    assert_eq!(guard.take_nudge(), n == 4);
                }
                let history = actor.chat_state_handle.get_conversation().await;
                assert_eq!(
                    history
                        .iter()
                        .filter(|row| matches!(row, ConversationItem::ToolResult(_)))
                        .count(),
                    8
                );
                assert!(history.iter().all(|row| row.text_content() != "duplicate"));
                let partial = batch(vec![call("a", "1"), call("b", "2")]);
                partial.0.borrow_mut().accept(1, None, [1; 32], false);
                guard
                    .finish(partial, "read".into(), StepKind::ReadOrPlan)
                    .unwrap();
                assert_eq!(guard.run_len, 4);

                let stale = actor.compaction.cancel.worker();
                actor.compaction.cancel.request_cancel();
                actor.chat_state_handle.push_assistant_response(
                    ConversationItem::assistant_tool_calls(vec![call("reused", "{}")]),
                );
                stale
                    .scope(actor.accept_tool_result(
                        "reused",
                        None,
                        [7; 32],
                        ConversationItem::tool_result("reused", "stale"),
                    ))
                    .await;
                let history = actor.chat_state_handle.get_conversation().await;
                assert!(matches!(
                    history.last(),
                    Some(ConversationItem::Assistant(_))
                ));
            })
            .await;
    }
}
