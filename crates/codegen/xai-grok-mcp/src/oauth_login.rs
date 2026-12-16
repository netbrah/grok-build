//! Login-attempt plumbing for MCP OAuth: the typed outcome, the auth-URL event, the pending-login
//! registry keyed by `state`, and the pure parser for a pasted redirect URL.
//!
//! A login attempt (see [`crate::oauth`]) registers itself here under its OAuth `state`. Two inputs can
//! finish it: the loopback `/callback` handler and [`submit_redirect`] (a pasted redirect URL). Both
//! feed one first-wins slot, so there is never a second token exchange; the loser gets
//! [`SubmitError::AlreadyCompleted`]. Neither input returns before the exchange has finished.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::{Notify, oneshot, watch};

use crate::oauth::{OAuthCallbackPayload, parse_oauth_callback_params};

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
    /// Stopped from outside before anyone decided it: a forced login replaced it, or the user backed out.
    Cancelled,
}

/// Called when a login has to wait for another one.
pub type WaitHook = Arc<dyn Fn() + Send + Sync>;

/// Why a latch was closed without a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Closing {
    /// A token showed up on disk: the login is done.
    Done,
    /// The deadline passed.
    Expired,
    /// Stopped from outside ([cancel_login]).
    Stopped,
    /// A redirect was accepted and its token exchange failed.
    Failed,
    /// The authorization was refused.
    Denied,
    /// The attempt was dropped before it decided anything (a task abort, a runtime shutdown).
    Aborted,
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
    /// Called once when another login for the same server holds the lock and this one has to wait.
    pub on_wait: Option<WaitHook>,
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
    /// The attempt's deadline passed before anyone finished it.
    #[error("this login took too long; run it again")]
    Expired,
    /// The redirect reported that authorization was refused. This ends the attempt.
    #[error("{0}")]
    Denied(String),
    /// The redirect was accepted but the token exchange failed. This ends the attempt.
    #[error("{0}")]
    ExchangeFailed(String),
    /// A late input for an attempt whose token exchange had already failed.
    #[error("that sign-in didn't work; run it again")]
    PreviouslyFailed,
    /// A late input for an attempt that had already been refused.
    #[error("that sign-in was cancelled; run it again")]
    PreviouslyDenied,
    /// Another input arrived while the first one's token exchange is still running.
    #[error("that sign-in is still being checked")]
    InProgress,
}

/// Why pasted text is not a usable redirect URL for the attempt on `expected_port`.
/// Messages never echo the authorization code or state.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasteError {
    #[error("nothing was pasted")]
    Empty,
    #[error("that is not a redirect URL; expected http://127.0.0.1:{expected_port}/callback?...")]
    NotCallbackUrl { expected_port: u16 },
    #[error(
        "the redirect URL uses port {got}, but this login is listening on port {expected_port}"
    )]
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

/// The user-facing words of a login, shared by the terminal command and the /mcps paste box so both
/// say the same thing. Plain language: no protocol terms in the main text.
pub mod copy {
    use super::{LoginOutcome, PasteError, SubmitError};

    pub const STEP_1: &str = "1. Sign in using the browser window that opened.";
    pub const STEP_2: &str = "2. You'll see \"This site can't be reached\". Normal, nothing broke.";
    pub const STEP_3: &str = "3. Copy the whole address from your browser's address bar.";
    pub const STEP_4: &str = "4. Paste it here and press Enter.";
    pub const LINK_LABEL: &str = "link:";

