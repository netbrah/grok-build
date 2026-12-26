//! Shared size-bounding for MCP/text tool output.
//!
//! Large payloads (e.g. Sentry attachment base64 resources) must not land
//! fully in chat state: they inflate the token estimate and trigger premature
//! auto-compact.
//!
//! # Configurable limit
//!
//! Default [`MCP_MAX_OUTPUT_BYTES`] (20_000). Effective limit (highest first):
//!
//! 1. [`TruncationCfg`](crate::types::resources::TruncationCfg) per-tool /
//!    MCP-specific (`mcp_max_output_bytes` — e.g. a winning repo-level
//!    `[mcp] max_output_bytes`, seeded per session by the shell) / default,
//!    when present in resources
//! 2. Host-seeded effective limit via [`set_mcp_max_output_bytes`] (host
//!    resolves requirements > env > config > remote config > default once at
//!    bootstrap / remote-config refresh and stores the result)
//! 3. When host has not seeded (`0`): env
//!    [`ENV_GROK_MAX_MCP_OUTPUT_BYTES`] / [`ENV_MAX_MCP_OUTPUT_BYTES`]
//! 4. Built-in default

use std::sync::atomic::{AtomicUsize, Ordering};

use xai_tool_runtime::ToolCallContext;

use crate::types::output::{MCPOutputDetails, ToolOutput};
use crate::util::base64_images::{ExtractionResult, extract_base64_images};
use crate::util::spill::SpillContext;

/// Default inline limit for MCP tool output in chat state (bytes, not tokens).
pub const MCP_MAX_OUTPUT_BYTES: usize = 20_000;

/// Env override for the MCP inline output cap (bytes).
/// Some agents use `MAX_MCP_OUTPUT_TOKENS`; we bound by **bytes** because
/// truncation is byte-oriented (`truncate_str`).
pub const ENV_MAX_MCP_OUTPUT_BYTES: &str = "MAX_MCP_OUTPUT_BYTES";

/// Grok-native env override for the MCP inline output cap (bytes).
pub const ENV_GROK_MAX_MCP_OUTPUT_BYTES: &str = "GROK_MAX_MCP_OUTPUT_BYTES";

/// Process-wide effective limit. `0` = host has not seeded; fall through to
/// env / default. The shell writes the *fully resolved* stack here so free-
/// function tool dispatch (no live `Config`) sees the same value.
static EFFECTIVE_MCP_MAX_OUTPUT_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Host (shell) sets the fully-resolved MCP output cap in bytes. Pass the already-resolved limit
/// (requirements > env > config > remote config > default). Pass `0` only in tests to clear and
/// fall through to env / default.
pub fn set_mcp_max_output_bytes(bytes: usize) {
    EFFECTIVE_MCP_MAX_OUTPUT_BYTES.store(bytes, Ordering::Relaxed);
}

/// Parse a positive byte limit from an env var. Zero / unparseable → `None`.
fn parse_positive_bytes_env(name: &str) -> Option<usize> {
    let raw = std::env::var(name).ok()?;
    let n = raw.trim().parse::<u64>().ok()?;
    usize::try_from(n).ok().filter(|n| *n > 0)
}

/// Env tier: `GROK_MAX_MCP_OUTPUT_BYTES` then `MAX_MCP_OUTPUT_BYTES`. Grok-native wins when both
/// are set. Positive integers only. Used by the shell resolver and as the standalone fallback when
/// the host has not called [`set_mcp_max_output_bytes`].
pub fn mcp_max_output_bytes_from_env() -> Option<usize> {
    parse_positive_bytes_env(ENV_GROK_MAX_MCP_OUTPUT_BYTES)
        .or_else(|| parse_positive_bytes_env(ENV_MAX_MCP_OUTPUT_BYTES))
}

/// Effective MCP inline output cap for this process.
///
/// Host-seeded value if set; otherwise env; otherwise [`MCP_MAX_OUTPUT_BYTES`].
pub fn mcp_max_output_bytes() -> usize {
    match EFFECTIVE_MCP_MAX_OUTPUT_BYTES.load(Ordering::Relaxed) {
        0 => mcp_max_output_bytes_from_env().unwrap_or(MCP_MAX_OUTPUT_BYTES),
        n => n,
    }
}

pub struct McpTruncateContext {
    max_output_bytes: usize,
    spill: SpillContext,
}

impl McpTruncateContext {
    pub async fn from_tool_ctx(ctx: &ToolCallContext, tool_key: &str) -> Self {
        let default = mcp_max_output_bytes();
        let max_output_bytes = match crate::types::tool_metadata::shared_resources(ctx) {
            Ok(res) => res
                .lock()
                .await
                .get::<crate::types::resources::TruncationCfg>()
                .map(|cfg| cfg.0.mcp_max_output_bytes_for(tool_key, default))
                .unwrap_or(default),
            Err(_) => default,
        };
        Self {
            max_output_bytes,
            spill: SpillContext::from_call(ctx),
        }
    }
}

