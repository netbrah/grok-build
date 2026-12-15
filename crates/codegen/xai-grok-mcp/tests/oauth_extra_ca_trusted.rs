//! Every rmcp `AuthorizationManager` the MCP crate builds must honor `GROK_EXTRA_CA_BUNDLE`.
//!
//! The authorization server here speaks TLS with a generated private root that only the extra-CA bundle trusts, as behind a
//! TLS-intercepting proxy. Each test drives one manager construction site through the public spawn API and observes the server.
//! The untrusted twin (`oauth_extra_ca_untrusted.rs`) runs the same scenarios without the bundle.

mod tls_server;

use std::sync::atomic::Ordering;

use serial_test::serial;
use tls_server::{
    make_http_server, seed_expired_token, seed_stored_token, session_ctx, spawn_tls_oauth_server,
};
use xai_grok_mcp::servers::{McpOauthDiscovery, start_mcp_server};

/// `discover_and_prepare_auth`: no stored login, so the manager discovers over the network.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn discovery_reaches_a_tls_server_signed_by_the_extra_ca() {
    let server = spawn_tls_oauth_server(true);
    let event_writer = xai_grok_session_events::EventWriter::noop();

    let outcome = start_mcp_server(
        make_http_server("no-login", &server.url),
        None,
        None,
        None,
        &session_ctx(&event_writer, McpOauthDiscovery::Network),
    )
    .await;

    assert!(
        server.metadata_hits.load(Ordering::SeqCst) > 0,
        "OAuth discovery must complete a TLS handshake against the extra-CA-signed server"
    );
    let Err(err) = outcome else {
        panic!("non-interactive spawn without stored tokens must not connect");
    };
    assert!(
        err.is_auth_rejection(),
        "discovery succeeded, so the verdict is login required rather than a silent fail-open: {err}"
    );
}

/// `stored_token_disk_gate` then the manager's refresh grant: an expired token is refreshed through the token endpoint.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn expired_token_refreshes_through_the_extra_ca_token_endpoint() {
    let server = spawn_tls_oauth_server(true);
    seed_expired_token("expired", &server.url);
    let event_writer = xai_grok_session_events::EventWriter::noop();

    let client = start_mcp_server(
        make_http_server("expired", &server.url),
        None,
        None,
        None,
        &session_ctx(&event_writer, McpOauthDiscovery::Network),
    )
    .await
    .expect("an expired, refreshable token must classify to a client");

    assert!(client.has_auth());
    assert_eq!(
        server.token_grants.load(Ordering::SeqCst),
        1,
        "the refresh grant must reach the TLS token endpoint exactly once"
    );
}

/// `decide_http_auth_from_disk` (stored credentials, discovery deferred): the manager it hands out discovers and refreshes
/// on reauth, through its own HTTP client.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn deferred_discovery_manager_reauths_through_the_extra_ca_server() {
    let server = spawn_tls_oauth_server(true);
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
    assert!(client.has_auth());
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        0,
        "the disk-first spawn is network-free"
    );

    assert!(
        client.try_reauth_from_disk().await,
        "reauth must discover and refresh through the extra-CA-signed server"
    );
    assert!(server.metadata_hits.load(Ordering::SeqCst) > 0);
    assert_eq!(server.token_grants.load(Ordering::SeqCst), 1);
}

/// The OAuth transport (shared manager plus its AuthClient) completes a full handshake over private-CA TLS.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn stored_token_handshake_over_extra_ca_tls() {
    let server = spawn_tls_oauth_server(true);
    seed_stored_token("seeded", &server.url);
    let event_writer = xai_grok_session_events::EventWriter::noop();

    let client = start_mcp_server(
        make_http_server("seeded", &server.url),
        None,
        None,
        None,
        &session_ctx(&event_writer, McpOauthDiscovery::Disk),
    )
    .await
    .expect("stored token classifies to a client");
    client
        .ensure_initialized()
        .await
        .expect("handshake over the extra-CA-signed endpoint");
    assert!(server.requests.load(Ordering::SeqCst) > 0);
}

/// `login_mcp_server` (the browser-login path, `ready_login_manager`): fail-closed discovery reaches the extra-CA server.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn browser_login_discovery_reaches_a_tls_server_signed_by_the_extra_ca() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let server = spawn_tls_oauth_server(true);
    let opts = xai_grok_mcp::oauth_login::LoginOpts {
        timeout: std::time::Duration::from_millis(500),
        opener: Some(std::sync::Arc::new(|_| Ok(()))),
        ..Default::default()
    };

    let outcome = xai_grok_mcp::oauth::login_mcp_server("login-ca", &server.url, None, opts).await;

    assert!(
        server.metadata_hits.load(Ordering::SeqCst) > 0,
        "login discovery must complete a TLS handshake against the extra-CA-signed server; outcome: {outcome:?}"
    );
}
