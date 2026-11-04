use super::*;
use bytes::Bytes;
use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
use std::sync::{Arc, Mutex};

const URL: &str = "https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces";
const KEY: &str = "fixture-langsmith-key";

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

#[test]
fn actual_sdk_export_uses_only_private_auth_and_redacts_span_data() {
    let client = RecordingClient::default();
    let Selection::Export(headers) = selected(URL, KEY, "true") else {
        panic!("selection")
    };
    let exporter = build_exporter(URL, headers, client.clone()).expect("exporter");
    assert!(!format!("{exporter:?}").contains(KEY));
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(exporter)
        .build();
    let secret = format!("sk-{}", "a".repeat(48));
    let mut span = provider.tracer("private-test").start("synthetic");
    span.set_attribute(opentelemetry::KeyValue::new("test.value", secret.clone()));
    span.end();
    provider.force_flush().expect("flush");
    let requests = client.0.lock().expect("requests lock");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers()["x-api-key"], KEY);
    assert!(!requests[0].headers().contains_key("authorization"));
    assert!(!requests[0].headers().contains_key("x-xai-token-auth"));
    assert!(!String::from_utf8_lossy(requests[0].body()).contains(&secret));
    assert!(serde_json::from_slice::<serde_json::Value>(requests[0].body()).is_ok());
}