    pub const NOT_A_URL: &str = "That's not quite it. Copy the whole address from the address bar.";
    pub const NO_CODE: &str = "Finish signing in first.";
    pub const DENIED: &str = "Sign-in was cancelled. Run the command again.";
    pub const STALE: &str = "This link is from an older attempt. Press r to start fresh.";
    pub const ALREADY_SIGNED_IN: &str = "You're already signed in ✓";
    pub const SIGNED_IN: &str = "Signed in ✓";
    /// The attempt was stopped by a newer login or by the user backing out.
    pub const CANCELLED: &str = "Sign-in was stopped.";
    /// The CLI and the /mcps screen share these lines; the names below stay for callers that
    /// asked for the screen's wording.
    pub const STALE_PRESS_R: &str = STALE;
    pub const EXPIRED_PRESS_R: &str = EXPIRED;
    /// Shown once when another sign-in for the same server holds the lock.
    pub const WAITING: &str = "Another sign-in for this server is running. Waiting for it…";
    pub const EXPIRED: &str = "That took too long. Press r to try again.";
    pub const FAILED: &str = "That sign-in didn't work. Press r to try again.";
    /// A second input while the first one's exchange is still running.
    pub const CHECKING: &str = "Checking that sign-in…";
    pub const FAILED_PRESS_R: &str = FAILED;

    /// The one-shot command line has no r key and nothing opens on a headless host, so it keeps each
    /// shared line's first sentence and swaps the ending (and the first step).
    pub const STEP_1_CLI: &str = "1. Open the link below and sign in (it may already be open).";
    pub const STALE_CLI: &str = "This link is from an older attempt. Run the command again.";
    pub const EXPIRED_CLI: &str = "That took too long. Run the command again.";
    pub const FAILED_CLI: &str = "That sign-in didn't work. Run the command again.";

    /// [paste_error], worded for the command line.
    pub fn paste_error_cli(error: &PasteError) -> Option<String> {
        paste_error_on(Surface::Cli, error)
    }

    /// [submit_error], worded for the command line.
    pub fn submit_error_cli(error: &SubmitError) -> String {
        submit_error_on(Surface::Cli, error)
    }

    /// [outcome_line], worded for the command line.
    pub fn outcome_line_cli(outcome: &LoginOutcome) -> String {
        outcome_line_on(Surface::Cli, outcome)
    }

    #[derive(Clone, Copy)]
    enum Surface {
        Screen,
        Cli,
    }

