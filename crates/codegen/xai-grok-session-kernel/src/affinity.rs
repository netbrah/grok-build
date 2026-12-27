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

impl ReplayAffinity {
    pub fn opaque_compatible(&self, target: &Self) -> bool {
        self == target && self.is_complete()
    }

    pub(crate) fn is_complete(&self) -> bool {
        !self.provider_id.is_empty()
            && !self.endpoint_origin.is_empty()
            && !self.wire_model_id.is_empty()
            && !self.account_scope.is_empty()
            && !self.enc_affinity_pin.is_empty()
            && !self.responses_framing.is_empty()
            && self
                .replay_affecting_betas
                .iter()
                .all(|beta| !beta.is_empty())
    }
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

    fn insert(&mut self, rejection: RejectedSignature) {
        if !self.committed.contains(&rejection) {
            self.committed.push(rejection);
        }
    }

    /// Fold durable overlays in journal order, including repeated deliveries.
    pub fn merge(&mut self, accepted: &Self) {
        for rejection in &accepted.committed {
            self.insert(rejection.clone());
        }
    }

    fn suppressed_hashes(&self, target: &ReplayAffinity) -> BTreeSet<&str> {
        self.committed
            .iter()
            .filter(|rejection| rejection.target_affinity == *target)
            .map(|rejection| rejection.block_hash.as_str())
            .collect()
    }
}

pub fn gc_sig_compat(source: &ReplayAffinity, target: &ReplayAffinity) -> bool {
    matches!(source.wire, Wire::GenerateContent | Wire::Interactions)
        && source.opaque_compatible(target)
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
                && source.is_complete()
                && target.is_complete()
                && source.wire == Wire::Messages
                && target.wire == Wire::Messages
                && source.provider_id == target.provider_id
                && source.endpoint_origin == target.endpoint_origin
                && source.account_scope == target.account_scope
                && source.enc_affinity_pin == target.enc_affinity_pin
                && source.responses_framing == target.responses_framing
                && source.thinking_enabled
                && target.thinking_enabled
                && source.replay_affecting_betas == target.replay_affecting_betas
        }
        NativeKind::GeminiThought => gc_sig_compat(source, target),
        NativeKind::EncryptedContent | NativeKind::Opaque => source.opaque_compatible(target),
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryContext<'a> {
    pub attempt_id: u64,
    pub head: u64,
    pub binding: &'a ReplayAffinity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryTerminal {
    Completed,
    Failed,
    UnexpectedEof,
    Cancelled,
}

/// Dropping a pending retry, including after successful HTTP headers, commits nothing.
#[derive(Debug)]
pub struct PendingRetry<'a> {
    pub projected: Vec<ProjectedBlock>,
    context: RetryContext<'a>,
    block_hash: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RetryOutcome {
    pub accepted: bool,
    pub login: bool,
}

/// Stage a provider rejection only for a visible sidecar. An initial 401
/// qualifies for a strip-before-login retry only on encrypted reasoning.
pub fn begin_retry<'a>(
    blocks: &[CanonicalBlock],
    context: RetryContext<'a>,
    rewrites: &[u64],
    overlay: &ReplayOverlay,
    block_hash: &str,
    http: u16,
) -> Option<PendingRetry<'a>> {
    if !matches!(http, 400 | 401) {
        return None;
    }
    let (projected, stripped) =
        project_with_retry(blocks, context.binding, rewrites, overlay, Some(block_hash));
    let kind = stripped?;
    if http == 401 && kind != NativeKind::EncryptedContent {
        return None;
    }
    Some(PendingRetry {
        projected,
        context,
        block_hash: block_hash.to_owned(),
    })
}

