use super::*;
use bytes::Bytes;
use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
use opentelemetry_http::HttpClient as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const URL: &str = "https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces";
const KEY: &str = "fixture-langsmith-key";

// The product allowlist lives in telemetry. Foundation tests inject a policy
// using the shared secret scrubber to check export ordering without owning it.
fn redact_fixture_span_attributes(batch: &mut [opentelemetry_sdk::trace::SpanData]) {
    for span in batch {
        for attribute in &mut span.attributes {
            if let opentelemetry::Value::String(value) = &mut attribute.value
                && let Some(redacted) = crate::redact_common::redact_owned(value.as_str())
            {
                *value = redacted.into();
            }
        }
    }
}

fn selected(url: &str, key: &str, enabled: &str) -> Selection {
    select(url, &[], |name| match name {
        "LANGSMITH_API_KEY" => Some(key.into()),
        "LANGSMITH_TRACING" => Some(enabled.into()),
        _ => None,
    })
}

#[test]
fn destination_and_opt_in_are_fail_closed() {
    assert!(matches!(selected(URL, KEY, "true"), Selection::Export(_)));
    for url in [
        "http://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces",
        "https://langsmith.ai.eng.redacted.invalid.com:8443/api/v1/otel/v1/traces",
        "https://user@langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces",
        "https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces?query=1",
        "https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces#fragment",
        "https://langsmith.ai.eng.redacted.invalid.com/wrong",
    ] {
        assert!(matches!(selected(url, KEY, "true"), Selection::Disabled(_)));
    }
    assert!(matches!(
        selected(
            "https://langsmith.ai.eng.redacted.invalid.com.evil.invalid/",
            KEY,
            "true"
        ),
        Selection::Native
    ));
    for key in ["", "key\nvalue", "key,value"] {
        assert!(matches!(selected(URL, key, "true"), Selection::Disabled(_)));
    }
    assert!(matches!(
        selected(URL, KEY, "false"),
        Selection::Disabled(_)
    ));
}

#[test]
fn private_and_native_headers_are_separated() {
    let mut headers = vec![
        ("Authorization".into(), "Bearer native-fixture".into()),
        ("x-userid".into(), "native-user".into()),
        ("x-api-key".into(), KEY.into()),
        ("langsmith-project".into(), "ApeXAI".into()),
    ];
    let Selection::Export(private) = select(URL, &headers, |name| {
        Some(
            if name == "LANGSMITH_TRACING" {
                "true"
            } else {
                KEY
            }
            .into(),
        )
    }) else {
        panic!("private exporter selection")
    };
    assert_eq!(private.len(), 2);
    assert_eq!(private["x-api-key"], KEY);
    assert_eq!(private["Langsmith-Project"], "ApeXAI");
    remove_private_headers(&mut headers, Some(KEY));
    assert_eq!(headers.len(), 2);
    assert!(
        headers
            .iter()
            .all(|(name, _)| name != "x-api-key" && !name.starts_with("langsmith-"))
    );
}

#[derive(Clone, Default)]
struct RecordingClient(Arc<Mutex<Vec<http::Request<Bytes>>>>);

impl std::fmt::Debug for RecordingClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecordingClient")
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl opentelemetry_http::HttpClient for RecordingClient {
    async fn send_bytes(
        &self,
        request: http::Request<Bytes>,
    ) -> Result<http::Response<Bytes>, opentelemetry_http::HttpError> {
        self.0.lock().expect("requests lock").push(request);
        Ok(http::Response::builder()
            .status(200)
            .body(Bytes::from_static(b"{}"))
            .expect("response"))
    }
}

