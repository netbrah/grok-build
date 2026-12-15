//! Shared mock authorization server for the MCP OAuth login tests (127.0.0.1 only).
#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a different part of it"
)]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use tokio::sync::Semaphore;

// ---------------------------------------------------------------- mock authorization server

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TokenMode {
    Accept,
    Reject,
    /// The token endpoint holds every request until the test adds a permit to `gate`.
    Gated,
}

pub struct MockState {
    pub base: OnceLock<String>,
    pub advertise_oauth: bool,
    pub token_calls: AtomicUsize,
    pub register_calls: AtomicUsize,
    /// Milliseconds the authorization-server metadata answer is held back.
    pub discovery_delay_ms: AtomicU64,
    pub mode: TokenMode,
    pub gate: Semaphore,
}

pub struct Mock {
    pub st: Arc<MockState>,
    pub base: String,
}

impl Mock {
    pub fn token_calls(&self) -> usize {
        self.st.token_calls.load(Ordering::SeqCst)
    }

    pub fn register_calls(&self) -> usize {
        self.st.register_calls.load(Ordering::SeqCst)
    }

    /// Holds back the authorization-server metadata answer, like a slow intercepting proxy.
    pub fn delay_discovery(&self, ms: u64) {
        self.st.discovery_delay_ms.store(ms, Ordering::SeqCst);
    }
}

pub fn json(status: StatusCode, body: serde_json::Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn mock_handler(State(st): State<Arc<MockState>>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let base = st.base.get().expect("base set before serving").clone();
    if path.contains("oauth-authorization-server") && st.advertise_oauth {
        let delay = st.discovery_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        return json(
            StatusCode::OK,
            serde_json::json!({
                "issuer": format!("{base}/mcp"),
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register"),
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"],
            }),
        );
    }
    if path == "/register" && req.method() == Method::POST {
        st.register_calls.fetch_add(1, Ordering::SeqCst);
        return json(
            StatusCode::CREATED,
            serde_json::json!({ "client_id": "mock-client", "redirect_uris": [] }),
        );
    }
    if path == "/token" && req.method() == Method::POST {
        st.token_calls.fetch_add(1, Ordering::SeqCst);
        match st.mode {
            TokenMode::Reject => {
                return json(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": "invalid_grant", "error_description": "mock rejects the code" }),
                );
            }
            TokenMode::Gated => st.gate.acquire().await.expect("gate open").forget(),
            TokenMode::Accept => {}
        }
        return json(
            StatusCode::OK,
            serde_json::json!({
                "access_token": "at-mock",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "rt-mock",
            }),
        );
    }
    json(StatusCode::NOT_FOUND, serde_json::json!({}))
}

pub async fn spawn_mock(advertise_oauth: bool, mode: TokenMode) -> Mock {
    let st = Arc::new(MockState {
        base: OnceLock::new(),
        advertise_oauth,
        token_calls: AtomicUsize::new(0),
        register_calls: AtomicUsize::new(0),
        discovery_delay_ms: AtomicU64::new(0),
        mode,
        gate: Semaphore::new(0),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    st.base.set(base.clone()).unwrap();
    let app = Router::new()
        .fallback(mock_handler)
        .with_state(Arc::clone(&st));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Mock { st, base }
}