impl PendingRetry<'_> {
    /// Apply to the latest overlay so other completed retries survive this one.
    #[must_use]
    pub fn finish(
        self,
        current: RetryContext<'_>,
        http: u16,
        terminal: RetryTerminal,
        overlay: &mut ReplayOverlay,
    ) -> RetryOutcome {
        let matches = self.context == current;
        let accepted = matches && http == 200 && terminal == RetryTerminal::Completed;
        if accepted {
            overlay.insert(RejectedSignature {
                block_hash: self.block_hash,
                target_affinity: self.context.binding.clone(),
            });
        }
        RetryOutcome {
            accepted,
            login: matches && http == 401 && terminal == RetryTerminal::Failed,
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

    fn context(binding: &ReplayAffinity) -> RetryContext<'_> {
        RetryContext {
            attempt_id: 10,
            head: 3,
            binding,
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
                route("Google", Wire::GenerateContent, "Pro"),
                NativeKind::GeminiThought,
            ),
            (
                route("Google", Wire::Interactions, "Pro"),
                NativeKind::GeminiThought,
            ),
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
    fn gemini_requires_a_known_scope_and_the_same_google_wire() {
        let mut source = route("Google", Wire::GenerateContent, "Pro");
        let interactions = route("Google", Wire::Interactions, "Pro");
        assert!(!gc_sig_compat(&source, &interactions));
        source.account_scope.clear();
        assert!(!gc_sig_compat(&source, &source));
        let other = route("other", Wire::Chat, "Pro");
        assert!(!gc_sig_compat(&other, &other));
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
        let retry = begin_retry(&history, context(&source), &[], &overlay, "g", 400).unwrap();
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
        let retry = begin_retry(&history, context(&target), &[], &empty, "a1", 400).unwrap();
        assert_eq!(hashes(&retry.projected), ["a2"]);
        assert!(empty.committed().is_empty());
        let mut accepted = empty.clone();
        assert!(
            retry
                .finish(
                    context(&target),
                    200,
                    RetryTerminal::Completed,
                    &mut accepted
                )
                .accepted
        );
        assert_eq!(
            accepted.committed(),
            &[RejectedSignature {
                block_hash: "a1".into(),
                target_affinity: target.clone(),
            }]
        );
        assert!(begin_retry(&history, context(&target), &[], &accepted, "a1", 400).is_none());
        assert!(begin_retry(&history, context(&target), &[], &accepted, "a2", 401).is_none());
        let retry = begin_retry(&history, context(&target), &[], &accepted, "a2", 400).unwrap();
        assert!(hashes(&retry.projected).is_empty());
        let mut failed = accepted.clone();
        assert!(
            !retry
                .finish(context(&target), 503, RetryTerminal::Failed, &mut failed)
                .accepted
        );
        assert_eq!(failed, accepted);
        assert_eq!(hashes(&project(&history, &target, &[], &failed)), ["a2"]);
        assert_eq!(
            hashes(&project(&history, &sibling, &[], &failed)),
            ["a1", "a2"]
        );
        assert_eq!(history, original);
    }

    #[test]
    fn headers_and_stale_terminals_cannot_accept_a_retry() {
        use RetryTerminal::*;
        let target = route("Anthropic", Wire::Messages, "Sonnet");
        let other = route("Anthropic", Wire::Messages, "Opus");
        let history = [native(&target, THINKING, "a1")];
        let mut overlay = ReplayOverlay::default();
        let started = context(&target);
        drop(begin_retry(&history, started, &[], &overlay, "a1", 400).unwrap());
        for (current, terminal) in [
            (started, Failed),
            (started, UnexpectedEof),
            (started, Cancelled),
            (
                RetryContext {
                    attempt_id: 11,
                    ..started
                },
                Completed,
            ),
            (RetryContext { head: 4, ..started }, Completed),
            (context(&other), Completed),
        ] {
            let retry = begin_retry(&history, started, &[], &overlay, "a1", 400).unwrap();
            assert!(!retry.finish(current, 200, terminal, &mut overlay).accepted);
            assert!(overlay.committed().is_empty());
        }
    }

    #[test]
    fn pending_retries_and_journal_replay_union_suppressions_by_hash_and_binding() {
        let target = route("Anthropic", Wire::Messages, "Sonnet");
        let other = route("Anthropic", Wire::Messages, "Opus");
        let history = [
            native(&target, THINKING, "a1"),
            native(&target, THINKING, "a2"),
        ];
        let empty = ReplayOverlay::default();
        let mut overlay = empty.clone();
        let mut separate = empty.clone();
        for (attempt_id, binding, hash, destination) in [
            (1, &target, "a1", &mut overlay),
            (2, &other, "a1", &mut separate),
        ] {
            let ctx = RetryContext {
                attempt_id,
                ..context(binding)
            };
            let retry = begin_retry(&history, ctx, &[], &empty, hash, 400).unwrap();
            assert!(
                retry
                    .finish(ctx, 200, RetryTerminal::Completed, destination)
                    .accepted
            );
        }
        for (attempt_id, hash) in [(3, "a2"), (4, "a1")] {
            let ctx = RetryContext {
                attempt_id,
                ..context(&target)
            };
            let retry = begin_retry(&history, ctx, &[], &empty, hash, 400).unwrap();
            assert!(
                retry
                    .finish(ctx, 200, RetryTerminal::Completed, &mut overlay)
                    .accepted
            );
        }
        overlay.merge(&separate);
        overlay.merge(&separate);
        assert_eq!(overlay.committed().len(), 3);
        assert!(hashes(&project(&history, &target, &[], &overlay)).is_empty());
        assert_eq!(hashes(&project(&history, &other, &[], &overlay)), ["a2"]);
    }

    #[test]
    fn encrypted_content_is_stripped_before_a_second_401_requests_login() {
        let target = route("OpenAI", Wire::Responses, "Codex");
        let history = [native(&target, NativeKind::EncryptedContent, "enc")];
        let overlay = ReplayOverlay::default();
        for http in [200, 201, 400, 401, 503] {
            let retry = begin_retry(&history, context(&target), &[], &overlay, "enc", 401).unwrap();
            assert_eq!(retry.projected[0].text, "reason enc");
            assert!(retry.projected[0].native.is_none());
            let mut current = overlay.clone();
            let terminal = if http == 200 {
                RetryTerminal::Completed
            } else {
                RetryTerminal::Failed
            };
            let result = retry.finish(context(&target), http, terminal, &mut current);
            assert_eq!(result.login, http == 401);
            assert_eq!(current.committed().len(), usize::from(http == 200));
        }
    }

    #[test]
    fn anthropic_thinking_requires_complete_identities_and_thinking_enabled() {
        let base = ReplayAffinity {
            thinking_enabled: true,
            ..route("Anthropic", Wire::Messages, "claude-opus")
        };
        let kind = NativeKind::AnthropicThinking { prefix_binding: 1 };
        assert!(affinity_compatible(kind, &base, &base, 1));

        // Both thinking_enabled == false must NOT match (P1-8).
        let disabled = ReplayAffinity {
            thinking_enabled: false,
            ..base.clone()
        };
        assert!(!affinity_compatible(kind, &disabled, &disabled, 1));
        assert!(!affinity_compatible(kind, &base, &disabled, 1));
        assert!(!affinity_compatible(kind, &disabled, &base, 1));

        // Same-empty and one-empty required identity fields must NOT match (P1-8 / F33).
        let empty_variants = [
            ReplayAffinity {
                provider_id: String::new(),
                ..base.clone()
            },
            ReplayAffinity {
                endpoint_origin: String::new(),
                ..base.clone()
            },
            ReplayAffinity {
                wire_model_id: String::new(),
                ..base.clone()
            },
            ReplayAffinity {
                account_scope: String::new(),
                ..base.clone()
            },
            ReplayAffinity {
                enc_affinity_pin: String::new(),
                ..base.clone()
            },
            ReplayAffinity {
                responses_framing: String::new(),
                ..base.clone()
            },
        ];
        for incomplete in &empty_variants {
            assert!(
                !affinity_compatible(kind, incomplete, incomplete, 1),
                "two incomplete bindings must not match: {incomplete:?}"
            );
            assert!(!affinity_compatible(kind, incomplete, &base, 1));
            assert!(!affinity_compatible(kind, &base, incomplete, 1));
        }
    }
}
