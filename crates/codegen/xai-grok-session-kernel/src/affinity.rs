use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::Wire;

pub const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayAffinity {
    pub provider_id: String,
    pub wire: Wire,
    pub endpoint_origin: String,
    pub wire_model_id: String,
    pub account_scope: String,
    pub enc_affinity_pin: String,
    pub responses_framing: String,
    pub thinking_enabled: bool,
    pub replay_affecting_betas: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NativeKind {
    AnthropicThinking { prefix_binding: u64 },
    GeminiThought,
    EncryptedContent,
    Opaque,
}

/// A native block keeps its neutral text even when its sidecar cannot replay.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CanonicalBlock {
    Text(String),
    ApiRefusal(String),
    /// Synthetic error containing upstream refusal prose.
    SyntheticError(String),
    /// A literal bypass marker without a provider signature or sidecar hash.
    GeminiSkip,
    Native {
        text: String,
        block_hash: String,
        binding: Box<ReplayAffinity>,
        kind: NativeKind,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectedBlock {
    pub text: String,
    /// Hash of the immutable sidecar the target may read.
    pub native: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RejectedSignature {
    pub block_hash: String,
    pub target_affinity: ReplayAffinity,
}

/// Only accepted suppressions cross the serialization boundary.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplayOverlay {
    committed: Vec<RejectedSignature>,
}

impl ReplayOverlay {
    pub fn committed(&self) -> &[RejectedSignature] {
        &self.committed
    }

    fn suppressed_hashes(&self, target: &ReplayAffinity) -> BTreeSet<&str> {
        self.committed
            .iter()
            .filter(|rejection| rejection.target_affinity == *target)
            .map(|rejection| rejection.block_hash.as_str())
            .collect()
    }
}

/// Gemini thought signatures are scoped to the model, endpoint, provider and protocol.
pub fn gc_sig_compat(source: &ReplayAffinity, target: &ReplayAffinity) -> bool {
    matches!(source.wire, Wire::GenerateContent | Wire::Interactions)
        && source.wire == target.wire
        && source.provider_id == target.provider_id
        && source.endpoint_origin == target.endpoint_origin
        && source.wire_model_id == target.wire_model_id
}

/// `prior_rewrite` is the highest rewrite sequence strictly before this block.
pub fn affinity_compatible(
    kind: NativeKind,
    source: &ReplayAffinity,
    target: &ReplayAffinity,
    prior_rewrite: u64,
) -> bool {
    match kind {
        NativeKind::AnthropicThinking { prefix_binding } => {
            prior_rewrite <= prefix_binding
                && source.wire == Wire::Messages
                && target.wire == Wire::Messages
                && source.provider_id == target.provider_id
                && source.endpoint_origin == target.endpoint_origin
                && source.account_scope == target.account_scope
                && source.enc_affinity_pin == target.enc_affinity_pin
                && source.responses_framing == target.responses_framing
                && source.thinking_enabled == target.thinking_enabled
                && source.replay_affecting_betas == target.replay_affecting_betas
        }
        NativeKind::GeminiThought => gc_sig_compat(source, target),
        NativeKind::EncryptedContent | NativeKind::Opaque => source == target,
    }
}

/// Project in canonical order. Each rewrite sequence applies at the same block
/// index in the unfiltered history. Omitted trailing entries have sequence zero.
pub fn project(
    blocks: &[CanonicalBlock],
    target: &ReplayAffinity,
    rewrites: &[u64],
    overlay: &ReplayOverlay,
) -> Vec<ProjectedBlock> {
    project_with_retry(blocks, target, rewrites, overlay, None).0
}

fn project_with_retry(
    blocks: &[CanonicalBlock],
    target: &ReplayAffinity,
    rewrites: &[u64],
    overlay: &ReplayOverlay,
    pending: Option<&str>,
) -> (Vec<ProjectedBlock>, Option<NativeKind>) {
    let suppressed = overlay.suppressed_hashes(target);
    let mut projected = Vec::with_capacity(blocks.len());
    let mut stripped = None;
    let mut latest_rewrite = 0;
    for (index, block) in blocks.iter().enumerate() {
        let prior_rewrite = latest_rewrite;
        latest_rewrite = latest_rewrite.max(rewrites.get(index).copied().unwrap_or_default());
        let mut native = None;
        let text: &str = match block {
            CanonicalBlock::Text(text) => text,
            CanonicalBlock::ApiRefusal(_) => continue,
            CanonicalBlock::SyntheticError(_) => "error",
            CanonicalBlock::GeminiSkip => SKIP_THOUGHT_SIGNATURE_VALIDATOR,
            CanonicalBlock::Native {
                text,
                block_hash,
                binding,
                kind,
            } => {
                if !block_hash.is_empty()
                    && affinity_compatible(*kind, binding, target, prior_rewrite)
                    && !suppressed.contains(block_hash.as_str())
                {
                    if pending == Some(block_hash.as_str()) {
                        stripped = Some(*kind);
                    } else {
                        native = Some(block_hash.clone());
                    }
                }
                text
            }
        };
        projected.push(ProjectedBlock {
            text: text.to_owned(),
            native,
        });
    }
    (projected, stripped)
}

/// In-memory projection of a single retry. Dropping it leaves the overlay intact.
#[derive(Debug)]
pub struct PendingRetry<'a> {
    pub projected: Vec<ProjectedBlock>,
    previous: &'a ReplayOverlay,
    rejected: RejectedSignature,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RetryOutcome {
    pub overlay: ReplayOverlay,
    pub login: bool,
}

/// Stage a provider rejection only for a visible sidecar. An initial 401
/// qualifies for a strip-before-login retry only on encrypted reasoning.
pub fn begin_retry<'a>(
    blocks: &[CanonicalBlock],
    target: &ReplayAffinity,
    rewrites: &[u64],
    overlay: &'a ReplayOverlay,
    block_hash: &str,
    http: u16,
) -> Option<PendingRetry<'a>> {
    if !matches!(http, 400 | 401) {
        return None;
    }
    let (projected, stripped) =
        project_with_retry(blocks, target, rewrites, overlay, Some(block_hash));
    let kind = stripped?;
    if http == 401 && kind != NativeKind::EncryptedContent {
        return None;
    }
    Some(PendingRetry {
        projected,
        previous: overlay,
        rejected: RejectedSignature {
            block_hash: block_hash.to_owned(),
            target_affinity: target.clone(),
        },
    })
}