    impl Surface {
        fn stale(self) -> &'static str {
            match self {
                Self::Screen => STALE,
                Self::Cli => STALE_CLI,
            }
        }
        fn expired(self) -> &'static str {
            match self {
                Self::Screen => EXPIRED,
                Self::Cli => EXPIRED_CLI,
            }
        }
        fn failed(self) -> &'static str {
            match self {
                Self::Screen => FAILED,
                Self::Cli => FAILED_CLI,
            }
        }
    }

    /// "Sign in to 'name'".
    pub fn headline(server: &str) -> String {
        format!("Sign in to '{server}'")
    }

    /// "This link works for 10 minutes."
    pub fn lifetime(expires_in: std::time::Duration) -> String {
        let mins = expires_in.as_secs().div_ceil(60).max(1);
        format!(
            "This link works for {mins} minute{}.",
            if mins == 1 { "" } else { "s" }
        )
    }

    /// The one line for a pasted text that was not accepted; None for an empty paste (ignored).
    pub fn paste_error(error: &PasteError) -> Option<String> {
        paste_error_on(Surface::Screen, error)
    }

    fn paste_error_on(surface: Surface, error: &PasteError) -> Option<String> {
        Some(match error {
            PasteError::Empty => return None,
            PasteError::NotCallbackUrl { .. } => NOT_A_URL.to_string(),
            // Every attempt listens on its own port, so another port is an older attempt.
            PasteError::WrongPort { .. } => surface.stale().to_string(),
            PasteError::Incomplete("code") => NO_CODE.to_string(),
            PasteError::Incomplete(_) => NOT_A_URL.to_string(),
            PasteError::OAuthError(message) if message.contains("access_denied") => {
                DENIED.to_string()
            }
            PasteError::OAuthError(_) => surface.failed().to_string(),
        })
    }

    /// The one line for an address that the attempt refused or could not finish.
    pub fn submit_error(error: &SubmitError) -> String {
        submit_error_on(Surface::Screen, error)
    }

    fn submit_error_on(surface: Surface, error: &SubmitError) -> String {
        match error {
            SubmitError::UnknownState | SubmitError::StateMismatch => surface.stale().to_string(),
            SubmitError::AlreadyCompleted => ALREADY_SIGNED_IN.to_string(),
            SubmitError::Expired => surface.expired().to_string(),
            SubmitError::Denied(_) => DENIED.to_string(),
            SubmitError::ExchangeFailed(_) => surface.failed().to_string(),
            SubmitError::PreviouslyFailed => surface.failed().to_string(),
            SubmitError::PreviouslyDenied => DENIED.to_string(),
            SubmitError::InProgress => CHECKING.to_string(),
            SubmitError::Malformed(message) if message.to_lowercase().contains("code") => {
                NO_CODE.to_string()
            }
            SubmitError::Malformed(_) => NOT_A_URL.to_string(),
        }
    }

    /// The same, worded for the /mcps screen, where the way forward is a key, not a command.
    pub fn submit_error_in_tui(error: &SubmitError) -> String {
        match error {
            SubmitError::UnknownState | SubmitError::StateMismatch => STALE_PRESS_R.to_string(),
            SubmitError::Expired => EXPIRED_PRESS_R.to_string(),
            SubmitError::ExchangeFailed(_) | SubmitError::PreviouslyFailed => {
                FAILED_PRESS_R.to_string()
            }
            other => submit_error(other),
        }
    }

    /// The one line that ends a login.
    pub fn outcome_line(outcome: &LoginOutcome) -> String {
        outcome_line_on(Surface::Screen, outcome)
    }

    fn outcome_line_on(surface: Surface, outcome: &LoginOutcome) -> String {
        match outcome {
            LoginOutcome::Success { .. } => SIGNED_IN.to_string(),
            LoginOutcome::Expired => surface.expired().to_string(),
            LoginOutcome::Denied(_) => DENIED.to_string(),
            LoginOutcome::ExchangeFailed(_) => surface.failed().to_string(),
            LoginOutcome::Cancelled => CANCELLED.to_string(),
            LoginOutcome::SetupFailed(message) => format!("Couldn't start sign-in: {message}"),
        }
    }
}

