//! Responses content-part types are rewritten to `"text"` only when the row
//! sets `normalize_content_types = true`. There is no family-derived default:
//! every other Responses row keeps the spec `input_text` / `output_text`
//! parts, including the injected `<multi_agent_mode>` developer item.
//!
//! Separate compile unit on purpose: it only uses the public
//! `patch_responses_request` seam, so it pins observable wire bytes and not
//! the helper layout.

use serde_json::{Value, json};
use xai_grok_sampler::provider::{DAnchorState, patch_responses_request};

fn body() -> Value {
    json!({
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "again"}]}
        ]
    })
}

/// Every content part type on the wire body, injected developer item included.
fn part_types(body: &Value) -> Vec<(String, String)> {
    body["input"]
        .as_array()
        .expect("input array")
        .iter()
        .flat_map(|item| {
            let role = item["role"].as_str().unwrap_or("").to_owned();
            item["content"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(move |part| (role.clone(), part["type"].as_str().unwrap_or("").to_owned()))
        })
        .collect()
}

fn patched(family: Option<&str>, flag: bool) -> Value {
    let mut b = body();
    patch_responses_request(
        &mut b,
        family.map(Into::into),
        None,
        flag,
        None,
        &mut DAnchorState::default(),
    );
    b
}

/// The reported bug: a non-OpenAI family row (qwen) without the flag was
/// rewritten to `text` and the on-prem server answers 400 on it.
#[test]
fn family_qwen_without_flag_keeps_spec_input_text() {
    let types = part_types(&patched(Some("qwen"), false));
    assert!(
        types.iter().any(|(role, _)| role == "developer"),
        "the multi_agent_mode developer item must be injected: {types:?}"
    );
    for (role, ty) in &types {
        let want = if role == "assistant" { "output_text" } else { "input_text" };
        assert_eq!(ty, want, "qwen row without the flag must keep spec parts (role {role})");
    }
}

/// No family-derived default for any non-OpenAI family.
#[test]
fn non_openai_families_without_flag_keep_spec_parts() {
    for family in ["qwen", "glm", "google", "anthropic", "deepseek", "some-new-family"] {
        for (role, ty) in part_types(&patched(Some(family), false)) {
            assert!(
                ty == "input_text" || ty == "output_text",
                "family {family}: role {role} part rewritten to {ty:?} without the flag"
            );
        }
    }
}

/// The named opt-in still rewrites, on any family (shim rows keep working).
#[test]
fn flag_true_rewrites_every_part_to_text() {
    for family in [Some("qwen"), Some("glm"), Some("google"), Some("openai"), Some(""), None] {
        let types = part_types(&patched(family, true));
        assert!(!types.is_empty());
        for (role, ty) in types {
            assert_eq!(ty, "text", "family {family:?}: flag=true must rewrite role {role}");
        }
    }
}

/// OpenAI-native families (and the empty family) are unchanged without the flag.
#[test]
fn openai_native_families_without_flag_are_unchanged() {
    for family in [Some("openai"), Some("xai"), Some("codex"), Some(""), None] {
        for (role, ty) in part_types(&patched(family, false)) {
            let want = if role == "assistant" { "output_text" } else { "input_text" };
            assert_eq!(ty, want, "family {family:?}: role {role} must stay spec");
        }
    }
}