#[tokio::test]
async fn private_client_replaces_inherited_auth_and_metadata_headers() {
    let recording = RecordingClient::default();
    let Selection::Export(headers) = selected(URL, KEY, "true") else {
        panic!("selection")
    };
    let client = PrivateHttpClient {
        inner: recording.clone(),
        headers: private_http_headers(headers).expect("private headers"),
    };
    assert!(!format!("{client:?}").contains(KEY));
    for encoding in ["gzip", "zstd", "unapproved-fixture"] {
        let request = http::Request::builder()
            .uri(URL)
            .header("authorization", "Bearer native-fixture")
            .header("x-xai-token-auth", "native-fixture")
            .header("x-userid", "native-user")
            .header("x-api-key", "other-fixture-key")
            .header("langsmith-agent-id", "other-fixture-agent")
            .header("x-unapproved", "unapproved-fixture")
            .header("content-encoding", encoding)
            .body(Bytes::from_static(b"{}"))
            .expect("synthetic request");
        client.send_bytes(request).await.expect("recorded request");
    }
    let requests = recording.0.lock().expect("requests lock");
    for (request, encoding) in requests.iter().zip(["gzip", "zstd", "unapproved-fixture"]) {
        assert!(
            request.headers()["x-api-key"] == KEY,
            "private key header mismatch"
        );
        assert_eq!(request.headers()["content-type"], "application/json");
        assert!(!request.headers().contains_key("authorization"));
        assert!(!request.headers().contains_key("x-xai-token-auth"));
        assert!(!request.headers().contains_key("x-userid"));
        assert!(!request.headers().contains_key("x-unapproved"));
        assert!(!request.headers().contains_key("langsmith-agent-id"));
        if encoding == "unapproved-fixture" {
            assert!(!request.headers().contains_key("content-encoding"));
        } else {
            assert_eq!(request.headers()["content-encoding"], encoding);
        }
    }
}

#[test]
fn private_client_rejects_unapproved_programmatic_headers() {
    for name in [
        "Authorization",
        "x-userid",
        "x-extra",
        "langsmith-project\ninvalid",
    ] {
        assert!(private_http_headers(HashMap::from([(name.into(), "fixture".into())])).is_err());
    }
    assert!(
        private_http_headers(HashMap::from([(
            "x-api-key".into(),
            "fixture\ninvalid".into()
        )]))
        .is_err()
    );
}

#[test]
fn actual_sdk_export_uses_only_private_auth_and_injected_redaction() {
    let client = RecordingClient::default();
    let Selection::Export(headers) = selected(URL, KEY, "true") else {
        panic!("selection")
    };
    let redactions = Arc::new(AtomicUsize::new(0));
    let observed_redactions = redactions.clone();
    let exporter = build_exporter(
        URL,
        headers,
        client.clone(),
        Arc::new(move |batch| {
            observed_redactions.fetch_add(1, Ordering::SeqCst);
            redact_fixture_span_attributes(batch);
        }),
    )
    .expect("exporter");
    assert!(!format!("{exporter:?}").contains(KEY));
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(exporter)
        .build();
    let secret = format!("sk-{}", "a".repeat(48));
    let mut span = provider.tracer("private-test").start("synthetic");
    span.set_attribute(opentelemetry::KeyValue::new("test.value", secret.clone()));
    span.set_attribute(opentelemetry::KeyValue::new("tool_use_id", secret.clone()));
    span.set_attribute(opentelemetry::KeyValue::new(
        "session_id",
        "c60591ca-0691-47bf-a383-b24f7de250d5",
    ));
    span.set_attribute(opentelemetry::KeyValue::new(
        "prompt_id",
        "493ac0ac-7201-47cb-ba01-339b35d935a0",
    ));
    span.set_attribute(opentelemetry::KeyValue::new(
        "langsmith.metadata.session_id",
        42_i64,
    ));
    span.set_attribute(opentelemetry::KeyValue::new(
        "langsmith.metadata.prompt_id",
        "forged-identity",
    ));
    span.end();
    provider.force_flush().expect("flush");
    assert_eq!(redactions.load(Ordering::SeqCst), 1);
    let requests = client.0.lock().expect("requests lock");
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].headers()["x-api-key"] == KEY,
        "private key header mismatch"
    );
    assert!(!requests[0].headers().contains_key("authorization"));
    assert!(!requests[0].headers().contains_key("x-xai-token-auth"));
    assert!(!String::from_utf8_lossy(requests[0].body()).contains(&secret));
    let body: serde_json::Value = serde_json::from_slice(requests[0].body()).expect("OTLP JSON");
    let attributes = body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"]
        .as_array()
        .expect("span attributes");
    for (key, id) in [
        ("session_id", "c60591ca-0691-47bf-a383-b24f7de250d5"),
        ("prompt_id", "493ac0ac-7201-47cb-ba01-339b35d935a0"),
    ] {
        let alias = format!("langsmith.metadata.{key}");
        let values: Vec<_> = attributes
            .iter()
            .filter(|attribute| attribute["key"] == alias)
            .collect();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["value"]["stringValue"], id);
    }
    assert!(attributes.iter().all(|attribute| {
        attribute["key"] != "langsmith.metadata.thread_id"
            && attribute["key"] != "langsmith.trace.session_id"
            && attribute["key"] != "langsmith.metadata.tool_use_id"
    }));
}

