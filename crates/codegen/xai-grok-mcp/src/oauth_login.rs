//! Login-attempt plumbing for MCP OAuth: the typed outcome, the auth-URL event, the pending-login
//! registry keyed by `state`, and the pure parser for a pasted redirect URL.
//!
//! A login attempt (see [`crate::oauth`]) registers itself here under its OAuth `state`. Two inputs can
//! finish it: the loopback `/callback` handler and [`submit_redirect`] (a pasted redirect URL). Both
//! feed one first-wins slot, so there is never a second token exchange; the loser gets
//! [`SubmitError::AlreadyCompleted`]. Neither input returns before the exchange has finished.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use tokio::sync::{Mutex, oneshot};

/// How one login attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    /// Tokens are stored. `key` is the credential-store key (`<server>:<url>`), never a token.
    Success { key: String },
    /// No redirect arrived before the attempt's single deadline.
    Expired,
    /// A redirect arrived but the token exchange failed.
    ExchangeFailed(String),
    /// The user (or the authorization server) refused the authorization.
    Denied(String),
    /// The attempt could not start: discovery, registration or the loopback bind failed.
    SetupFailed(String),
}

/// Fired once per attempt, before the browser open is tried.
/// `auth_url` contains the OAuth `state`; it is for display only and must not be logged.
#[derive(Clone)]
pub struct AuthUrlEvent {
    pub server: String,
    pub auth_url: String,
    /// Loopback callback port the redirect URI was registered with.
    pub port: u16,
    /// Time left until the attempt expires, measured when the event fires.
    pub expires_in: Duration,
    pub deadline: SystemTime,
}

impl std::fmt::Debug for AuthUrlEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthUrlEvent")
            .field("server", &self.server)
            .field("auth_url", &"<redacted>")
            .field("port", &self.port)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

pub type AuthUrlHook = Arc<dyn Fn(&AuthUrlEvent) + Send + Sync>;
pub type BrowserOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Per-attempt knobs. `Default` is the production configuration.
#[derive(Clone)]
pub struct LoginOpts {
    /// The one deadline for the attempt; covers the browser callback and a pasted redirect alike.
    pub timeout: Duration,
    /// How often the credential store is polled for a token written by another process.
    pub poll_interval: Duration,
    /// Replaces the system browser opener. `None` uses the system opener.
    pub opener: Option<BrowserOpener>,
    /// Receives the [`AuthUrlEvent`]; falls back to the process-wide hook when `None`.
    pub on_auth_url: Option<AuthUrlHook>,
}

/// Why a redirect submitted through [`submit_redirect`] was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubmitError {
    /// No login attempt is pending for that `state`.
    #[error("no login is waiting for that state; run the login again")]
    UnknownState,
    /// The redirect URL carries a different `state` than the attempt it was submitted to.
    #[error("the redirect URL belongs to a different login attempt")]
    StateMismatch,
    /// The redirect is not a usable authorization response. The attempt stays alive.
    #[error("{0}")]
    Malformed(String),
    /// Another input already finished (or is finishing) this attempt.
    #[error("this login attempt has already finished")]
    AlreadyCompleted,
    /// The redirect reported that authorization was refused. This ends the attempt.
    #[error("{0}")]
    Denied(String),
    /// The redirect was accepted but the token exchange failed. This ends the attempt.
    #[error("{0}")]
    ExchangeFailed(String),
}

/// Why pasted text is not a usable redirect URL for the attempt on `expected_port`.
/// Messages never echo the authorization code or state.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasteError {
    #[error("nothing was pasted")]
    Empty,
    #[error("that is not a redirect URL; expected http://127.0.0.1:{expected_port}/callback?...")]
    NotCallbackUrl { expected_port: u16 },
    #[error("the redirect URL uses port {got}, but this login is listening on port {expected_port}")]
    WrongPort { got: u16, expected_port: u16 },
    /// Looks like the right URL but is cut off; a caller reading lines can keep reading.
    #[error("the redirect URL is incomplete (no `{0}` parameter)")]
    Incomplete(&'static str),
    #[error("{0}")]
    OAuthError(String),
}

/// A pasted redirect that passed the shape check.
#[derive(Clone, PartialEq, Eq)]
pub struct PastedRedirect {
    /// The cleaned redirect URL (whitespace and wrapping quotes removed). Contains the code.
    pub url: String,
    pub state: String,
}

impl std::fmt::Debug for PastedRedirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PastedRedirect")
            .field("url", &"<redacted>")
            .field("state", &"<redacted>")
            .finish()
    }
}

/// Pure shape check for text pasted from a browser's address bar.
/// Accepts only `http://127.0.0.1:<expected_port>/callback?...`, tolerating surrounding whitespace,
/// wrapping quotes or angle brackets, and line wraps inserted by a terminal.
pub fn parse_pasted_redirect(input: &str, expected_port: u16) -> Result<PastedRedirect, PasteError> {
    let _ = (input, expected_port);
    todo!("parse_pasted_redirect")
}

/// The OAuth `state` carried by an authorization URL.
pub fn auth_url_state(auth_url: &str) -> Option<String> {
    url::Url::parse(auth_url)
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
}

/// Feeds a redirect URL to the pending attempt whose OAuth `state` is `state`.
/// Returns only after the token exchange has finished. A bad redirect returns an error and keeps the
/// attempt alive; the first accepted redirect (this or the loopback callback) wins.
pub async fn submit_redirect(state: &str, redirect_url: &str) -> Result<(), SubmitError> {
    let _ = (state, redirect_url);
    todo!("submit_redirect")
}

/// Installs the process-wide [`AuthUrlHook`] used by attempts that do not carry their own.
pub fn set_auth_url_hook(hook: Option<AuthUrlHook>) {
    let _ = hook;
    todo!("set_auth_url_hook")
}

#[allow(dead_code)]
type _Unused = (HashMap<String, String>, VecDeque<String>, LazyLock<()>, Mutex<()>, oneshot::Sender<()>);
