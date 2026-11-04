use std::collections::HashMap;

use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};

const HOST: &str = "langsmith.ai.eng.redacted.invalid.com";
const PATH: &str = "/api/v1/otel/v1/traces";

pub(super) enum Selection {
    Native,
    Disabled(&'static str),
    Export(HashMap<String, String>),
}

pub(super) fn select(
    endpoint: &str,
    extra_headers: &[(String, String)],
    env: impl Fn(&str) -> Option<String>,
) -> Selection {
    let Ok(url) = url::Url::parse(endpoint) else {
        return Selection::Native;
    };
    if url.host_str() != Some(HOST) {
        return Selection::Native;
    }
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != PATH
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Selection::Disabled("private LangSmith endpoint is invalid");
    }
    if !env("LANGSMITH_TRACING").is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        )
    }) {
        return Selection::Disabled("LANGSMITH_TRACING is not enabled");
    }
    let Some(key) = env("LANGSMITH_API_KEY").filter(|key| {
        !key.is_empty()
            && key.len() <= 4096
            && key.is_ascii()
            && !key
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace() || byte == b',')
    }) else {
        return Selection::Disabled("LANGSMITH_API_KEY is missing or invalid");
    };
    let mut headers = HashMap::new();
    headers.insert("x-api-key".into(), key);
    for (name, value) in extra_headers {
        let canonical = match name.to_ascii_lowercase().as_str() {
            "langsmith-project" => "Langsmith-Project",
            "langsmith-agent-id" => "Langsmith-Agent-Id",
            "langsmith-agent-environment" => "Langsmith-Agent-Environment",
            _ => continue,
        };
        if value.len() > 1024
            || !value.is_ascii()
            || value.bytes().any(|byte| byte.is_ascii_control())
        {
            return Selection::Disabled("private LangSmith metadata header is invalid");
        }
        headers.insert(canonical.into(), value.clone());
    }
    Selection::Export(headers)
}

pub(super) fn remove_private_headers(
    headers: &mut Vec<(String, String)>,
    private_key: Option<&str>,
) {
    headers.retain(|(name, value)| {
        !name.to_ascii_lowercase().starts_with("langsmith-")
            && !(name.eq_ignore_ascii_case("x-api-key") && private_key == Some(value.as_str()))
    });
}

pub(super) struct LangSmithSpanExporter {
    inner: opentelemetry_otlp::SpanExporter,
}

impl std::fmt::Debug for LangSmithSpanExporter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LangSmithSpanExporter")
            .finish_non_exhaustive()
    }
}

pub(super) fn build_exporter<C: opentelemetry_http::HttpClient + 'static>(
    endpoint: &str,
    headers: HashMap<String, String>,
    client: C,
) -> Result<LangSmithSpanExporter, opentelemetry_otlp::ExporterBuildError> {
    let inner = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(opentelemetry_otlp::Protocol::HttpJson)
        .with_http_client(client)
        .with_endpoint(endpoint)
        .with_headers(headers)
        .build()?;
    Ok(LangSmithSpanExporter { inner })
}

impl opentelemetry_sdk::trace::SpanExporter for LangSmithSpanExporter {
    fn export(
        &self,
        mut batch: Vec<opentelemetry_sdk::trace::SpanData>,
    ) -> impl std::future::Future<Output = opentelemetry_sdk::error::OTelSdkResult> + Send {
        crate::redact::redact_batch(&mut batch);
        let span_count = batch.len();
        let trace_id = batch
            .first()
            .map(|span| span.span_context.trace_id().to_string());
        let span_id = batch
            .first()
            .map(|span| span.span_context.span_id().to_string());
        async move {
            let result = self.inner.export(batch).await;
            if result.is_ok() {
                tracing::debug!(
                    span_count,
                    trace_id,
                    span_id,
                    "langsmith: span batch exported"
                );
            } else {
                tracing::warn!(span_count, "langsmith: span batch export failed");
            }
            result
        }
    }

    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.inner.set_resource(resource);
    }

    fn shutdown(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.shutdown()
    }
}

#[cfg(test)]
#[path = "langsmith_tests.rs"]
mod tests;
