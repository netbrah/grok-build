//! The extra-CA OAuth client enforces the address policy on every hop, DNS answer and IP literal, on both of its clients.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{StatusCode, Uri, header};
use rmcp::transport::auth::{AuthorizationManager, AuthorizationMetadata};

use super::*;
use crate::oauth_address_policy::tests::StaticLookup;

const PUBLIC_HOST: &str = "mcp.example.com";
const INTERNAL_HOST: &str = "internal.example.com";

/// An internal service on loopback that records every request it receives.
async fn spawn_internal_service() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let recorded = hits.clone();
    let app = Router::new().fallback(move |uri: Uri| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(uri.to_string());
            (StatusCode::OK, "internal")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, hits)
}

/// A server on loopback that answers every request with a 307 to `target`.
async fn spawn_redirector(target: String) -> SocketAddr {
    let app = Router::new().fallback(move || {
        let target = target.clone();
        async move { (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, target)]) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn lookup() -> Arc<StaticLookup> {
    StaticLookup::with(&[
        (PUBLIC_HOST, &["127.0.0.1"]),
        (INTERNAL_HOST, &["127.0.0.1"]),
    ])
}

/// A client for a public resource at `PUBLIC_HOST`, whose host is exempted to stand in for a reachable resource on loopback.
fn public_resource_client() -> ExtraCaOAuthHttpClient {
    let base_url = Url::parse(&format!("http://{PUBLIC_HOST}/mcp")).unwrap();
    let resolver = MetadataAddressResolver::with_lookup(&base_url, lookup())
        .with_proxy_hosts([PUBLIC_HOST.to_string()]);
    ExtraCaOAuthHttpClient::with_resolver(Arc::new(resolver)).unwrap()
}

fn post(url: impl AsRef<str>) -> http::Request<Vec<u8>> {
    http::Request::builder()
        .method("POST")
        .uri(url.as_ref())
        .body(Vec::new())
        .unwrap()
}

fn error_chain(error: &OAuthHttpClientError) -> Vec<String> {
    let mut chain = Vec::new();
    let mut source: Option<&dyn std::error::Error> = Some(error.as_ref());
    while let Some(error) = source {
        chain.push(error.to_string());
        source = error.source();
    }
    chain
}

#[track_caller]
fn assert_rejected(error: OAuthHttpClientError, needle: &str) {
    let chain = error_chain(&error);
    assert!(
        chain.iter().any(|message| message.contains(needle)),
        "expected {needle:?} in {chain:?}"
    );
}

#[track_caller]
fn assert_no_hits(hits: &Arc<Mutex<Vec<String>>>) {
    assert!(
        hits.lock().unwrap().is_empty(),
        "internal service was reached: {:?}",
        hits.lock().unwrap()
    );
}

#[tokio::test]
async fn ip_literal_request_to_an_internal_service_is_rejected_on_both_clients() {
    let (internal, hits) = spawn_internal_service().await;
    let client = public_resource_client();

    for follow in [true, false] {
        let error = client
            .send(
                post(format!("http://127.0.0.1:{}/token", internal.port())),
                follow,
            )
            .await
            .unwrap_err();
        assert_rejected(error, "address not allowed");
    }
    assert_no_hits(&hits);
}

#[tokio::test]
async fn ip_literal_request_to_the_instance_metadata_address_is_rejected() {
    let client = public_resource_client();

    for follow in [true, false] {
        let error = client
            .send(post("http://169.254.169.254/latest/meta-data/"), follow)
            .await
            .unwrap_err();
        assert_rejected(error, "address not allowed");
    }
}

#[tokio::test]
async fn redirect_to_an_internal_ip_literal_is_rejected() {
    let (internal, hits) = spawn_internal_service().await;
    let redirector = spawn_redirector(format!("http://127.0.0.1:{}/token", internal.port())).await;
    let client = public_resource_client();

    let error = client
        .send(
            post(format!("http://{PUBLIC_HOST}:{}/token", redirector.port())),
            true,
        )
        .await
        .unwrap_err();

    assert_rejected(error, "address not allowed");
    assert_no_hits(&hits);
}

#[tokio::test]
async fn redirect_to_a_hostname_resolving_internal_is_rejected() {
    let (internal, hits) = spawn_internal_service().await;
    let redirector =
        spawn_redirector(format!("http://{INTERNAL_HOST}:{}/token", internal.port())).await;
    let client = public_resource_client();

    let error = client
        .send(
            post(format!("http://{PUBLIC_HOST}:{}/token", redirector.port())),
            true,
        )
        .await
        .unwrap_err();

    assert_rejected(error, "no address of");
    assert_no_hits(&hits);
}

#[tokio::test]
async fn stop_client_returns_the_redirect_without_following_it() {
    let (internal, hits) = spawn_internal_service().await;
    let redirector =
        spawn_redirector(format!("http://{PUBLIC_HOST}:{}/token", internal.port())).await;
    let client = public_resource_client();

    let response = client
        .send(
            post(format!("http://{PUBLIC_HOST}:{}/token", redirector.port())),
            false,
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_no_hits(&hits);
}

#[tokio::test]
async fn hostname_resolving_internal_is_rejected_on_both_clients() {
    let (internal, hits) = spawn_internal_service().await;
    let client = public_resource_client();

    for follow in [true, false] {
        let error = client
            .send(
                post(format!("http://{INTERNAL_HOST}:{}/token", internal.port())),
                follow,
            )
            .await
            .unwrap_err();
        assert_rejected(error, "no address of");
    }
    assert_no_hits(&hits);
}

#[tokio::test]
async fn proxy_host_exemption_reaches_a_loopback_service() {
    let (internal, hits) = spawn_internal_service().await;
    let client = public_resource_client();

    for follow in [true, false] {
        let response = client
            .send(
                post(format!("http://{PUBLIC_HOST}:{}/token", internal.port())),
                follow,
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(hits.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn loopback_base_url_allows_its_own_class_and_nothing_more() {
    let (internal, hits) = spawn_internal_service().await;
    let base_url = Url::parse(&format!("http://127.0.0.1:{}/mcp", internal.port())).unwrap();
    let resolver = MetadataAddressResolver::with_lookup(&base_url, lookup());
    let client = ExtraCaOAuthHttpClient::with_resolver(Arc::new(resolver)).unwrap();

    for follow in [true, false] {
        let response = client
            .send(
                post(format!("http://127.0.0.1:{}/token", internal.port())),
                follow,
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let error = client
            .send(post("http://169.254.169.254/token"), follow)
            .await
            .unwrap_err();
        assert_rejected(error, "address not allowed");
        let error = client
            .send(post("http://10.0.0.9/token"), follow)
            .await
            .unwrap_err();
        assert_rejected(error, "address not allowed");
    }
    assert_eq!(hits.lock().unwrap().len(), 2);
}

fn registration_metadata(registration_endpoint: String) -> AuthorizationMetadata {
    // non_exhaustive: build via Default.
    let mut metadata = AuthorizationMetadata::default();
    metadata.authorization_endpoint = "https://auth.example.com/authorize".to_string();
    metadata.token_endpoint = "https://auth.example.com/token".to_string();
    metadata.registration_endpoint = Some(registration_endpoint);
    metadata
}

async fn register(
    base_url: &str,
    resolver: MetadataAddressResolver,
    registration_endpoint: String,
) -> String {
    let client = ExtraCaOAuthHttpClient::with_resolver(Arc::new(resolver)).unwrap();
    let mut manager = AuthorizationManager::new_with_oauth_http_client(base_url, Arc::new(client))
        .await
        .unwrap();
    manager.set_metadata(registration_metadata(registration_endpoint));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        manager.register_client("grok-test", "http://127.0.0.1:1/callback", &[]),
    )
    .await
    .expect("registration must fail fast");
    result
        .expect_err("registration must be rejected")
        .to_string()
}

#[tokio::test]
async fn dynamic_registration_redirected_to_the_instance_metadata_address_is_rejected() {
    let redirector = spawn_redirector("http://169.254.169.254/register".to_string()).await;
    let base_url = format!("http://127.0.0.1:{}/mcp", redirector.port());
    let resolver = MetadataAddressResolver::with_lookup(&Url::parse(&base_url).unwrap(), lookup());

    let error = register(&base_url, resolver, format!("{base_url}/register")).await;

    assert!(error.contains("address not allowed"), "{error}");
}

#[tokio::test]
async fn dynamic_registration_redirected_to_an_internal_service_is_rejected() {
    let (internal, hits) = spawn_internal_service().await;
    let redirector =
        spawn_redirector(format!("http://127.0.0.1:{}/register", internal.port())).await;
    let base_url = format!("http://{PUBLIC_HOST}:{}/mcp", redirector.port());
    let resolver = MetadataAddressResolver::with_lookup(&Url::parse(&base_url).unwrap(), lookup())
        .with_proxy_hosts([PUBLIC_HOST.to_string()]);

    let error = register(&base_url, resolver, format!("{base_url}/register")).await;

    assert!(error.contains("address not allowed"), "{error}");
    assert_no_hits(&hits);
}
