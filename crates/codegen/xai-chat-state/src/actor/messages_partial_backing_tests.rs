use super::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use xai_grok_sampling_types::conversation::outbound_lint::lint_outbound_request;
use xai_grok_sampling_types::conversation::projection::Boundary;

fn replace_result(request: &mut ConversationRequest, id: &str, key: Option<&str>, names: &[&str]) {
    let position = request
        .items
        .iter()
        .position(|item| {
            item.discovery().is_some_and(|item| {
                item.kind()
                    == xai_grok_sampling_types::tool_search::ToolSearchKind::ToolSearchToolResult
                    && item.call_id() == Some(id)
            })
        })
        .unwrap();
    let mut raw = json!({
        "type":"tool_search_tool_result",
        "content":{"type":"tool_search_tool_search_result","tool_references":
            names.iter().map(|name| json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()}
    });
    if let Some(key) = key {
        raw["tool_use_id"] = json!(key);
    }
    request.items[position] = discovery_item(raw);
}

pub(super) fn assert_references(body: &Value, id: &str, expected: &[&str]) {
    let result = blocks(body)
        .into_iter()
        .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
        .unwrap();
    let names = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reference| reference["tool_name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, expected);
    assert!(
        lint_outbound_request(Boundary::Vertex, body)
            .iter()
            .all(|v| v.rule != "H-11")
    );
}

fn assert_fallback(request: &ConversationRequest, key: Option<&str>) {
    let summary = request
        .items
        .iter()
        .filter_map(ConversationItem::discovery)
        .find(|item| {
            item.kind()
                == xai_grok_sampling_types::tool_search::ToolSearchKind::ToolSearchToolResult
                && item.call_id() == key
        })
        .unwrap()
        .text_summary();
    let body = wire(request);
    let flat = blocks(&body);
    assert!(
        flat.iter()
            .any(|block| block["type"] == "text" && block["text"] == summary)
    );
    assert!(
        !flat
            .iter()
            .any(|block| block["type"] == "tool_use" && block["id"] == SECOND)
    );
    assert!(
        !flat
            .iter()
            .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == SECOND)
    );
}

#[tokio::test]
async fn t3_placeholder_reference_keeps_declared_subset() {
    let request = appended_request(
        &["DeferredToolPlaceholder", "monitor"],
        "fleet__storage_volume_size",
    )
    .await;
    let body = wire(&request);
    assert_pairs(&body);
    assert_references(&body, SECOND, &["monitor"]);
}

#[tokio::test]
async fn t4_all_unbacked_preserves_summary_and_strips_call() {
    let request = appended_request(
        &["departed_tool", "tool_search_tool_bm25"],
        "fleet__storage_volume_size",
    )
    .await;
    assert_fallback(&request, Some(SECOND));
}

#[tokio::test]
async fn t5_disconnect_keeps_declared_subset() {
    let mut request = appended_request(HAIKU_NAMES, "fleet__storage_volume_size").await;
    request
        .tools
        .retain(|tool| tool.name != "fleet__storage_volume_export");
    let expected = HAIKU_NAMES
        .iter()
        .copied()
        .filter(|name| *name != "fleet__storage_volume_export")
        .collect::<Vec<_>>();
    let body = wire(&request);
    assert_pairs(&body);
    assert_references(&body, SECOND, &expected);
}

#[tokio::test]
async fn t7_filtered_first_parallel_keeps_adjacent_pairs() {
    let mut request = appended_request(HAIKU_NAMES, "fleet__storage_volume_size").await;
    replace_result(
        &mut request,
        FIRST,
        Some(FIRST),
        &["tool_search_tool_bm25", "monitor"],
    );
    let body = wire(&request);
    assert_pairs(&body);
    assert_references(&body, FIRST, &["monitor"]);
    assert_references(&body, SECOND, HAIKU_NAMES);
}

#[tokio::test]
async fn t8_unkeyed_or_mismatched_result_preserves_fallback() {
    for key in [None, Some("missing_call")] {
        let mut request = appended_request(HAIKU_NAMES, "fleet__storage_volume_size").await;
        replace_result(&mut request, SECOND, key, &["monitor", "departed_tool"]);
        assert_fallback(&request, key);
    }
}

#[tokio::test]
async fn t9_repeated_encoding_preserves_bytes_and_input() {
    let request = appended_request(SONNET_NAMES, "fleet__storage_volume_size").await;
    let before = format!("{request:?}");
    let first = encoded(&request);
    assert_eq!(first, encoded(&request));
    assert_eq!(before, format!("{request:?}"));
    let body = serde_json::from_slice(&first).unwrap();
    assert!(
        lint_outbound_request(Boundary::Vertex, &body)
            .iter()
            .all(|v| v.rule != "H-11")
    );
}

#[tokio::test]
async fn t11_admission_off_still_filters_native_answer() {
    let mut request = appended_request(SONNET_NAMES, "fleet__storage_volume_size").await;
    request.search_admission = Some(SearchAdmission::for_row(false, &request.tools));
    let body = wire(&request);
    assert_pairs(&body);
    let expected = SONNET_NAMES
        .iter()
        .copied()
        .filter(|name| *name != "tool_search_tool_bm25")
        .collect::<Vec<_>>();
    assert_references(&body, SECOND, &expected);
}

#[tokio::test]
async fn t11_output_answer_keeps_all_or_nothing_backing() {
    let mut request = appended_request(HAIKU_NAMES, "fleet__storage_volume_size").await;
    let position = request
        .items
        .iter()
        .position(|item| {
            item.discovery().is_some_and(|item| {
                item.kind()
                    == xai_grok_sampling_types::tool_search::ToolSearchKind::ToolSearchToolResult
                    && item.call_id() == Some(SECOND)
            })
        })
        .unwrap();
    request.items[position] = discovery_item(json!({
        "type":"tool_search_output", "call_id":SECOND, "status":"in_progress", "execution":"client",
        "tools":[
            {"type":"function","name":"monitor","parameters":{"type":"object","properties":{}}},
            {"type":"function","name":"departed_tool","parameters":{"type":"object","properties":{}}}
        ]
    }));
    let summary = request.items[position].discovery().unwrap().text_summary();
    let body = wire(&request);
    assert!(
        blocks(&body)
            .iter()
            .any(|block| block["type"] == "text" && block["text"] == summary)
    );
    assert!(
        !blocks(&body)
            .iter()
            .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == SECOND)
    );
    assert!(
        !blocks(&body)
            .iter()
            .any(|block| block["type"] == "tool_use" && block["id"] == SECOND)
    );
}