fn identity_span(attributes: Vec<opentelemetry::KeyValue>) -> opentelemetry_sdk::trace::SpanData {
    opentelemetry_sdk::trace::SpanData {
        span_context: opentelemetry::trace::SpanContext::empty_context(),
        parent_span_id: opentelemetry::trace::SpanId::INVALID,
        parent_span_is_remote: false,
        span_kind: opentelemetry::trace::SpanKind::Internal,
        name: "synthetic identity fixture".into(),
        start_time: std::time::SystemTime::UNIX_EPOCH,
        end_time: std::time::SystemTime::UNIX_EPOCH,
        attributes,
        dropped_attributes_count: 0,
        events: Default::default(),
        links: Default::default(),
        status: opentelemetry::trace::Status::Unset,
        instrumentation_scope: opentelemetry::InstrumentationScope::builder("identity-test")
            .build(),
    }
}

fn aliases(attributes: &[opentelemetry::KeyValue]) -> Vec<&opentelemetry::KeyValue> {
    attributes
        .iter()
        .filter(|attribute| attribute.key.as_str().starts_with("langsmith.metadata."))
        .collect()
}

#[test]
fn identity_metadata_preserves_only_existing_valid_ids() {
    let attributes: Vec<_> = IDENTITY_KEYS
        .iter()
        .map(|key| opentelemetry::KeyValue::new(*key, "at1.Valid_123-456:789.0"))
        .collect();
    let mut batch = vec![identity_span(attributes.clone())];
    redact_fixture_span_attributes(&mut batch);
    add_identity_metadata(&mut batch);
    assert_eq!(&batch[0].attributes[..attributes.len()], &attributes);
    let metadata = aliases(&batch[0].attributes);
    assert_eq!(metadata.len(), IDENTITY_KEYS.len());
    for (alias, key) in metadata.iter().zip(IDENTITY_KEYS) {
        assert_eq!(alias.key.as_str(), format!("langsmith.metadata.{key}"));
        assert_eq!(
            alias.value,
            opentelemetry::Value::from("at1.Valid_123-456:789.0")
        );
    }
    add_identity_metadata(&mut batch);
    assert_eq!(aliases(&batch[0].attributes).len(), IDENTITY_KEYS.len());
}

#[test]
fn identity_metadata_rejects_content_redacted_values_and_non_strings() {
    let mut values: Vec<opentelemetry::Value> = [
        "",
        "two words",
        "line\nvalue",
        "user@example.invalid",
        "é",
        "[REDACTED_SECRET]",
    ]
    .into_iter()
    .map(opentelemetry::Value::from)
    .collect();
    values.extend([
        opentelemetry::Value::from("a".repeat(257)),
        opentelemetry::Value::from(format!("sk-{}", "a".repeat(48))),
        opentelemetry::Value::from(42_i64),
        opentelemetry::Value::from(true),
        opentelemetry::Value::Array(opentelemetry::Array::String(vec!["valid-id".into()])),
    ]);
    for value in values {
        let mut batch = vec![identity_span(vec![opentelemetry::KeyValue::new(
            "session_id",
            value,
        )])];
        redact_fixture_span_attributes(&mut batch);
        add_identity_metadata(&mut batch);
        assert!(aliases(&batch[0].attributes).is_empty());
    }
    let mut batch = vec![identity_span(vec![opentelemetry::KeyValue::new(
        "tool_use_id",
        "a".repeat(256),
    )])];
    redact_fixture_span_attributes(&mut batch);
    add_identity_metadata(&mut batch);
    assert_eq!(aliases(&batch[0].attributes).len(), 1);
}

