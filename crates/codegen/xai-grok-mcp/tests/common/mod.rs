//! Fake MCP + OAuth authorization server over TLS, signed by a generated test root.
//!
//! The root is handed to the client only through `GROK_EXTRA_CA_BUNDLE`, never the system store, so a request that
//! reaches the server proves the OAuth HTTP client honors the extra-CA policy. Hits are counted only after a completed TLS handshake
//! and a parsed request.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use serde_json::{Value, json};

pub const TOKEN: &str = "at-123";

pub struct TlsOauthServer {
    pub url: String,
    pub metadata_hits: Arc<AtomicUsize>,
    pub token_grants: Arc<AtomicUsize>,
    pub requests: Arc<AtomicUsize>,
}

struct Pki {
    server_config: Arc<rustls::ServerConfig>,
    _dir: tempfile::TempDir,
}

static PKI: OnceLock<Pki> = OnceLock::new();

/// Generates the root once per test binary. When `trust_via_env` is set, the root path goes into `GROK_EXTRA_CA_BUNDLE` before any client is built
/// (the crate snapshots the variable once per process).
fn pki(trust_via_env: bool) -> &'static Pki {
    PKI.get_or_init(|| {
        let ca_key = KeyPair::generate().expect("ca key");
        let mut ca_params = CertificateParams::new(vec![]).expect("ca params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).expect("ca cert");
        let leaf_key = KeyPair::generate().expect("leaf key");
        let leaf_cert = CertificateParams::new(vec!["localhost".into()])
            .expect("leaf params")
            .signed_by(&leaf_key, &ca_cert, &ca_key)
            .expect("leaf cert");

        let dir = tempfile::tempdir().expect("tempdir");
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_cert.pem()).expect("write ca pem");
        // SAFETY: runs once, inside the first serial test of this binary and before any client build reads the snapshot.
        unsafe {
            std::env::remove_var("SSL_CERT_FILE");
            if trust_via_env {
                std::env::set_var("GROK_EXTRA_CA_BUNDLE", ca_path.as_os_str());
            } else {
                std::env::remove_var("GROK_EXTRA_CA_BUNDLE");
            }
        }

        let mut server_config = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .expect("server config");
        server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Pki {
            server_config: Arc::new(server_config),
            _dir: dir,
        }
    })
}

pub fn spawn_tls_oauth_server(trust_via_env: bool) -> TlsOauthServer {
    let config = Arc::clone(&pki(trust_via_env).server_config);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let issuer = format!("https://localhost:{port}/mcp");
    let server = TlsOauthServer {
        url: issuer.clone(),
        metadata_hits: Arc::new(AtomicUsize::new(0)),
        token_grants: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(AtomicUsize::new(0)),
    };
    let (metadata_hits, token_grants, requests) = (
        Arc::clone(&server.metadata_hits),
        Arc::clone(&server.token_grants),
        Arc::clone(&server.requests),
    );
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { continue };
            let (config, issuer) = (Arc::clone(&config), issuer.clone());
            let (metadata_hits, token_grants, requests) = (
                Arc::clone(&metadata_hits),
                Arc::clone(&token_grants),
                Arc::clone(&requests),
            );
            std::thread::spawn(move || {
                serve_connection(
                    sock,
                    config,
                    &issuer,
                    &metadata_hits,
                    &token_grants,
                    &requests,
                );
            });
        }
    });
    server
}

struct Request {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut impl Read) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let mut content_length = 0usize;
    let mut authorization = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.trim().parse().unwrap_or(0),
            "authorization" => authorization = Some(value.trim().to_string()),
            _ => {}
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Request {
        method,
        path,
        authorization,
        body,
    })
}