impl PendingRetry<'_> {
    #[must_use]
    pub fn finish(self, http: u16) -> RetryOutcome {
        let mut overlay = self.previous.clone();
        if http == 200 {
            overlay.committed.push(self.rejected);
        }
        RetryOutcome {
            overlay,
            login: http == 401,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const THINKING: NativeKind = NativeKind::AnthropicThinking { prefix_binding: 1 };

    fn route(provider: &str, wire: Wire, model: &str) -> ReplayAffinity {
        ReplayAffinity {
            provider_id: provider.into(),
            wire,
            endpoint_origin: "direct".into(),
            wire_model_id: model.into(),
            account_scope: "team".into(),
            enc_affinity_pin: "key1".into(),
            responses_framing: "standard".into(),
            thinking_enabled: true,
            replay_affecting_betas: BTreeSet::new(),
        }
    }

    fn native(source: &ReplayAffinity, kind: NativeKind, hash: &str) -> CanonicalBlock {
        CanonicalBlock::Native {
            text: format!("reason {hash}"),
            block_hash: hash.into(),
            binding: Box::new(source.clone()),
            kind,
        }
    }

    fn hashes(projected: &[ProjectedBlock]) -> Vec<&str> {
        projected
            .iter()
            .filter_map(|b| b.native.as_deref())
            .collect()
    }

    #[test]
    fn only_anthropic_thinking_allows_a_sibling_model() {
        let changes = [
            ("provider_id", json!("other")),
            ("wire", json!(Wire::Chat)),
            ("endpoint_origin", json!("alternate")),
            ("wire_model_id", json!("sibling")),
            ("account_scope", json!("other")),
            ("enc_affinity_pin", json!("key2")),
            ("responses_framing", json!("lite")),
            ("thinking_enabled", json!(false)),
            ("replay_affecting_betas", json!(["beta"])),
        ];
        for (source, kind) in [
            (route("Anthropic", Wire::Messages, "Sonnet"), THINKING),
            (
                route("OpenAI", Wire::Responses, "Codex"),
                NativeKind::EncryptedContent,
            ),
        ] {
            let affinity = json!(source);
            assert_eq!(affinity.as_object().unwrap().len(), changes.len());
            assert!(affinity_compatible(kind, &source, &source, 0));
            for (field, replacement) in &changes {
                let mut target = affinity.clone();
                target[*field] = replacement.clone();
                let target = serde_json::from_value(target).unwrap();
                assert_eq!(
                    affinity_compatible(kind, &source, &target, 0),
                    kind == THINKING && *field == "wire_model_id",
                    "{kind:?}, {field}"
                );
                assert!(!affinity_compatible(
                    NativeKind::Opaque,
                    &source,
                    &target,
                    0
                ));
            }
        }
    }

    #[test]
    fn only_newer_edits_to_earlier_canonical_blocks_invalidate_signatures() {
        let source = route("Anthropic", Wire::Messages, "Sonnet");
        let target = route("Anthropic", Wire::Messages, "Opus");
        let history = [
            CanonicalBlock::Text("user".into()),
            native(&source, THINKING, "a1"),
            CanonicalBlock::ApiRefusal("refused".into()),
            native(&source, THINKING, "a2"),
            CanonicalBlock::Text("suffix".into()),
        ];
        let overlay = ReplayOverlay::default();
        let send = |rewrites: &[u64]| project(&history, &target, rewrites, &overlay);
        assert_eq!(hashes(&send(&[1, 0, 0, 2, 3])), ["a1", "a2"]);
        assert_eq!(hashes(&send(&[1, 0, 2])), ["a1"]);
        assert!(hashes(&send(&[2, 0, 1])).is_empty());
    }

    #[test]
    fn gemini_scopes_signatures_to_provider_wire_model_and_endpoint() {
        let source = route("Google", Wire::GenerateContent, "Pro");
        assert!(gc_sig_compat(&source, &source));
        for target in [
            route("other", Wire::GenerateContent, "Pro"),
            route("Google", Wire::Interactions, "Pro"),
            route("Google", Wire::GenerateContent, "Flash"),
            ReplayAffinity {
                endpoint_origin: "Vertex".into(),
                ..source.clone()
            },
        ] {
            assert!(!gc_sig_compat(&source, &target));
        }
    }

    #[test]
    fn refusals_are_filtered_and_the_literal_skip_marker_survives_retry_and_switch() {
        let source = route("Google", Wire::GenerateContent, "Pro");
        let history = [
            CanonicalBlock::ApiRefusal("refused".into()),
            CanonicalBlock::SyntheticError("error containing refusal".into()),
            CanonicalBlock::GeminiSkip,
            native(&source, NativeKind::GeminiThought, "g"),
        ];
        let overlay = ReplayOverlay::default();
        let prefix = project(&history[..3], &source, &[], &overlay);
        let retry = begin_retry(&history, &source, &[], &overlay, "g", 400).unwrap();
        assert!(retry.projected.starts_with(&prefix));
        assert_eq!(
            retry
                .projected
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>(),
            ["error", "skip_thought_signature_validator", "reason g"]
        );
        let other = route("OpenAI", Wire::Responses, "Codex");
        assert_eq!(project(&history, &other, &[], &overlay), retry.projected);
    }

    #[test]
    fn retry_target_trace_preserves_committed_pairs_and_the_original_history() {
        let target = route("Anthropic", Wire::Messages, "Sonnet");
        let sibling = route("Anthropic", Wire::Messages, "Opus");
        let history = [
            native(&target, THINKING, "a1"),
            native(&target, THINKING, "a2"),
        ];
        let original = history.clone();
        let empty = ReplayOverlay::default();
        let retry = begin_retry(&history, &target, &[], &empty, "a1", 400).unwrap();
        assert_eq!(hashes(&retry.projected), ["a2"]);
        assert!(empty.committed().is_empty());
        let accepted = retry.finish(200).overlay;
        assert_eq!(
            accepted.committed(),
            &[RejectedSignature {
                block_hash: "a1".into(),
                target_affinity: target.clone(),
            }]
        );
        assert!(begin_retry(&history, &target, &[], &accepted, "a1", 400).is_none());
        assert!(begin_retry(&history, &target, &[], &accepted, "a2", 401).is_none());
        let retry = begin_retry(&history, &target, &[], &accepted, "a2", 400).unwrap();
        assert!(hashes(&retry.projected).is_empty());
        let failed = retry.finish(503);
        assert_eq!(failed.overlay, accepted);
        assert_eq!(
            hashes(&project(&history, &target, &[], &failed.overlay)),
            ["a2"]
        );
        assert_eq!(
            hashes(&project(&history, &sibling, &[], &failed.overlay)),
            ["a1", "a2"]
        );
        assert_eq!(history, original);
    }

    #[test]
    fn encrypted_content_is_stripped_before_a_second_401_requests_login() {
        let target = route("OpenAI", Wire::Responses, "Codex");
        let history = [native(&target, NativeKind::EncryptedContent, "enc")];
        let overlay = ReplayOverlay::default();
        for http in [200, 201, 400, 401, 503] {
            let retry = begin_retry(&history, &target, &[], &overlay, "enc", 401).unwrap();
            assert_eq!(retry.projected[0].text, "reason enc");
            assert!(retry.projected[0].native.is_none());
            let result = retry.finish(http);
            assert_eq!(result.login, http == 401);
            assert_eq!(result.overlay.committed().len(), usize::from(http == 200));
        }
    }
}