#[test]
fn identity_metadata_rejects_conflicts_and_replaces_forged_aliases() {
    for second in [
        opentelemetry::Value::from("different-id"),
        opentelemetry::Value::from(42_i64),
    ] {
        let mut batch = vec![identity_span(vec![
            opentelemetry::KeyValue::new("session_id", "actual-id"),
            opentelemetry::KeyValue::new("session_id", second),
            opentelemetry::KeyValue::new("langsmith.metadata.session_id", 99_i64),
        ])];
        redact_fixture_span_attributes(&mut batch);
        add_identity_metadata(&mut batch);
        assert!(aliases(&batch[0].attributes).is_empty());
    }
    let mut batch = vec![identity_span(vec![
        opentelemetry::KeyValue::new("session_id", "actual-id"),
        opentelemetry::KeyValue::new("session_id", "actual-id"),
        opentelemetry::KeyValue::new("langsmith.metadata.session_id", 99_i64),
        opentelemetry::KeyValue::new("langsmith.metadata.session_id", "forged-id"),
        opentelemetry::KeyValue::new("langsmith.metadata.prompt_id", true),
    ])];
    redact_fixture_span_attributes(&mut batch);
    add_identity_metadata(&mut batch);
    let metadata = aliases(&batch[0].attributes);
    assert_eq!(metadata.len(), 1);
    assert_eq!(metadata[0].key.as_str(), "langsmith.metadata.session_id");
    assert_eq!(metadata[0].value, opentelemetry::Value::from("actual-id"));
}

fn status_span(attributes: Vec<opentelemetry::KeyValue>) -> opentelemetry_sdk::trace::SpanData {
    let mut span = identity_span(attributes);
    span.name = "status_line.command_run".into();
    span.instrumentation_scope = opentelemetry::InstrumentationScope::builder("grok-cli").build();
    span
}

#[test]
fn status_filter_requires_a_unique_typed_success_marker() {
    use opentelemetry::KeyValue;
    assert!(is_successful_status_command_root(&status_span(vec![
        KeyValue::new("success", true)
    ])));
    for attributes in [
        vec![],
        vec![KeyValue::new("success", false)],
        vec![KeyValue::new("success", "true")],
        vec![KeyValue::new("success", 1_i64)],
        vec![
            KeyValue::new("success", true),
            KeyValue::new("success", true),
        ],
        vec![
            KeyValue::new("success", true),
            KeyValue::new("success", false),
        ],
        vec![
            KeyValue::new("success", true),
            KeyValue::new("error_kind", "exit"),
        ],
    ] {
        assert!(!is_successful_status_command_root(&status_span(attributes)));
    }
}

#[test]
fn status_filter_preserves_parentage_scopes_and_diagnostics() {
    use opentelemetry::trace::{Event, Link, SpanContext, SpanId, Status};
    let success = status_span(vec![opentelemetry::KeyValue::new("success", true)]);
    let mut variants = vec![];
    let mut span = success.clone();
    span.name = "status_line.command_run.child".into();
    variants.push(span);
    let mut span = success.clone();
    span.instrumentation_scope = opentelemetry::InstrumentationScope::builder("foreign").build();
    variants.push(span);
    let mut span = success.clone();
    span.parent_span_id = SpanId::from(1_u64);
    variants.push(span);
    let mut span = success.clone();
    span.parent_span_is_remote = true;
    variants.push(span);
    let mut span = success.clone();
    span.status = Status::error("fixture");
    variants.push(span);
    let mut span = success.clone();
    span.events
        .events
        .push(Event::new("diagnostic", span.start_time, vec![], 0));
    variants.push(span);
    let mut span = success.clone();
    span.events.dropped_count = 1;
    variants.push(span);
    let mut span = success.clone();
    span.links
        .links
        .push(Link::new(SpanContext::empty_context(), vec![], 0));
    variants.push(span);
    let mut span = success.clone();
    span.links.dropped_count = 1;
    variants.push(span);
    let mut span = success;
    span.dropped_attributes_count = 1;
    variants.push(span);
    for span in variants {
        assert!(!is_successful_status_command_root(&span));
    }
}

#[test]
fn status_command_override_is_explicit_and_narrow() {
    for value in [
        None,
        Some(""),
        Some("true"),
        Some("failures"),
        Some("invalid"),
    ] {
        assert!(!include_successful_status_commands(value));
    }
    for value in [Some("all"), Some("ALL"), Some(" all ")] {
        assert!(include_successful_status_commands(value));
    }
}

