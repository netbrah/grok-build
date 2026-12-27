//! Projection from accepted v1 records to one provider attempt.
use std::collections::{BTreeMap, BTreeSet};

use super::{BackendToolKind, ContentPart, ConversationItem as Item, ConversationRequest};
use crate::{ApiBackend, InputModality, WireCapabilities};
use serde::{Deserialize, Serialize};
pub use xai_grok_session_kernel::{
    Wire as ReplayWire,
    affinity::{
        self as replay_affinity, CanonicalBlock, NativeKind, RejectedSignature, ReplayAffinity,
        ReplayOverlay, RetryContext, RetryTerminal, SKIP_THOUGHT_SIGNATURE_VALIDATOR,
    },
    compaction as replay_compaction,
    pairing::{ToolCallIdFormat, ToolCallIdNormalizer},
};

impl From<&ApiBackend> for ReplayWire {
    fn from(backend: &ApiBackend) -> Self {
        match backend {
            ApiBackend::ChatCompletions => Self::Chat,
            ApiBackend::Responses => Self::Responses,
            ApiBackend::Messages => Self::Messages,
            ApiBackend::GenerateContent => Self::GenerateContent,
            ApiBackend::Interactions => Self::Interactions,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplayMetadata {
    /// End offsets of the ordered assistant messages in the joined text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub message_phases: Vec<(usize, Option<crate::rs::MessagePhase>)>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub custom_calls: BTreeSet<usize>,
    pub affinity: Option<ReplayAffinity>,
    pub prefix_binding: u64,
    /// Ordinals owned by this assistant entry. Canonical results stay intact.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub shaken_results: BTreeSet<usize>,
    pub rewrite_seq: u64,
    /// Watermark at the system head, carried by the first surviving assistant.
    pub prefix_rewrite_seq: u64,
    pub overlay: ReplayOverlay,
    /// Content hash suppressed on this successful retry's original route.
    /// The assistant record scopes it to earlier images on the same branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_image: Option<String>,
    /// Ordinals explicitly imported in Responses' composite storage format.
    pub composite_calls: BTreeSet<usize>,
    /// Separate Responses item IDs. A literal pipe in a call ID is opaque.
    #[serde(deserialize_with = "read_ordinals")]
    pub item_ids: BTreeMap<usize, String>,
    pub refusal: Option<RefusalProvenance>,
    /// Persist the initial allocations across tail slicing and reload.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "read_ordinals")]
    pub calls: BTreeMap<usize, CallBinding>,
    /// Optional native representation. A damaged sidecar never hides readable text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::prefix::compaction::read_sidecar"
    )]
    pub(crate) compaction: Option<Box<super::prefix::compaction::CompactionView>>,
}

// Internally tagged conversation items buffer JSON object keys as strings.
// Parse the ordinal explicitly so persisted call and item IDs survive reload.
fn read_ordinals<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<BTreeMap<usize, T>, D::Error> {
    BTreeMap::<String, T>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, value)| {
            key.parse()
                .map(|i| (i, value))
                .map_err(serde::de::Error::custom)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum RefusalProvenance {
    Api,
    SyntheticError,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallBinding {
    pub instance: u64,
    pub provider_id: String,
    pub responses: String,
    pub chat: String,
    pub restricted: String,
}

impl CallBinding {
    fn alias(&self, wire: ReplayWire) -> &str {
        match wire {
            ReplayWire::Chat => &self.chat,
            ReplayWire::Responses => &self.responses,
            ReplayWire::Messages | ReplayWire::GenerateContent | ReplayWire::Interactions => {
                &self.restricted
            }
        }
    }
}

/// Only explicitly imported Responses IDs have a separable item suffix.
/// An opaque ID containing a pipe must remain a distinct lookup candidate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum PairId<'a> {
    Opaque(&'a str),
    Composite(&'a str),
}

impl<'a> PairId<'a> {
    pub(super) fn call(
        assistant: &super::AssistantItem,
        ordinal: usize,
        raw: &'a str,
    ) -> Option<Self> {
        let composite = assistant.replay.as_ref().is_some_and(|meta| {
            meta.composite_calls.contains(&ordinal)
                && meta
                    .affinity
                    .as_ref()
                    .is_some_and(|a| a.wire == ReplayWire::Responses)
                && meta
                    .calls
                    .get(&ordinal)
                    .is_none_or(|binding| binding.responses != raw)
        });
        if composite {
            ToolCallIdFormat::ResponsesComposite
                .provider_id(raw)
                .ok()
                .map(Self::Composite)
        } else {
            Some(Self::Opaque(raw))
        }
    }

    pub(super) fn result(raw: &'a str) -> impl Iterator<Item = Self> {
        let format = if raw.contains('|') {
            ToolCallIdFormat::ResponsesComposite
        } else {
            ToolCallIdFormat::Opaque
        };
        std::iter::once(Self::Opaque(raw)).chain(format.provider_id(raw).ok().map(Self::Composite))
    }
}

struct Allocation {
    target: ReplayWire,
    ids: ToolCallIdNormalizer,
    next: u64,
}

impl Allocation {
    fn new(target: ReplayWire) -> Self {
        Self {
            target,
            ids: ToolCallIdNormalizer::new(target),
            next: 0,
        }
    }

    fn add<'a>(
        &mut self,
        assistant: &super::AssistantItem,
        ordinal: usize,
        raw: &'a str,
    ) -> Option<(u64, &str, PairId<'a>)> {
        let meta = assistant.replay.as_deref();
        let saved = meta
            .and_then(|m| m.calls.get(&ordinal))
            .filter(|binding| binding.responses == raw);
        let instance = saved.map_or(self.next, |record| record.instance.max(self.next));
        self.next = instance.checked_add(1)?;
        let pairing_id = PairId::call(assistant, ordinal, raw)?;
        let format = match pairing_id {
            PairId::Composite(_) => ToolCallIdFormat::ResponsesComposite,
            PairId::Opaque(_) => ToolCallIdFormat::Opaque,
        };
        let stem = saved.map_or(raw, |binding| binding.alias(self.target));
        self.ids
            .normalize(instance, format, stem, None)
            .ok()
            .map(|id| (instance, id, pairing_id))
    }
}

pub struct HistoryProjector;

/// Original coordinates and aliases survive permutation and removal of wire orphans.
pub struct WireHistory {
    pub items: Vec<Item>,
    pub source: Vec<usize>,
    pub ids: ToolCallIdNormalizer,
    pub calls: BTreeMap<u64, (usize, usize)>,
}

impl WireHistory {
    pub fn original(&self, wire_id: &str) -> Option<(usize, usize)> {
        self.calls.get(&self.ids.call_instance(wire_id)?).copied()
    }
}

/// Source provenance for replay and side calls. User text never identifies a refusal.
pub fn refusal_provenance(item: &Item) -> Option<RefusalProvenance> {
    match item {
        Item::Assistant(a) => a.replay.as_ref()?.refusal,
        Item::BackendToolCall(b) => {
            let BackendToolKind::CodexRawInput(raw) = &b.kind else {
                return None;
            };
            let value = &raw.raw;
            (value["type"] == "refusal"
                || (value["role"] == "assistant"
                    && value["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|p| p["type"] == "refusal"))))
            .then_some(RefusalProvenance::Api)
        }
        _ => None,
    }
}

/// Strict wires require a close before an interjection. The real result
/// remains at its original position as an attributed, unprivileged observation.
fn async_close(
    items: &[Item], entry: usize, result: usize, wire: ReplayWire, name: &str, id: &str,
) -> Option<&'static str> {
    use xai_grok_session_kernel::pairing::{AsyncItem, AsyncTool, lower_async};
    let tool = match name {
        "exec" => AsyncTool::Exec,
        "notify" => AsyncTool::Notify,
        _ => return None,
    };
    if !items.get(entry + 1..result)?.iter().any(|item| matches!(item, Item::User(_))) {
        return None;
    }
    let lowered = lower_async(wire, tool, id, "", Some(""));
    matches!(lowered.as_slice(), [_, AsyncItem::Result { output: "pending", .. }, _, AsyncItem::Observation { .. }])
        .then_some("pending")
}

impl HistoryProjector {
    /// Allocate before filtering, so omitted calls reserve their aliases too.
    pub fn wire_history(items: &[Item], target: ReplayWire, strict: bool) -> WireHistory {
        let mut allocation = Allocation::new(target);
        let mut calls = BTreeMap::new();
        let mut pending = BTreeMap::new();
        let mut results = BTreeMap::new();
        let mut aliases = BTreeMap::new();
        let mut answered = BTreeMap::new();
        let mut duplicate_results = BTreeMap::new();
        let mut ambiguous_results = BTreeSet::new();
        let mut ambiguous_ids = BTreeSet::new();
        for (entry, item) in items.iter().enumerate() {
            match item {
                Item::Assistant(a) => {
                    for (ordinal, call) in a.tool_calls.iter().enumerate() {
                        if let Some((instance, alias, id)) = allocation.add(a, ordinal, &call.id) {
                            ambiguous_ids.remove(&id);
                            calls.insert(instance, (entry, ordinal));
                            aliases.insert((entry, ordinal), alias.to_owned());
                            // Two simultaneously open calls with one legacy ID are ambiguous.
                            pending
                                .entry(id)
                                .and_modify(|slot| *slot = None)
                                .or_insert(Some((entry, ordinal)));
                        }
                    }
                }
                Item::ToolResult(t) => {
                    let mut matches =
                        PairId::result(&t.tool_call_id).filter_map(|id| pending.remove(&id));
                    let first = matches.next();
                    if let Some(second) = matches.next() {
                        // Both a literal ID and a composite stem are open. Choosing
                        // either would associate the output with the wrong call.
                        for key in [first.flatten(), second].into_iter().flatten() {
                            aliases.remove(&key);
                        }
                        ambiguous_ids.extend(PairId::result(&t.tool_call_id));
                        ambiguous_results.insert(entry);
                    } else if let Some(Some(key)) = first {
                        results.insert(key, entry);
                        answered.insert(t.tool_call_id.as_str(), key);
                    } else if PairId::result(&t.tool_call_id).any(|id| ambiguous_ids.contains(&id))
                    {
                        ambiguous_results.insert(entry);
                    } else if target == ReplayWire::Messages
                        && let Some(key) = answered.get(t.tool_call_id.as_str())
                        && let Some(alias) = aliases.get(key)
                    {
                        // Preserve evidence of a duplicate for final Messages validation.
                        duplicate_results.insert(entry, alias.clone());
                    }
                }
                _ => {}
            }
        }
        let mut out = WireHistory {
            items: Vec::with_capacity(items.len()),
            source: Vec::with_capacity(items.len()),
            ids: allocation.ids,
            calls,
        };
        let mut late = BTreeMap::new();
        let mut resolved = BTreeMap::new();
        let mut batch = Vec::new();
        for (entry, item) in items.iter().enumerate() {
            if matches!(item, Item::User(_) | Item::System(_) | Item::ToolResult(_)) {
                for (index, alias) in batch.drain(..) {
                    if let Some(Item::ToolResult(result)) = items.get(index) {
                        out.source.push(index);
                        if let Some((_, _, pending)) = late.get(&index) {
                            out.items.push(Item::tool_result(alias, *pending));
                        } else {
                            let mut result = result.clone();
                            result.tool_call_id = alias;
                            out.items.push(Item::ToolResult(result));
                        }
                    }
                }
            }
            let mut row = item.clone();
            if matches!(refusal_provenance(item), Some(RefusalProvenance::Api)) {
                continue;
            }
            match &mut row {
                Item::Assistant(a) => {
                    if matches!(
                        refusal_provenance(item),
                        Some(RefusalProvenance::SyntheticError)
                    ) {
                        a.content = "error".into();
                    }
                    let mut ordinal = 0;
                    let mut item_ids = BTreeMap::new();
                    let mut custom_calls = BTreeSet::new();
                    let mut retained = 0;
                    a.tool_calls.retain_mut(|call| {
                        let key = (entry, ordinal);
                        ordinal += 1;
                        let Some(alias) = aliases.remove(&key) else {
                            return false;
                        };
                        call.id = alias.clone().into();
                        if let Some(&index) = results.get(&key) {
                            if strict {
                                if let Some(close) = async_close(items, entry, index, target, &call.name, &alias) {
                                    late.insert(index, (call.name.clone(), alias.clone(), close));
                                }
                                batch.push((index, alias));
                            } else {
                                resolved.insert(index, alias);
                            }
                        } else if strict {
                            return false;
                        }
                        if let Some(id) = a
                            .replay
                            .as_mut()
                            .and_then(|meta| meta.item_ids.remove(&key.1))
                            .filter(|id| !id.is_empty())
                        {
                            item_ids.insert(retained, id);
                        }
                        if a.replay.as_ref().is_some_and(|meta| meta.custom_calls.contains(&key.1)) {
                            custom_calls.insert(retained);
                        }
                        retained += 1;
                        true
                    });
                    if let Some(meta) = &mut a.replay {
                        meta.item_ids = item_ids;
                        meta.custom_calls = custom_calls;
                    }
                    if strict && a.tool_calls.is_empty() && a.content.is_empty() {
                        continue;
                    }
                }
                Item::ToolResult(t) => {
                    if let Some((name, id, _)) = late.remove(&entry) {
                        let status = if t.is_error { "failed" } else { "completed" };
                        let mut observation = Item::user_meta(format!(
                            "[{name} {id} {status}]\n{}", t.content
                        ));
                        if let Item::User(user) = &mut observation {
                            user.content.append(&mut t.images);
                        }
                        row = observation;
                    } else if let Some(alias) = resolved
                        .remove(&entry)
                        .or_else(|| duplicate_results.remove(&entry))
                    {
                        t.tool_call_id = alias;
                    } else if strict || ambiguous_results.contains(&entry) {
                        continue;
                    }
                }
                _ => {}
            }
            out.source.push(entry);
            out.items.push(row);
        }
        out
    }

    /// Assign a fresh execution identity before dispatch when a provider
    /// reuses a call ID. Delayed results then still address the older call.
    /// The original provider spelling remains in the accepted record.
    pub fn bind_calls(history: &[Item], response: &mut [Item]) {
        if !response
            .iter()
            .any(|item| matches!(item, Item::Assistant(a) if !a.tool_calls.is_empty()))
        {
            return;
        }
        // The three restricted protocols have identical allocation rules.
        let mut responses = Allocation::new(ReplayWire::Responses);
        let mut chat = Allocation::new(ReplayWire::Chat);
        let mut restricted = Allocation::new(ReplayWire::Messages);
        for item in history {
            if let Item::Assistant(a) = item {
                for (ordinal, call) in a.tool_calls.iter().enumerate() {
                    for allocation in [&mut responses, &mut chat, &mut restricted] {
                        let _ = allocation.add(a, ordinal, &call.id);
                    }
                }
            }
        }
        let mut next = Some(responses.next);
        for item in response {
            let Item::Assistant(assistant) = item else {
                continue;
            };
            for (ordinal, call) in assistant.tool_calls.iter_mut().enumerate() {
                let Some(instance) = next else { return };
                next = instance.checked_add(1);
                let raw = call.id.to_string();
                let allocate = |ids: &mut ToolCallIdNormalizer| {
                    ids.normalize(instance, ToolCallIdFormat::Opaque, &raw, None)
                        .map(str::to_owned)
                };
                let (Ok(responses), Ok(chat), Ok(restricted)) = (
                    allocate(&mut responses.ids),
                    allocate(&mut chat.ids),
                    allocate(&mut restricted.ids),
                ) else {
                    continue;
                };
                if responses != raw {
                    call.id = responses.clone().into();
                }
                assistant
                    .replay
                    .get_or_insert_with(Default::default)
                    .calls
                    .insert(
                        ordinal,
                        CallBinding {
                            instance,
                            provider_id: raw,
                            responses,
                            chat,
                            restricted,
                        },
                    );
            }
        }
    }

    /// Apply only on a request copy. Reused provider IDs belong to the next call
    /// once the previous call has been answered.
    pub fn project_shake(items: &mut [Item]) {
        let mut pending = BTreeSet::new();
        for item in items {
            match item {
                Item::Assistant(a) => {
                    for (ordinal, call) in a.tool_calls.iter().enumerate() {
                        let id = call.id.as_ref();
                        if a.replay.as_ref().is_some_and(|m| m.shaken_results.contains(&ordinal)) {
                            pending.insert(id.to_owned());
                        } else {
                            pending.remove(id);
                        }
                    }
                }
                Item::ToolResult(r) if pending.remove(&r.tool_call_id) => {
                    r.content = "[Earlier tool output omitted]".into();
                    r.images.clear();
                }
                _ => {}
            }
        }
    }

    pub fn prefix_rewritten(items: &mut [Item], sequence: u64) {
        if let Some(Item::Assistant(a)) = items
            .iter_mut()
            .find(|item| matches!(item, Item::Assistant(_)))
        {
            let meta = a.replay.get_or_insert_with(Default::default);
            meta.prefix_rewrite_seq = meta.prefix_rewrite_seq.max(sequence);
        }
    }

    pub fn image_fingerprint(url: &str) -> String {
        blake3::hash(url.as_bytes()).to_hex().to_string()
    }

    pub fn stamp(
        items: &mut [Item],
        binding: &ReplayAffinity,
        prefix_binding: u64,
        accepted: &ReplayOverlay,
    ) {
        for item in items {
            match item {
                Item::Assistant(a) => {
                    let meta = a.replay.get_or_insert_with(Default::default);
                    meta.affinity = Some(binding.clone());
                    meta.prefix_binding = prefix_binding;
                    meta.overlay.merge(accepted);
                }
                Item::BackendToolCall(b) => {
                    if let BackendToolKind::CodexRawInput(raw) = &mut b.kind {
                        raw.source_affinity = Some(Box::new(binding.clone()));
                    }
                }
                _ => {}
            }
        }
    }
}

/// One slot per canonical row. Only opaque bytes contribute to sidecar identities.
pub struct ReplayPlan {
    pub blocks: Vec<CanonicalBlock>,
    pub rewrites: Vec<u64>,
    pub overlay: ReplayOverlay,
}

impl ReplayPlan {
    pub fn capture(items: &[Item]) -> Self {
        let mut blocks = vec![CanonicalBlock::Text(String::new()); items.len()];
        let mut rewrites = vec![0; items.len()];
        let mut overlay = ReplayOverlay::default();
        let mut owner = None;
        let mut head_rewrite = 0;
        for ((item, block), rewrite) in items.iter().zip(&mut blocks).zip(&mut rewrites).rev() {
            if let Some(raw) = HistoryProjector::compaction_native(item)
                && let Some(binding) = raw.source_affinity.as_ref()
                && let Some(payload) = raw
                    .raw
                    .get("encrypted_content")
                    .and_then(serde_json::Value::as_str)
                && !payload.is_empty()
            {
                *block = CanonicalBlock::Native {
                    text: String::new(),
                    block_hash: blake3::hash(payload.as_bytes()).to_hex().to_string(),
                    binding: binding.clone(),
                    kind: NativeKind::EncryptedContent,
                };
            }
            match item {
                Item::Assistant(a) => {
                    owner = a.replay.as_deref();
                    if let Some(meta) = owner {
                        overlay.merge(&meta.overlay);
                        *rewrite = meta.rewrite_seq;
                        head_rewrite = head_rewrite.max(meta.prefix_rewrite_seq);
                    }
                }
                Item::System(_) | Item::User(_) | Item::ToolResult(_) => owner = None,
                Item::Reasoning(r) => {
                    let Some(payload) = r.encrypted_content.as_deref().filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if payload == SKIP_THOUGHT_SIGNATURE_VALIDATOR {
                        *block = CanonicalBlock::GeminiSkip;
                        continue;
                    }
                    let Some(meta) = owner else { continue };
                    let Some(binding) = &meta.affinity else {
                        continue;
                    };
                    if !binding.opaque_compatible(binding)
                        || r.source_backend
                            .as_ref()
                            .is_some_and(|b| ReplayWire::from(b) != binding.wire)
                    {
                        continue;
                    }
                    let kind = match binding.wire {
                        ReplayWire::Messages => NativeKind::AnthropicThinking {
                            prefix_binding: meta.prefix_binding,
                        },
                        ReplayWire::GenerateContent | ReplayWire::Interactions => {
                            NativeKind::GeminiThought
                        }
                        ReplayWire::Responses => NativeKind::EncryptedContent,
                        ReplayWire::Chat => NativeKind::Opaque,
                    };
                    *block = CanonicalBlock::Native {
                        text: String::new(),
                        block_hash: blake3::hash(payload.as_bytes()).to_hex().to_string(),
                        binding: Box::new(binding.clone()),
                        kind,
                    };
                }
                _ => {}
            }
        }
        if let Some(head) = rewrites.first_mut() {
            *head = (*head).max(head_rewrite);
        }
        Self {
            blocks,
            rewrites,
            overlay,
        }
    }

    pub fn watermark(&self) -> u64 {
        self.rewrites.iter().copied().max().unwrap_or_default()
    }
}

impl HistoryProjector {
    /// Sidecars can also be embedded in the original server tool parts. Expose
    /// only slots owned by this route, never foreign history or bypass markers.
    pub fn gemini_native_signatures<'a>(
        items: &'a mut [Item],
        target: &ReplayAffinity,
    ) -> Vec<&'a mut Option<String>> {
        let mut slots = Vec::new();
        let mut owned = false;
        for item in items.iter_mut().rev() {
            match item {
                Item::Assistant(a) => {
                    owned = a
                        .replay
                        .as_ref()
                        .and_then(|m| m.affinity.as_ref())
                        .is_some_and(|source| source.opaque_compatible(target));
                }
                Item::System(_) | Item::User(_) | Item::ToolResult(_) => owned = false,
                Item::BackendToolCall(b) if owned => match &mut b.kind {
                    BackendToolKind::GeminiCodeExecution(native)
                        if target.wire == ReplayWire::GenerateContent
                            && super::gemini::same_gemini_model(
                                &native.model_id,
                                &target.wire_model_id,
                            ) =>
                    {
                        slots.extend(native.parts.iter_mut().map(|p| &mut p.thought_signature));
                    }
                    BackendToolKind::GeminiInteractionsServerTool(native)
                        if target.wire == ReplayWire::Interactions
                            && super::gemini::same_gemini_model(
                                &super::canonical_interactions_model_slug(&native.model_id),
                                &super::canonical_interactions_model_slug(&target.wire_model_id),
                            ) =>
                    {
                        slots.extend(
                            native
                                .steps
                                .iter_mut()
                                .filter_map(crate::interactions::Step::signature_mut),
                        );
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        slots.retain(|slot| {
            slot.as_deref()
                .is_some_and(|s| !s.is_empty() && s != SKIP_THOUGHT_SIGNATURE_VALIDATOR)
        });
        slots
    }

    /// Only call on the send-owned copy, before sealing the encoded carrier.
    pub fn project(
        request: &mut ConversationRequest,
        target: &ReplayAffinity,
        caps: &WireCapabilities,
    ) {
        let plan = ReplayPlan::capture(&request.items);
        let view = replay_affinity::project(&plan.blocks, target, &plan.rewrites, &plan.overlay);
        let mut changed = false;
        if matches!(
            target.wire,
            ReplayWire::GenerateContent | ReplayWire::Interactions
        ) {
            let rejected: BTreeSet<_> = plan
                .overlay
                .committed()
                .iter()
                .filter(|entry| entry.target_affinity == *target)
                .map(|entry| entry.block_hash.as_str())
                .collect();
            if !rejected.is_empty() {
                for slot in Self::gemini_native_signatures(&mut request.items, target) {
                    if slot.as_deref().is_some_and(|s| {
                        rejected.contains(blake3::hash(s.as_bytes()).to_hex().as_str())
                    }) {
                        *slot = None;
                        changed = true;
                    }
                }
            }
        }
        let mut owner_matches = false;
        let mut rejected_images = BTreeSet::new();
        let allow_skip = match target.wire {
            ReplayWire::GenerateContent => {
                !super::gemini::is_vertex_resource(&target.wire_model_id)
                    && !request
                        .model
                        .as_deref()
                        .is_some_and(super::gemini::is_vertex_resource)
            }
            ReplayWire::Interactions => true,
            _ => false,
        };
        for ((item, block), visible) in request.items.iter_mut().zip(&plan.blocks).zip(view).rev() {
            if matches!(
                block,
                CanonicalBlock::Native {
                    kind: NativeKind::EncryptedContent,
                    ..
                }
            ) {
                if visible.native.is_some() {
                    changed |= Self::materialize_compaction(item);
                } else if matches!(item, Item::BackendToolCall(_)) {
                    changed |= Self::suppress_compaction(item);
                }
            }
            // This walk runs newest to oldest. An accepted retry can suppress
            // its input images, never a later upload of the same content.
            if !rejected_images.is_empty() && matches!(item, Item::User(_) | Item::ToolResult(_)) {
                changed |= !super::strip_images_where(std::slice::from_mut(item), |url| {
                    rejected_images.contains(&Self::image_fingerprint(url))
                })
                .is_empty();
            }
            match item {
                Item::Assistant(a) => {
                    if let Some(meta) = a.replay.as_ref()
                        && meta.affinity.as_ref() == Some(target)
                    {
                        rejected_images.extend(meta.rejected_image.iter().cloned());
                    }
                    owner_matches = a
                        .replay
                        .as_ref()
                        .and_then(|m| m.affinity.as_ref())
                        .is_some_and(|source| source.opaque_compatible(target));
                    if (!owner_matches || target.wire != ReplayWire::Responses)
                        && let Some(meta) = &mut a.replay
                        && !meta.item_ids.is_empty()
                    {
                        meta.item_ids.clear();
                        changed = true;
                    }
                }
                Item::Reasoning(r)
                    if visible.native.is_none()
                        && !(allow_skip && matches!(block, CanonicalBlock::GeminiSkip)) =>
                {
                    if r.item.encrypted_content.take().is_some() {
                        // A foreign provider's reasoning handle is just as route-bound
                        // as its ciphertext. Responses assigns a local ID at encoding.
                        r.item.id = None;
                        changed = true;
                    }
                }
                Item::BackendToolCall(b) => {
                    let fallback = match &b.kind {
                        BackendToolKind::CodexRawInput(raw)
                            if (raw.raw.get("encrypted_content").is_some()
                                || raw.source_affinity.is_some())
                                && !raw
                                    .source_affinity
                                    .as_ref()
                                    .is_some_and(|s| s.opaque_compatible(target)) =>
                        {
                            Some(raw.cross_provider_fallback.clone().unwrap_or_default())
                        }
                        BackendToolKind::GeminiCodeExecution(_)
                        | BackendToolKind::GeminiInteractionsServerTool(_)
                            if !owner_matches =>
                        {
                            Some(b.text_summary())
                        }
                        _ => None,
                    };
                    if let Some(text) = fallback {
                        *item = Item::assistant(text);
                        changed = true;
                    }
                }
                Item::User(u) => {
                    owner_matches = false;
                    for part in &mut u.content {
                        if let ContentPart::Image { url } = part
                            && !supported(url, caps)
                        {
                            *part = ContentPart::Text {
                                text: OMITTED.into(),
                            };
                            changed = true;
                        }
                    }
                }
                Item::ToolResult(t) => {
                    owner_matches = false;
                    t.images.retain(|part| {
                        if let ContentPart::Image { url } = part
                            && !supported(url, caps)
                        {
                            t.content = format!("{}\n{OMITTED}", t.content).into();
                            changed = true;
                            false
                        } else {
                            true
                        }
                    });
                }
                Item::System(_) => owner_matches = false,
                _ => {}
            }
        }
        if changed {
            request.invalidate_encoded();
        }
    }
}

const OMITTED: &str = "[Image omitted: unsupported by this model]";

fn supported(url: &str, caps: &WireCapabilities) -> bool {
    let modality = if url.starts_with("data:application/pdf") {
        InputModality::Pdf
    } else if url.starts_with("data:audio/") {
        InputModality::Audio
    } else {
        InputModality::Image
    };
    caps.input_modalities.contains(&modality)
}