#[tokio::test]
async fn a1_native_result_keeps_materialised_backing() {
    let mut request = appended_request(HAIKU_NAMES, "fleet__storage_volume_size").await;
    let materialised = "materialised_lookup";
    assert!(request.tools.iter().all(|tool| tool.name != materialised));
    let insertion = request
        .items
        .iter()
        .position(|item| {
            item.discovery().is_some_and(|item| {
                item.kind() == xai_grok_sampling_types::tool_search::ToolSearchKind::ServerToolUse
                    && item.call_id() == Some(FIRST)
            })
        })
        .unwrap();
    request.items.insert(
        insertion,
        discovery_item(json!({
            "type":"tool_search_output", "call_id":"materialised_search",
            "status":"completed", "execution":"client",
            "tools":[{"type":"function", "name":materialised,
                "description":"Synthetic materialised tool",
                "parameters":{"type":"object","properties":{}}}]
        })),
    );
    replace_result(
        &mut request,
        SECOND,
        Some(SECOND),
        &[materialised, "undeclared_lookup"],
    );
    // An unpaired output alone must never authorize a declaration.
    let orphan = wire(&request);
    assert!(
        orphan["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"] != materialised)
    );
    request.items.insert(
        insertion,
        discovery_item(json!({
        "type":"tool_search_call", "call_id":"materialised_search",
        "status":"completed", "execution":"client", "arguments":{"query":"lookup"}
        })),
    );
    let body = wire(&request);
    assert_pairs(&body);
    assert_references(&body, SECOND, &[materialised]);
    let declaration = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == materialised)
        .unwrap();
    assert_eq!(
        declaration["input_schema"],
        json!({"type":"object","properties":{}})
    );
}

#[derive(Clone, Default)]
struct WarningCapture(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }
}

impl Subscriber for WarningCapture {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }

    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::WARN)
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }
}

#[tokio::test]
async fn t10_filtering_warning_counts_distinct_names_once() {
    for names in [
        &[
            "monitor",
            "departed_a",
            "departed_a",
            "departed_b",
            "monitor",
        ][..],
        &["monitor"][..],
    ] {
        let request = appended_request(names, "fleet__storage_volume_size").await;
        let capture = WarningCapture::default();
        let body = {
            // Keep callsite registration outside concurrent fixture encodes.
            let _guard = ENCODER_LOCK.lock().unwrap();
            tracing::subscriber::with_default(capture.clone(), || {
                serde_json::from_slice(&encoded_unlocked(&request)).unwrap()
            })
        };
        assert_pairs(&body);
        assert_references(&body, SECOND, &["monitor"]);
        let events = capture.0.lock().unwrap();
        let filtered = events
            .iter()
            .filter(|fields| {
                fields.get("message").is_some_and(|message| {
                    message.contains("D2 discovery answer references filtered")
                })
            })
            .collect::<Vec<_>>();
        if names.len() == 1 {
            assert!(filtered.is_empty());
        } else {
            assert_eq!(filtered.len(), 1, "captured fixture warnings: {events:?}");
            assert_eq!(filtered[0].get("n_dropped").unwrap(), "2");
            assert_eq!(
                filtered[0].get("dropped_names").unwrap(),
                "[\"departed_a\", \"departed_b\"]"
            );
        }
    }
}