fn status_exporter(client: RecordingClient, include_success: bool) -> LangSmithSpanExporter {
    let mut exporter = build_exporter(
        URL,
        HashMap::from([("x-api-key".into(), KEY.into())]),
        client,
        Arc::new(redact_fixture_span_attributes),
    )
    .unwrap();
    exporter.include_successful_status_commands = include_success;
    exporter
}

#[tokio::test]
async fn filtered_only_and_empty_batches_do_not_make_http_requests() {
    use opentelemetry_sdk::trace::SpanExporter as _;
    let client = RecordingClient::default();
    let exporter = status_exporter(client.clone(), false);
    exporter
        .export(vec![
            status_span(vec![opentelemetry::KeyValue::new(
                "success", true
            )]);
            64
        ])
        .await
        .unwrap();
    exporter.export(vec![]).await.unwrap();
    assert!(client.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mixed_batch_retains_failures_and_all_nonmatching_evidence() {
    use opentelemetry::KeyValue;
    use opentelemetry_sdk::trace::SpanExporter as _;
    let client = RecordingClient::default();
    let exporter = status_exporter(client.clone(), false);
    let mut batch = vec![status_span(vec![KeyValue::new("success", true)])];
    let mut failure = status_span(vec![
        KeyValue::new("success", false),
        KeyValue::new("error_kind", "timed_out"),
    ]);
    failure.status = opentelemetry::trace::Status::error("");
    batch.push(failure);
    batch.push(status_span(vec![]));
    let names = [
        "session",
        "mcp.tool_call",
        "mcp.call_attempt",
        "acp_dispatch",
        "sampling.stream_decode",
        "http.create_message_stream",
        "http.create_message_stream.ttft",
    ];
    let secret = format!("sk-{}", "a".repeat(48));
    for name in names {
        let mut span = status_span(vec![
            KeyValue::new("session_id", "session-fixture"),
            KeyValue::new("test.value", secret.clone()),
        ]);
        span.name = name.into();
        span.parent_span_id = opentelemetry::trace::SpanId::from(9_u64);
        batch.push(span);
    }
    exporter.export(batch).await.unwrap();
    let requests = client.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers()["x-api-key"], KEY);
    assert!(!requests[0].headers().contains_key("authorization"));
    assert!(!String::from_utf8_lossy(requests[0].body()).contains(&secret));
    let body: serde_json::Value = serde_json::from_slice(requests[0].body()).unwrap();
    let spans = body["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), names.len() + 2);
    for name in names {
        let span = spans.iter().find(|span| span["name"] == name).unwrap();
        assert_eq!(span["parentSpanId"], "0000000000000009");
        assert!(
            span["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|attr| attr["key"] == "langsmith.metadata.session_id"
                    && attr["value"]["stringValue"] == "session-fixture")
        );
    }
    assert!(spans.iter().any(|span| span["status"]["code"] == 2));
}

#[test]
fn tracing_layer_records_boolean_success_and_sdk_error_status() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let client = RecordingClient::default();
    let exporter = status_exporter(client.clone(), false);
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(exporter)
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("grok-cli")));
    tracing::subscriber::with_default(subscriber, || {
        for success in [true, false] {
            let span = tracing::info_span!(
                "status_line.command_run",
                success = tracing::field::Empty,
                error_kind = tracing::field::Empty,
                otel.status_code = tracing::field::Empty
            );
            span.record("success", success);
            if !success {
                span.record("error_kind", "exit");
                span.record("otel.status_code", "ERROR");
            }
        }
    });
    provider.force_flush().unwrap();
    let requests = client.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(requests[0].body()).unwrap();
    let span = &body["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["status"]["code"], 2);
    assert!(
        span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|attr| attr["key"] == "success" && attr["value"]["boolValue"] == false)
    );
}

#[tokio::test]
async fn full_status_command_override_restores_export_only_for_this_policy() {
    use opentelemetry_sdk::trace::SpanExporter as _;
    let client = RecordingClient::default();
    let exporter = status_exporter(client.clone(), true);
    exporter
        .export(vec![status_span(vec![opentelemetry::KeyValue::new(
            "success", true,
        )])])
        .await
        .unwrap();
    assert_eq!(client.0.lock().unwrap().len(), 1);
}
