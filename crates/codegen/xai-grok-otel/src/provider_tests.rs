use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use xai_grok_auth::{CredentialSnapshot, HttpAuth};

#[derive(Default)]
struct NativeCredentials {
    snapshots: AtomicUsize,
}

impl HttpAuth for NativeCredentials {
    fn apply(&self, builder: reqwest::RequestBuilder, _: &str) -> reqwest::RequestBuilder {
        builder
    }
}

#[async_trait::async_trait]
impl AuthCredentialProvider for NativeCredentials {
    fn snapshot(&self) -> CredentialSnapshot {
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        CredentialSnapshot::default()
    }

    async fn refresh_after_unauthorized(&self) -> bool {
        panic!("private LangSmith must not refresh native credentials")
    }

    fn has_usable_credential(&self) -> bool {
        false
    }
}

fn isolated_case(name: &str, key: Option<&str>, enabled: bool) -> bool {
    if std::env::var("LANGSMITH_TEST_CASE").ok().as_deref() == Some(name) {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args(["--exact", name, "--nocapture"])
        .env("LANGSMITH_TEST_CASE", name)
        .env("LANGSMITH_TRACING", if enabled { "true" } else { "false" })
        .env_remove("LANGSMITH_API_KEY");
    if let Some(key) = key {
        command.env("LANGSMITH_API_KEY", key);
    }
    let output = command.output().expect("isolated test process");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    false
}

fn build_for(endpoint: &str, credentials: Arc<NativeCredentials>) -> SdkTracerProvider {
    build_tracer_provider(
        OtelClientInfo {
            client_name: "test",
            client_version: "test",
            service_version: "test",
            app_entrypoint: "test",
        },
        OtelLayerConfig {
            credentials,
            token_header_value: "native".into(),
            alpha_test_key: None,
            exporter: crate::config::OtelExporterConfig {
                traces_url: endpoint.into(),
                enabled: true,
                ..Default::default()
            },
        },
        OtelProviderMode::Server,
        Arc::new(|| false),
        // These credential-selection tests emit no spans.
        Arc::new(|_| {}),
    )
}

#[test]
fn private_langsmith_does_not_read_native_credentials() {
    let name = "provider::tests::private_langsmith_does_not_read_native_credentials";
    if !isolated_case(name, Some("fixture-langsmith-key"), true) {
        return;
    }
    let credentials = Arc::new(NativeCredentials::default());
    let provider = build_for(
        "https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces",
        credentials.clone(),
    );
    assert_eq!(credentials.snapshots.load(Ordering::SeqCst), 0);
    provider.shutdown().expect("shutdown");
}

#[test]
fn private_langsmith_without_key_does_not_fall_back_to_native_auth() {
    let name = "provider::tests::private_langsmith_without_key_does_not_fall_back_to_native_auth";
    if !isolated_case(name, None, true) {
        return;
    }
    let credentials = Arc::new(NativeCredentials::default());
    let provider = build_for(
        "https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel/v1/traces",
        credentials.clone(),
    );
    assert_eq!(credentials.snapshots.load(Ordering::SeqCst), 0);
    provider.shutdown().expect("shutdown");
}

#[test]
fn other_destinations_keep_native_authentication() {
    let name = "provider::tests::other_destinations_keep_native_authentication";
    if !isolated_case(name, Some("fixture-langsmith-key"), true) {
        return;
    }
    let credentials = Arc::new(NativeCredentials::default());
    let provider = build_for("http://127.0.0.1:9/v1/traces", credentials.clone());
    assert_eq!(credentials.snapshots.load(Ordering::SeqCst), 1);
    provider.shutdown().expect("shutdown");
}
