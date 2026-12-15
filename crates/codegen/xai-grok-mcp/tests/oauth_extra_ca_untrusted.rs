//! Negative control for `oauth_extra_ca_trusted.rs`: the same private-root TLS servers, but `GROK_EXTRA_CA_BUNDLE` is unset.
//! Nothing may complete a handshake, so the servers must see no request and no credential.

mod tls_server;

use std::sync::atomic::Ordering;

use serial_test::serial;
use tls_server::{make_http_server, seed_expired_token, session_ctx, spawn_tls_oauth_server};
use xai_grok_mcp::servers::{McpOauthDiscovery, start_mcp_server};

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn without_the_bundle_discovery_never_reaches_the_server() {
    let server = spawn_tls_oauth_server(false);
    let event_writer = xai_grok_session_events::EventWriter::noop();

    let _ = start_mcp_server(
        make_http_server("no-login", &server.url),
        None,
        None,
        None,
        &session_ctx(&event_writer, McpOauthDiscovery::Network),
    )
    .await;

    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
    assert_eq!(server.metadata_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn without_the_bundle_the_refresh_grant_never_reaches_the_server() {
    let server = spawn_tls_oauth_server(false);
    seed_expired_token("expired", &server.url);
    let event_writer = xai_grok_session_events::EventWriter::noop();

    let outcome = start_mcp_server(
        make_http_server("expired", &server.url),
        None,
        None,
        None,
        &session_ctx(&event_writer, McpOauthDiscovery::Network),
    )
    .await;

    assert!(
        outcome.is_err(),
        "an untrusted TLS endpoint must not yield a client"
    );
    assert_eq!(server.token_grants.load(Ordering::SeqCst), 0);
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn without_the_bundle_reauth_never_reaches_the_server() {
    let server = spawn_tls_oauth_server(false);
    seed_expired_token("deferred", &server.url);
    let event_writer = xai_grok_session_events::EventWriter::noop();

    let client = start_mcp_server(
        make_http_server("deferred", &server.url),
        None,
        None,
        None,
        &session_ctx(&event_writer, McpOauthDiscovery::Disk),
    )
    .await
    .expect("stored credentials classify to a client without network");

    assert!(!client.try_reauth_from_disk().await);
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn without_the_bundle_browser_login_never_reaches_the_server() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let server = spawn_tls_oauth_server(false);
    let opts = xai_grok_mcp::oauth_login::LoginOpts {
        timeout: std::time::Duration::from_millis(500),
        opener: Some(std::sync::Arc::new(|_| Ok(()))),
        ..Default::default()
    };

    let outcome =
        xai_grok_mcp::oauth::login_mcp_server("login-no-ca", &server.url, None, opts).await;

    assert!(
        matches!(
            outcome,
            xai_grok_mcp::oauth_login::LoginOutcome::SetupFailed(_)
        ),
        "an untrusted TLS server must fail closed at setup: {outcome:?}"
    );
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
    assert_eq!(server.metadata_hits.load(Ordering::SeqCst), 0);
}