/// Strips what terminals and chat apps add around a pasted address: bracketed-paste markers (with or
/// without their escape byte), control characters, whitespace of any kind (a wrapped address) and
/// wrapping quotes or angle brackets.
pub fn clean_pasted(input: &str) -> String {
    input
        .replace("\u{1b}[200~", "")
        .replace("\u{1b}[201~", "")
        .replace("[200~", "")
        .replace("[201~", "")
        .chars()
        .filter(|c| {
            !c.is_control() && !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>' | '`')
        })
        .collect()
}

/// Pure shape check for text pasted from a browser's address bar.
/// Accepts only `http://127.0.0.1:<expected_port>/callback?...`, tolerating surrounding whitespace,
/// wrapping quotes or angle brackets, and line wraps inserted by a terminal.
pub fn parse_pasted_redirect(
    input: &str,
    expected_port: u16,
) -> Result<PastedRedirect, PasteError> {
    let cleaned = clean_pasted(input);
    if cleaned.is_empty() {
        return Err(PasteError::Empty);
    }
    let not_callback = PasteError::NotCallbackUrl { expected_port };
    let mut url = url::Url::parse(&cleaned).map_err(|_| not_callback.clone())?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/callback"
    {
        return Err(not_callback);
    }
    let got = url.port_or_known_default().unwrap_or(0);
    if got != expected_port {
        return Err(PasteError::WrongPort { got, expected_port });
    }
    url.set_fragment(None);
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if params.contains_key("error") {
        let message = parse_oauth_callback_params(&params)
            .err()
            .unwrap_or_default();
        return Err(PasteError::OAuthError(message));
    }
    if params.get("code").is_none_or(|c| c.is_empty()) {
        return Err(PasteError::Incomplete("code"));
    }
    let Some(state) = params.get("state").filter(|s| !s.is_empty()).cloned() else {
        return Err(PasteError::Incomplete("state"));
    };
    Ok(PastedRedirect {
        url: url.into(),
        state,
    })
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
    let slot = {
        let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        match registry.pending.get(state) {
            Some(slot) => Arc::clone(slot),
            None => match registry.finished.iter().find(|(s, _)| s == state) {
                Some((_, Closing::Expired)) => return Err(SubmitError::Expired),
                Some((_, Closing::Failed)) => return Err(SubmitError::PreviouslyFailed),
                Some((_, Closing::Denied)) => return Err(SubmitError::PreviouslyDenied),
                Some(_) => return Err(SubmitError::AlreadyCompleted),
                None => return Err(SubmitError::UnknownState),
            },
        }
    };
    let cleaned: String = redirect_url
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let url = url::Url::parse(&cleaned)
        .map_err(|_| SubmitError::Malformed("the redirect is not a valid URL".to_string()))?;
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
    slot.deliver(&params).await
}

static AUTH_URL_HOOK: LazyLock<Mutex<Option<AuthUrlHook>>> = LazyLock::new(|| Mutex::new(None));

/// Installs the process-wide [`AuthUrlHook`] used by attempts that do not carry their own.
pub fn set_auth_url_hook(hook: Option<AuthUrlHook>) {
    *AUTH_URL_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

/// Called with the server's name when a login has to wait for another one and carries no hook of its own.
pub type ProcessWaitHook = Arc<dyn Fn(&str) + Send + Sync>;

static WAIT_HOOK: LazyLock<Mutex<Option<ProcessWaitHook>>> = LazyLock::new(|| Mutex::new(None));

/// Installs the process-wide [ProcessWaitHook], like [set_auth_url_hook] does for the link.
pub fn set_wait_hook(hook: Option<ProcessWaitHook>) {
    *WAIT_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

pub(crate) fn process_wait_hook() -> Option<ProcessWaitHook> {
    WAIT_HOOK.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

tokio::task_local! {
    static SCOPED_AUTH_URL_HOOK: AuthUrlHook;
}

/// Runs fut with hook as the link receiver of every login fut itself drives (the login runs inside fut's
/// own future, not in a spawned task). The link goes to this hook alone: not to the process-wide hook, and
/// not to the hook of any other scope, so a caller hears only about the login it started.
pub async fn with_auth_url_hook<F: std::future::Future>(hook: AuthUrlHook, fut: F) -> F::Output {
    SCOPED_AUTH_URL_HOOK.scope(hook, fut).await
}

tokio::task_local! {
    static SCOPED_WAIT_HOOK: ProcessWaitHook;
}

/// Runs fut with hook told when a login fut itself drives has to wait for another sign-in. Read by the login
/// before it waits on the lock, so it works although the wait itself runs on a blocking thread.
pub async fn with_wait_hook<F: std::future::Future>(hook: ProcessWaitHook, fut: F) -> F::Output {
    SCOPED_WAIT_HOOK.scope(hook, fut).await
}

/// Announces, as a login inside the enclosing scope would, that server is waiting for another sign-in.
/// Public so a test can play the login's part.
pub fn announce_wait(server: &str) {
    if let Some(hook) = scoped_wait_hook().or_else(process_wait_hook) {
        hook(server);
    }
}

/// The wait hook of the enclosing with_wait_hook scope, if the caller is inside one.
pub(crate) fn scoped_wait_hook() -> Option<ProcessWaitHook> {
    SCOPED_WAIT_HOOK.try_with(Clone::clone).ok()
}

/// The hook of the enclosing with_auth_url_hook scope, if the caller is inside one.
pub(crate) fn scoped_auth_url_hook() -> Option<AuthUrlHook> {
    SCOPED_AUTH_URL_HOOK.try_with(Clone::clone).ok()
}

pub(crate) fn process_auth_url_hook() -> Option<AuthUrlHook> {
    AUTH_URL_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// What one accepted input hands to the attempt.
pub(crate) enum DeliveryMsg {
    Code(OAuthCallbackPayload),
    Denied(String),
}

/// An accepted input plus the channel the attempt answers on once the exchange is over.
pub(crate) struct Delivery {
    pub(crate) msg: DeliveryMsg,
    pub(crate) reply: oneshot::Sender<Result<(), SubmitError>>,
}

/// The first-wins slot of one attempt, shared by the loopback handler and [`submit_redirect`].
pub(crate) struct LoginSlot {
    state: String,
    latch: Mutex<Latch>,
    /// The attempt's stop signal and ended flag.
    handle: Arc<AttemptHandle>,
}

/// One latch per attempt. Open until exactly one party takes it: a delivery (a code or a refusal,
/// from the callback or a paste) claims it, or the disk poll or the deadline closes it. Whoever
/// takes it decides the attempt; everyone else gets AlreadyCompleted.
enum Latch {
    Open(oneshot::Sender<Delivery>),
    Claimed,
    Closed(Closing),
}

impl LoginSlot {
    /// Closes the latch for the given reason. Returns false when a delivery already holds it.
    pub(crate) fn close_as(&self, reason: Closing) -> bool {
        let mut latch = self.latch.lock().unwrap_or_else(|e| e.into_inner());
        match *latch {
            Latch::Open(_) => {
                *latch = Latch::Closed(reason);
                true
            }
            Latch::Closed(_) => true,
            Latch::Claimed => false,
        }
    }

    /// Records how the attempt ended on its latch, whatever state it was in, so an input that arrives
    /// before the attempt is unregistered hears the real reason instead of "in progress".
    pub(crate) fn settle(&self, reason: Closing) {
        let mut latch = self.latch.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*latch, Latch::Closed(_)) {
            *latch = Latch::Closed(reason);
        }
    }

    /// Resolves when someone asked for this attempt to stop.
    pub(crate) async fn cancelled(&self) {
        self.handle.cancel.notified().await;
    }

    /// Closes the latch for a decision that is not a delivery (the disk poll or the deadline).
    /// Returns false when a delivery already holds the latch: that claimant decides the attempt.
    pub(crate) fn close(&self) -> bool {
        let mut latch = self.latch.lock().unwrap_or_else(|e| e.into_inner());
        match *latch {
            Latch::Open(_) => {
                *latch = Latch::Closed(Closing::Done);
                true
            }
            Latch::Closed(_) => true,
            Latch::Claimed => false,
        }
    }

    /// Validates the redirect parameters against this attempt and, if they are acceptable and nobody
    /// has won yet, hands them to the attempt and waits for the exchange result. Invalid input is
    /// rejected without consuming the slot.
    pub(crate) async fn deliver(
        &self,
        params: &HashMap<String, String>,
    ) -> Result<(), SubmitError> {
        let msg = if params.contains_key("error") {
            if params.get("state").map(String::as_str) != Some(self.state.as_str()) {
                return Err(SubmitError::StateMismatch);
            }
            DeliveryMsg::Denied(
                parse_oauth_callback_params(params)
                    .err()
                    .unwrap_or_default(),
            )
        } else {
            let payload = parse_oauth_callback_params(params).map_err(SubmitError::Malformed)?;
            if payload.state != self.state {
                return Err(SubmitError::StateMismatch);
            }
            DeliveryMsg::Code(payload)
        };
        let tx = {
            let mut latch = self.latch.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *latch, Latch::Claimed) {
                Latch::Open(tx) => tx,
                taken => {
                    let refusal = match &taken {
                        Latch::Closed(Closing::Expired) => SubmitError::Expired,
                        Latch::Closed(Closing::Stopped | Closing::Aborted) => {
                            SubmitError::UnknownState
                        }
                        Latch::Closed(Closing::Failed) => SubmitError::PreviouslyFailed,
                        Latch::Closed(Closing::Denied) => SubmitError::PreviouslyDenied,
                        Latch::Closed(Closing::Done) => SubmitError::AlreadyCompleted,
                        Latch::Claimed | Latch::Open(_) => SubmitError::InProgress,
                    };
                    *latch = taken;
                    return Err(refusal);
                }
            }
        };
        let (reply, reply_rx) = oneshot::channel();
        tx.send(Delivery { msg, reply })
            .map_err(|_| SubmitError::AlreadyCompleted)?;
        reply_rx.await.unwrap_or(Err(SubmitError::UnknownState))
    }
}

const FINISHED_MEMORY: usize = 128;

#[derive(Default)]
struct Registry {
    pending: HashMap<String, Arc<LoginSlot>>,
    /// The newest open attempt of each server, so a forced login or Esc can stop it.
    by_server: HashMap<String, Arc<AttemptHandle>>,
    /// Recently ended attempts, so a late input reads "already finished" rather than "unknown".
    finished: VecDeque<(String, Closing)>,
    /// Bumped each time a forced login starts for a server; a login that began earlier and is
    /// still waiting for the lock gives way when it sees the number moved.
    epochs: HashMap<String, u64>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

/// What one login for a server shares from the moment it holds the lock to its last step: the stop
/// signal and the "ended" flag. It is registered before discovery, so a forced login can stop an
/// attempt that has not registered an OAuth state yet.
pub(crate) struct AttemptHandle {
    /// Set by [cancel_login]; the attempt stops unless a delivery already claimed the latch.
    cancel: Notify,
    /// Turns true when the attempt has fully ended (its listener is stopping and it is unregistered).
    ended: watch::Sender<bool>,
}

/// Why a setup step did not finish.
pub(crate) enum SetupStop {
    Cancelled,
    Expired,
}

impl SetupStop {
    pub(crate) fn outcome(&self) -> LoginOutcome {
        match self {
            SetupStop::Cancelled => LoginOutcome::Cancelled,
            SetupStop::Expired => LoginOutcome::Expired,
        }
    }
}

/// One login attempt for a server, from its first step (discovery) to its last. It owns the attempt's
/// single deadline and is what [cancel_login] finds.
pub(crate) struct AttemptGuard {
    server: String,
    handle: Arc<AttemptHandle>,
    deadline: tokio::time::Instant,
}

/// The server's login epoch. A login reads it before it waits for the lock and compares after.
pub(crate) fn login_epoch(server_name: &str) -> u64 {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .epochs
        .get(server_name)
        .copied()
        .unwrap_or(0)
}

/// A forced login is starting: every login of this server that began earlier and has not yet
/// started its attempt is now out of date and must end as stopped instead of running. Returns the
/// epoch it set, which is the one the forced login itself runs under: re-reading it later could
/// pick up a newer forced login's number and hide that this one was superseded.
pub(crate) fn supersede_logins(server_name: &str) -> u64 {
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let epoch = registry.epochs.entry(server_name.to_string()).or_insert(0);
    *epoch += 1;
    *epoch
}

/// Registers the attempt of a server that now holds its login lock.
pub(crate) fn begin_attempt(server_name: &str, timeout: Duration) -> AttemptGuard {
    let handle = Arc::new(AttemptHandle {
        cancel: Notify::new(),
        ended: watch::channel(false).0,
    });
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .by_server
        .insert(server_name.to_string(), Arc::clone(&handle));
    AttemptGuard {
        server: server_name.to_string(),
        handle,
        deadline: tokio::time::Instant::now() + timeout,
    }
}

impl AttemptGuard {
    /// The attempt's single deadline: discovery, registration, the link and the wait for the code.
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }

    /// Runs one setup step, giving up at the deadline or when the attempt is stopped.
    pub(crate) async fn within<T>(
        &self,
        step: impl std::future::Future<Output = T>,
    ) -> Result<T, SetupStop> {
        tokio::select! {
            out = step => Ok(out),
            () = self.handle.cancel.notified() => Err(SetupStop::Cancelled),
            () = tokio::time::sleep_until(self.deadline) => Err(SetupStop::Expired),
        }
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        if registry
            .by_server
            .get(&self.server)
            .is_some_and(|open| Arc::ptr_eq(open, &self.handle))
        {
            registry.by_server.remove(&self.server);
        }
        drop(registry);
        let _ = self.handle.ended.send(true);
    }
}

/// Keeps the attempt's OAuth state registered; dropping it moves the state to the finished memory.
pub(crate) struct PendingLogin {
    ending: Closing,
    state: String,
    slot: Arc<LoginSlot>,
}

impl PendingLogin {
    /// Records how the attempt ended, on the latch and in the finished memory, so a late input gets
    /// the right answer. An attempt dropped before it says how it ended counts as aborted.
    pub(crate) fn set_ending(&mut self, ending: Closing) {
        self.slot.settle(ending);
        self.ending = ending;
    }
}

impl Drop for PendingLogin {
    fn drop(&mut self) {
        let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        registry.pending.remove(&self.state);
        // A stopped or aborted attempt was never decided, so a late input to it is simply unknown.
        if !matches!(self.ending, Closing::Stopped | Closing::Aborted) {
            registry
                .finished
                .push_back((std::mem::take(&mut self.state), self.ending));
        }
        while registry.finished.len() > FINISHED_MEMORY {
            registry.finished.pop_front();
        }
    }
}

#[cfg(test)]
pub(crate) fn register(state: &str) -> (Arc<LoginSlot>, PendingLogin, oneshot::Receiver<Delivery>) {
    let handle = Arc::new(AttemptHandle {
        cancel: Notify::new(),
        ended: watch::channel(false).0,
    });
    register_inner(handle, state)
}

/// Registers the OAuth state of an attempt that [begin_attempt] already registered.
pub(crate) fn register_for(
    attempt: &AttemptGuard,
    state: &str,
) -> (Arc<LoginSlot>, PendingLogin, oneshot::Receiver<Delivery>) {
    register_inner(Arc::clone(&attempt.handle), state)
}

fn register_inner(
    handle: Arc<AttemptHandle>,
    state: &str,
) -> (Arc<LoginSlot>, PendingLogin, oneshot::Receiver<Delivery>) {
    let (tx, rx) = oneshot::channel();
    let slot = Arc::new(LoginSlot {
        state: state.to_string(),
        latch: Mutex::new(Latch::Open(tx)),
        handle,
    });
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending
        .insert(state.to_string(), Arc::clone(&slot));
    let pending = PendingLogin {
        ending: Closing::Aborted,
        state: state.to_string(),
        slot: Arc::clone(&slot),
    };
    (slot, pending, rx)
}

/// How long [cancel_login] waits for the stopped attempt to finish tearing down.
const CANCEL_WAIT: Duration = Duration::from_secs(5);

/// Stops the open login attempt for a server and waits (bounded) until it has ended and its listener
/// is stopping. An attempt whose code is already being exchanged is not interrupted: its claimant
/// decides. Returns whether an attempt was found.
pub async fn cancel_login(server_name: &str) -> bool {
    let handle = REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .by_server
        .get(server_name)
        .cloned();
    let Some(handle) = handle else {
        return false;
    };
    let mut ended = handle.ended.subscribe();
    handle.cancel.notify_one();
    let _ = tokio::time::timeout(CANCEL_WAIT, ended.wait_for(|done| *done)).await;
    true
}
