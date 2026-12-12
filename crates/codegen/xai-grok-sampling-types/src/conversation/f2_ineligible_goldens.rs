//! Ineligible-row bodies captured at launch base
//! `c9d2cb5aecbf700e41bb128558d89cc2f667bae7`.
//!
//! The checked-in JSON is the byte pin for test 4. Compare against it.
//! Do not rewrite the files after this capture.

use super::responses::responses_route_body;
use super::*;
use crate::{ApiBackend, SamplingConfig, ToolSearchMode};
use serde_json::{Value, json};
use std::num::NonZeroU64;

fn spec(name: &str, exposure: ToolExposure) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: Some(format!("{name} description")),
        parameters: json!({"type": "object", "properties": {}}),
        exposure,
        namespace: None,
    }
}

fn catalog_without_mcp() -> Vec<ToolSpec> {
    vec![
        spec("read_file", ToolExposure::Immediate),
        spec("search_tool", ToolExposure::Immediate),
        spec("use_tool", ToolExposure::Immediate),
    ]
}

fn catalog_messages_admitted() -> Vec<ToolSpec> {
    let mut tools = catalog_without_mcp();
    tools.push(spec("crm__list_open_orders", ToolExposure::Deferred));
    tools
}

fn request(
    model: &str,
    tools: Vec<ToolSpec>,
    mode: crate::ToolSearchMode,
    admission: Option<SearchAdmission>,
) -> ConversationRequest {
    ConversationRequest {
        items: vec![ConversationItem::user("pin")],
        tools,
        hosted_tools: vec![HostedTool::WebSearch { options: None }],
        search_admission: admission,
        tool_search: mode,
        model: Some(model.to_owned()),
        ..Default::default()
    }
}

fn sampling(
    model: &str,
    backend: ApiBackend,
    mode: ToolSearchMode,
    supports_search_tool: bool,
) -> SamplingConfig {
    SamplingConfig {
        base_url: "https://example.invalid".to_owned(),
        model: model.to_owned(),
        api_backend: backend,
        tool_search: mode,
        supports_search_tool,
        context_window: NonZeroU64::new(128_000).expect("window"),
        ..Default::default()
    }
}

struct Row {
    name: &'static str,
    document: Value,
}

fn document_for(
    model: &str,
    backend: ApiBackend,
    mode: ToolSearchMode,
    supports_search_tool: bool,
    tools: Vec<ToolSpec>,
    admission: Option<SearchAdmission>,
) -> Value {
    let config = sampling(model, backend, mode, supports_search_tool);
    let specs_json = serde_json::to_value(&tools).expect("specs");
    let config_json = serde_json::to_value(&config).expect("config");
    let body = responses_route_body(&request(model, tools, mode, admission));
    json!({
        "sampling_config": config_json,
        "tool_specs": specs_json,
        "responses_body": body,
    })
}

fn rows() -> Vec<Row> {
    let server_admission = Some(SearchAdmission {
        supports_search_tool: false,
        has_searchable_tools: true,
    });
    let admitted = Some(SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    });
    let specs = [
        (
            "strict_server",
            "strict-family-row",
            ApiBackend::Responses,
            ToolSearchMode::Server,
            false,
            catalog_without_mcp(),
            server_admission,
        ),
        (
            "xai_server",
            "xai-family-row",
            ApiBackend::Responses,
            ToolSearchMode::Server,
            false,
            catalog_without_mcp(),
            server_admission,
        ),
        (
            "gpt_oss_client",
            "gpt-oss-120b",
            ApiBackend::Responses,
            ToolSearchMode::Client,
            false,
            catalog_without_mcp(),
            None,
        ),
        (
            "codex_client",
            "codex-client-row",
            ApiBackend::Responses,
            ToolSearchMode::Client,
            false,
            catalog_without_mcp(),
            None,
        ),
        (
            "codex_off",
            "codex-off-row",
            ApiBackend::Responses,
            ToolSearchMode::Off,
            false,
            catalog_without_mcp(),
            None,
        ),
        (
            "messages_admitted",
            "messages-admitted-row",
            ApiBackend::Messages,
            ToolSearchMode::Off,
            true,
            catalog_messages_admitted(),
            admitted,
        ),
        (
            "messages_unadmitted",
            "messages-unadmitted-row",
            ApiBackend::Messages,
            ToolSearchMode::Off,
            false,
            catalog_without_mcp(),
            None,
        ),
        (
            "chat_completions",
            "chat-completions-row",
            ApiBackend::ChatCompletions,
            ToolSearchMode::Off,
            true,
            catalog_without_mcp(),
            admitted,
        ),
    ];
    specs
        .into_iter()
        .map(
            |(name, model, backend, mode, supports, tools, admission)| Row {
                name,
                document: document_for(model, backend, mode, supports, tools, admission),
            },
        )
        .collect()
}

fn fixture_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/f2_ineligible_goldens")
}

#[test]
fn f2_ineligible_rows_match_launch_base_goldens() {
    let dir = fixture_dir();
    for row in rows() {
        let path = dir.join(format!("{}.json", row.name));
        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("missing golden {}: {error}", path.display())
            }),
        )
        .expect("golden json");
        assert_eq!(stored, row.document, "{}", row.name);
    }
}

#[test]
fn f2_u2_base_trace_is_the_launch_base_receipt() {
    let path = fixture_dir().join("u2-base.jsonl");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("missing u2 golden {}: {error}", path.display()));
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 603, "launch-base u2 receipt line count");
    let mut pairs = 0usize;
    let mut identities = 0usize;
    let mut responses = 0usize;
    for line in lines {
        let value: Value = serde_json::from_str(line).expect("trace line");
        match value.get("kind").and_then(Value::as_str) {
            Some("u2-pair") => pairs += 1,
            Some("u2-identity") => identities += 1,
            None if value.get("wire").and_then(Value::as_str) == Some("responses") => {
                responses += 1
            }
            other => panic!("unexpected trace kind {other:?}"),
        }
    }
    assert_eq!((pairs, identities, responses), (301, 301, 1));
}