fn serve_connection(
    mut sock: std::net::TcpStream,
    config: Arc<rustls::ServerConfig>,
    issuer: &str,
    metadata_hits: &AtomicUsize,
    token_grants: &AtomicUsize,
    requests: &AtomicUsize,
) {
    let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let Ok(mut conn) = rustls::ServerConnection::new(config) else {
        return;
    };
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    let Some(req) = read_request(&mut tls) else {
        return;
    };
    requests.fetch_add(1, Ordering::SeqCst);

    let (status, extra_header, body): (&str, Option<(&str, &str)>, String) =
        if req.path.contains("oauth-authorization-server") {
            metadata_hits.fetch_add(1, Ordering::SeqCst);
            (
                "200 OK",
                None,
                json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                })
                .to_string(),
            )
        } else if req.path.contains("oauth-protected-resource") {
            ("404 Not Found", None, String::new())
        } else if req.path.ends_with("/token") {
            token_grants.fetch_add(1, Ordering::SeqCst);
            (
                "200 OK",
                None,
                json!({
                    "access_token": TOKEN,
                    "token_type": "bearer",
                    "expires_in": 3600,
                    "refresh_token": "rt-fresh",
                })
                .to_string(),
            )
        } else if req.authorization.as_deref() != Some(&format!("Bearer {TOKEN}")) {
            ("401 Unauthorized", None, String::new())
        } else if req.method != "POST" {
            ("405 Method Not Allowed", None, String::new())
        } else {
            let msg: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            match msg["method"].as_str() {
                Some("initialize") => (
                    "200 OK",
                    Some(("mcp-session-id", "fake-session-1")),
                    json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "protocolVersion": msg["params"]["protocolVersion"],
                            "capabilities": {},
                            "serverInfo": {"name": "fake", "version": "0.0.0"},
                        },
                    })
                    .to_string(),
                ),
                Some("tools/list") => (
                    "200 OK",
                    None,
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": []}}).to_string(),
                ),
                Some("server/discover") => (
                    "200 OK",
                    None,
                    json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "error": {"code": -32601, "message": "Method not found"},
                    })
                    .to_string(),
                ),
                _ => ("202 Accepted", None, String::new()),
            }
        };

    let mut head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    if let Some((name, value)) = extra_header {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = tls.write_all(head.as_bytes());
    let _ = tls.write_all(body.as_bytes());
    let _ = tls.flush();
    conn.send_close_notify();
    let _ = conn.complete_io(&mut sock);
}

// ---- client-side helpers shared by the trusted and untrusted binaries ----

use agent_client_protocol as acp;
use xai_grok_mcp::credentials::McpCredentialStore;
use xai_grok_mcp::rmcp;
use xai_grok_mcp::servers::{McpOauthDiscovery, McpSpawnCtx, OauthInteractivity};

pub fn make_http_server(name: &str, url: &str) -> acp::McpServer {
    acp::McpServer::Http(acp::McpServerHttp::new(name, url))
}

pub fn session_ctx(
    event_writer: &xai_grok_session_events::EventWriter,
    discovery: McpOauthDiscovery,
) -> McpSpawnCtx<'_> {
    xai_grok_mcp::isolate_grok_home_for_tests();
    McpSpawnCtx::for_session(
        "sess",
        event_writer,
        OauthInteractivity::NonInteractive,
        None,
    )
    .with_oauth_discovery(discovery)
}

pub fn seed_stored_token(server_name: &str, url: &str) {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let creds: rmcp::transport::auth::StoredCredentials = serde_json::from_str(&format!(
        r#"{{"client_id":"c","token_response":{{"access_token":"{TOKEN}","token_type":"bearer","refresh_token":"rt-1"}}}}"#
    ))
    .expect("stored credentials literal");
    save(server_name, url, creds);
}

pub fn seed_expired_token(server_name: &str, url: &str) {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let received_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        - 3600;
    let creds: rmcp::transport::auth::StoredCredentials = serde_json::from_str(&format!(
        r#"{{"client_id":"c","token_response":{{"access_token":"stale","token_type":"bearer","expires_in":60,"refresh_token":"rt-2"}},"token_received_at":{received_at}}}"#
    ))
    .expect("stored credentials literal");
    save(server_name, url, creds);
}

fn save(server_name: &str, url: &str, creds: rmcp::transport::auth::StoredCredentials) {
    McpCredentialStore::load_default()
        .unwrap_or_default()
        .insert_and_save(server_name, &url::Url::parse(url).unwrap(), creds)
        .expect("seed credential store");
}
