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

const IDENTITY_KEYS: &[&str] = &[
    "session_id",
    "prompt_id",
    "request_id",
    "req_id",
    "tool_call_id",
    "tool_use_id",
    "parent_session_id",
    "child_session_id",
];

fn add_identity_metadata(batch: &mut [opentelemetry_sdk::trace::SpanData]) {
    for span in batch {
        span.attributes.retain(|attribute| {
            !attribute
                .key
                .as_str()
                .strip_prefix("langsmith.metadata.")
                .is_some_and(|key| IDENTITY_KEYS.contains(&key))
        });
        let mut aliases = Vec::new();
        for key in IDENTITY_KEYS {
            let mut values = span
                .attributes
                .iter()
                .filter(|attribute| attribute.key.as_str() == *key);
            let Some(first) = values.next() else {
                continue;
            };
            let opentelemetry::Value::String(id) = &first.value else {
                continue;
            };
            let id = id.as_str();
            if id.is_empty()
                || id.len() > 256
                || !id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
                })
                || values.any(|attribute| attribute.value != first.value)
            {
                continue;
            }
            // LangSmith maps prefixed attributes into run metadata.
            aliases.push(opentelemetry::KeyValue::new(
                format!("langsmith.metadata.{key}"),
                id.to_owned(),
            ));
        }
        span.attributes.extend(aliases);
    }
}

fn include_successful_status_commands(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("all"))
}

fn is_successful_status_command_root(span: &opentelemetry_sdk::trace::SpanData) -> bool {
    if span.instrumentation_scope.name() != "grok-cli"
        || span.name != "status_line.command_run"
        || span.parent_span_id != opentelemetry::trace::SpanId::INVALID
        || span.parent_span_is_remote
        || matches!(span.status, opentelemetry::trace::Status::Error { .. })
        || !span.events.is_empty()
        || span.events.dropped_count != 0
        || !span.links.is_empty()
        || span.links.dropped_count != 0
        || span.dropped_attributes_count != 0
        || span
            .attributes
            .iter()
            .any(|attribute| attribute.key.as_str() == "error_kind")
    {
        return false;
    }
    let mut success = span
        .attributes
        .iter()
        .filter(|attribute| attribute.key.as_str() == "success");
    matches!(
        success.next().map(|attribute| &attribute.value),
        Some(opentelemetry::Value::Bool(true))
    ) && success.next().is_none()
}

pub(super) struct LangSmithSpanExporter {
    inner: opentelemetry_otlp::SpanExporter,
    include_successful_status_commands: bool,
    redact: crate::provider::SpanRedactor,
}

impl std::fmt::Debug for LangSmithSpanExporter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LangSmithSpanExporter")
            .finish_non_exhaustive()
    }
}

struct PrivateHttpClient<C> {
    inner: C,
    headers: http::HeaderMap,
}

impl<C> std::fmt::Debug for PrivateHttpClient<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PrivateHttpClient")
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl<C: opentelemetry_http::HttpClient + 'static> opentelemetry_http::HttpClient
    for PrivateHttpClient<C>
{
    async fn send_bytes(
        &self,
        mut request: http::Request<bytes::Bytes>,
    ) -> Result<http::Response<bytes::Bytes>, opentelemetry_http::HttpError> {
        let encoding = request
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .filter(|value| matches!(value.as_bytes(), b"gzip" | b"zstd"))
            .cloned();
        // The OTLP SDK merges environment headers after programmatic headers.
        *request.headers_mut() = self.headers.clone();
        if let Some(encoding) = encoding {
            request
                .headers_mut()
                .insert(http::header::CONTENT_ENCODING, encoding);
        }
        self.inner.send_bytes(request).await
    }
}

fn private_http_headers(
    headers: HashMap<String, String>,
) -> Result<http::HeaderMap, opentelemetry_otlp::ExporterBuildError> {
    let invalid = || opentelemetry_otlp::ExporterBuildError::InvalidConfig {
        name: "private LangSmith headers".into(),
        reason: "unapproved or invalid header".into(),
    };
    let mut selected = http::HeaderMap::new();
    selected.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    for (name, value) in headers {
        if !matches!(
            name.to_ascii_lowercase().as_str(),
            "x-api-key"
                | "langsmith-project"
                | "langsmith-agent-id"
                | "langsmith-agent-environment"
        ) {
            return Err(invalid());
        }
        let name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        let mut value = http::HeaderValue::from_str(&value).map_err(|_| invalid())?;
        if name == "x-api-key" {
            value.set_sensitive(true);
        }
        selected.insert(name, value);
    }
    Ok(selected)
}

pub(super) fn build_exporter<C: opentelemetry_http::HttpClient + 'static>(
    endpoint: &str,
    headers: HashMap<String, String>,
    client: C,
    redact: crate::provider::SpanRedactor,
) -> Result<LangSmithSpanExporter, opentelemetry_otlp::ExporterBuildError> {
    let client = PrivateHttpClient {
        inner: client,
        headers: private_http_headers(headers)?,
    };
    let inner = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(opentelemetry_otlp::Protocol::HttpJson)
        .with_http_client(client)
        .with_endpoint(endpoint)
        .build()?;
    Ok(LangSmithSpanExporter {
        inner,
        include_successful_status_commands: include_successful_status_commands(
            std::env::var("APEXAI_LANGSMITH_STATUS_COMMAND_TRACES")
                .ok()
                .as_deref(),
        ),
        redact,
    })
}

impl opentelemetry_sdk::trace::SpanExporter for LangSmithSpanExporter {
    fn export(
        &self,
        mut batch: Vec<opentelemetry_sdk::trace::SpanData>,
    ) -> impl std::future::Future<Output = opentelemetry_sdk::error::OTelSdkResult> + Send {
        if !self.include_successful_status_commands {
            batch.retain(|span| !is_successful_status_command_root(span));
        }
        (self.redact)(&mut batch);
        add_identity_metadata(&mut batch);
        let span_count = batch.len();
        let trace_id = batch
            .first()
            .map(|span| span.span_context.trace_id().to_string());
        let span_id = batch
            .first()
            .map(|span| span.span_context.span_id().to_string());
        async move {
            if batch.is_empty() {
                return Ok(());
            }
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