/// Extract images before previewing so the model receives the original media.
pub async fn truncate_tool_output(
    mut output: ToolOutput,
    trunc_ctx: &McpTruncateContext,
) -> ToolOutput {
    match &mut output {
        ToolOutput::MCP(mcp) => {
            let raw = match mcp.output_mut() {
                MCPOutputDetails::OkayOutput(t) | MCPOutputDetails::Error(t) => std::mem::take(t),
            };
            let ExtractionResult { text, images } = extract_base64_images(raw);
            mcp.extracted_images.extend(images);
            let text = trunc_ctx
                .spill
                .render(&text, trunc_ctx.max_output_bytes)
                .await;
            match mcp.output_mut() {
                MCPOutputDetails::OkayOutput(t) | MCPOutputDetails::Error(t) => {
                    *t = text;
                }
            }
        }
        ToolOutput::Text(text_out) => {
            text_out.text = trunc_ctx
                .spill
                .render(&text_out.text, trunc_ctx.max_output_bytes)
                .await;
        }
        _ => {}
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::base64_images::IMAGE_CONTENT_PLACEHOLDER;

    use crate::util::spill::tests::{REFERENCE, Store};

    fn config(max_output_bytes: usize) -> McpTruncateContext {
        McpTruncateContext {
            max_output_bytes,
            spill: SpillContext::new(std::sync::Arc::new(Store::default())),
        }
    }

    /// Serialize tests that mutate the process-global effective limit / env.
    fn with_mcp_limit_lock<R>(f: impl FnOnce() -> R) -> R {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        f()
    }

    #[test]
    fn host_set_overrides_env_fallback() {
        with_mcp_limit_lock(|| {
            let prev = EFFECTIVE_MCP_MAX_OUTPUT_BYTES.load(Ordering::Relaxed);
            // Clear host seed; with no env, effective limit is the built-in default.
            set_mcp_max_output_bytes(0);
            let prev_max = std::env::var(ENV_MAX_MCP_OUTPUT_BYTES).ok();
            let prev_grok = std::env::var(ENV_GROK_MAX_MCP_OUTPUT_BYTES).ok();
            unsafe {
                std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES);
                std::env::remove_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES);
            }
            assert_eq!(
                mcp_max_output_bytes(),
                MCP_MAX_OUTPUT_BYTES,
                "unset host + unset env → built-in default"
            );

            set_mcp_max_output_bytes(10_000);
            assert_eq!(mcp_max_output_bytes(), 10_000, "host seed wins over env");

            set_mcp_max_output_bytes(0);
            assert_eq!(
                mcp_max_output_bytes(),
                MCP_MAX_OUTPUT_BYTES,
                "cleared host falls through to default"
            );

            unsafe {
                match prev_max {
                    Some(v) => std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES),
                }
                match prev_grok {
                    Some(v) => std::env::set_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES),
                }
            }
            set_mcp_max_output_bytes(prev);
        });
    }

    #[test]
    fn env_parser_rejects_zero_and_junk() {
        with_mcp_limit_lock(|| {
            let prev_max = std::env::var(ENV_MAX_MCP_OUTPUT_BYTES).ok();
            let prev_grok = std::env::var(ENV_GROK_MAX_MCP_OUTPUT_BYTES).ok();
            unsafe {
                std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES);
                std::env::remove_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES);
            }
            assert_eq!(mcp_max_output_bytes_from_env(), None);

            unsafe { std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, "0") };
            assert_eq!(mcp_max_output_bytes_from_env(), None);

            unsafe { std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, "not-a-number") };
            assert_eq!(mcp_max_output_bytes_from_env(), None);

            unsafe { std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, "12345") };
            assert_eq!(mcp_max_output_bytes_from_env(), Some(12_345));

            // GROK_* wins over MAX_* when both set.
            unsafe { std::env::set_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES, "99999") };
            assert_eq!(mcp_max_output_bytes_from_env(), Some(99_999));

            unsafe { std::env::remove_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES) };
            assert_eq!(mcp_max_output_bytes_from_env(), Some(12_345));

            unsafe {
                match prev_max {
                    Some(v) => std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES),
                }
                match prev_grok {
                    Some(v) => std::env::set_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_GROK_MAX_MCP_OUTPUT_BYTES),
                }
            }
        });
    }

    #[tokio::test]
    async fn boundary_exact_limit_untouched_one_over_spills() {
        let cfg = config(256);
        let at = truncate_tool_output(ToolOutput::Text("a".repeat(256).into()), &cfg).await;
        assert_eq!(at.to_prompt_format(), "a".repeat(256));
        assert!(cfg.spill.read(REFERENCE).await.is_err());
        let over = truncate_tool_output(ToolOutput::Text("b".repeat(257).into()), &cfg).await;
        let text = over.to_prompt_format();
        assert!(text.len() <= 256);
        assert!(text.contains(REFERENCE));
        assert_eq!(cfg.spill.read(REFERENCE).await.unwrap(), "b".repeat(257));
    }

    #[tokio::test]
    async fn non_text_variant_passes_through() {
        let cfg = config(1);

        let out = truncate_tool_output(
            ToolOutput::SearchTool(crate::types::output::SearchToolOutput {
                result_count: 1,
                content: "anything".to_string(),
            }),
            &cfg,
        )
        .await;

        let ToolOutput::SearchTool(s) = out else {
            panic!("expected SearchTool");
        };
        assert_eq!(s.content, "anything", "passthrough leaves content intact");
    }

    #[tokio::test]
    async fn mcp_data_uri_image_survives_truncate_intact() {
        let max = 20_000;
        let cfg = config(max);

        let payload = "A".repeat(100_000);
        let prose = "x".repeat(30_000);
        let full = format!("before data:image/png;base64,{payload} after\n{prose}");
        assert!(
            full.len() > max,
            "fixture must exceed inline cap (got {})",
            full.len()
        );

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "browser_screenshot".into(),
                "browser-use".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert_eq!(mcp.extracted_images.len(), 1);
        let Some(img) = mcp.extracted_images.first() else {
            panic!("expected extracted image");
        };
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(img.data, payload);
        assert_eq!(img.data.len(), 100_000);

        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        assert!(
            text.contains(IMAGE_CONTENT_PLACEHOLDER),
            "data URI replaced with placeholder"
        );
        assert!(
            !text.contains("data:image"),
            "no data URI left for session mid-chop extraction"
        );
        assert!(
            !text.contains(&payload),
            "full payload must not remain inline"
        );
        assert!(text.len() <= max);
        assert!(text.contains(REFERENCE));
        let dump_text = cfg.spill.read(REFERENCE).await.unwrap();
        assert!(
            dump_text.contains(IMAGE_CONTENT_PLACEHOLDER),
            "dump should keep the placeholder"
        );
        assert!(
            !dump_text.contains("data:image"),
            "dump must not re-embed the data URI"
        );
        assert!(
            !dump_text.contains(&payload),
            "dump must not contain the raw base64 payload"
        );
        assert!(
            dump_text.contains(&prose),
            "dump keeps full post-extraction prose (not the truncated preview)"
        );
    }

    #[tokio::test]
    async fn mcp_image_only_under_cap_still_extracts() {
        let cfg = config(20_000);
        let payload = "B".repeat(50_000);
        let full = format!("data:image/jpeg;base64,{payload}");

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "shot".into(),
                "srv".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert_eq!(mcp.extracted_images.len(), 1);
        let Some(img) = mcp.extracted_images.first() else {
            panic!("expected extracted image");
        };
        assert_eq!(img.mime_type, "image/jpeg");
        assert_eq!(img.data, payload);

        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        assert_eq!(text, IMAGE_CONTENT_PLACEHOLDER);
        assert!(!text.contains(REFERENCE));
    }

    #[tokio::test]
    async fn mcp_multi_image_extract_then_truncate() {
        let max = 20_000;
        let cfg = config(max);

        let p1 = "A".repeat(40_000);
        let p2 = "B".repeat(50_000);
        let prose = "z".repeat(25_000);
        let full =
            format!("one data:image/png;base64,{p1} two data:image/jpeg;base64,{p2} end\n{prose}");

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "multi".into(),
                "srv".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert_eq!(mcp.extracted_images.len(), 2);
        let [png, jpeg] = mcp.extracted_images.as_slice() else {
            panic!("expected two extracted images: {:?}", mcp.extracted_images);
        };
        assert_eq!(png.mime_type, "image/png");
        assert_eq!(png.data, p1);
        assert_eq!(jpeg.mime_type, "image/jpeg");
        assert_eq!(jpeg.data, p2);

        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        assert_eq!(text.matches(IMAGE_CONTENT_PLACEHOLDER).count(), 2);
        assert!(!text.contains("data:image"));
        assert!(!text.contains(&p1));
        assert!(!text.contains(&p2));
        assert!(text.contains(REFERENCE));

        let dump = cfg.spill.read(REFERENCE).await.unwrap();
        assert_eq!(dump.matches(IMAGE_CONTENT_PLACEHOLDER).count(), 2);
        assert!(!dump.contains("data:image"));
    }

    #[tokio::test]
    async fn mcp_error_path_extracts_before_truncate() {
        let max = 20_000;
        let cfg = config(max);

        let payload = "C".repeat(80_000);
        let prose = "e".repeat(30_000);
        // Space terminator so LF-wrapped prose is not absorbed into the payload.
        let full = format!(
            "err data:image/png;base64,{payload} done\n{prose}\nBearer {}",
            "q".repeat(42)
        );

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::errored(
                "failing_tool".into(),
                "srv".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert!(mcp.is_error);
        let stored = cfg.spill.read(REFERENCE).await.unwrap();
        assert!(stored.contains("[REDACTED_SECRET]"));
        assert!(!stored.contains(&"q".repeat(20)));
        assert_eq!(mcp.extracted_images.len(), 1);
        let Some(img) = mcp.extracted_images.first() else {
            panic!("expected extracted image");
        };
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(img.data, payload);

        let MCPOutputDetails::Error(text) = mcp.output() else {
            panic!("expected Error");
        };
        assert!(text.contains(IMAGE_CONTENT_PLACEHOLDER));
        assert!(!text.contains("data:image"));
        assert!(!text.contains(&payload));
        assert!(text.contains(REFERENCE));
    }
}
