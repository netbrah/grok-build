use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::{Mutex, oneshot, watch};

use crate::oauth_config::McpOAuthConfig;
pub use crate::oauth_login::{
    AuthUrlEvent, AuthUrlHook, BrowserOpener, LoginOpts, LoginOutcome, PasteError, PastedRedirect,
    ProcessWaitHook, SubmitError, auth_url_state, cancel_login, parse_pasted_redirect,
    set_auth_url_hook, set_wait_hook, submit_redirect, announce_wait, with_auth_url_hook, with_wait_hook,
};
use crate::rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationMetadataSource,
    InMemoryStateStore, OAuthClientConfig, StateStore,
};

const MCP_OAUTH_CLIENT_NAME: &str = "Grok";

#[cfg(debug_assertions)]
const CONSENT_URL_FILE_ENV: &str = "GROK_TEST_MCP_CONSENT_URL_FILE";

pub const CREDENTIAL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// The single deadline of one login attempt; it covers the browser callback and a pasted redirect alike.
pub const BROWSER_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

#[cfg(unix)]
const AUTH_LOCK_WAIT: std::time::Duration =
    BROWSER_AUTH_TIMEOUT.saturating_add(std::time::Duration::from_secs(60));

/// Test hook: shortens how long a login waits for another one's lock.
#[cfg(all(test, unix))]
pub(crate) static AUTH_LOCK_WAIT_OVERRIDE: std::sync::Mutex<Option<std::time::Duration>> =
    std::sync::Mutex::new(None);

#[cfg(unix)]
fn auth_lock_wait() -> std::time::Duration {
    #[cfg(test)]
    if let Some(wait) = *AUTH_LOCK_WAIT_OVERRIDE.lock().unwrap() {
        return wait;
    }
    AUTH_LOCK_WAIT
}

/// rmcp's discovery client has no request timeout; a hung authorization server would otherwise wedge the flow and the manager lock.
pub(crate) const OAUTH_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long an explicit login (the user is waiting and sees the error) gives discovery.
pub(crate) const LOGIN_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) async fn discover_metadata_bounded(
    manager: &AuthorizationManager,
) -> Result<AuthorizationMetadata, AuthError> {
    discover_metadata_within(manager, OAUTH_DISCOVERY_TIMEOUT).await
}

pub(crate) async fn discover_metadata_within(
    manager: &AuthorizationManager,
    limit: std::time::Duration,
) -> Result<AuthorizationMetadata, AuthError> {
    // rmcp 3.x `resolve_metadata` never fails discovery: it degrades to legacy endpoints guessed from the base URL. The probe's auth decision needs the rmcp 2.x "no OAuth support" signal back, so the fallback maps to `NoAuthorizationSupport` instead of guessing endpoints.
    let resolve = async {
        let resolution = manager.resolve_metadata().await?;
        if resolution.source == AuthorizationMetadataSource::LegacyEndpointFallback {
            return Err(AuthError::NoAuthorizationSupport);
        }
        Ok(resolution.metadata)
    };
    tokio::time::timeout(limit, resolve)
        .await
        .unwrap_or_else(|_| {
            Err(AuthError::InternalError(format!(
                "OAuth metadata discovery timed out after {}s",
                limit.as_secs()
            )))
        })
}

impl Default for LoginOpts {
    fn default() -> Self {
        Self {
            timeout: BROWSER_AUTH_TIMEOUT,
            poll_interval: CREDENTIAL_POLL_INTERVAL,
            opener: None,
            on_auth_url: None,
            on_wait: None,
        }
    }
}

/// Runs one browser login for `server_name` from scratch and reports how it ended.
///
/// Always starts a fresh authorization (no refresh shortcut). Fails closed: a discovery error or
/// timeout is returned as [`LoginOutcome::SetupFailed`], never resolved to "this server has no OAuth".
/// The attempt registers under its OAuth `state` so a pasted redirect ([`submit_redirect`]) and the
/// loopback callback race for one token exchange.
pub async fn login_mcp_server(
    server_name: &str,
    server_url: &str,
    byo_config: Option<&McpOAuthConfig>,
    opts: LoginOpts,
) -> LoginOutcome {
    // One login per server at a time, across processes and inside this one. A second caller waits
    // here; if the first one signed in, that is this one's result too, otherwise it starts its own.
    let epoch = crate::oauth_login::login_epoch(server_name);
    let token_before = stored_access_token(server_name, server_url).await;
    let _lock = match lock_auth(server_name, opts.on_wait.clone(), epoch).await {
        Ok(lock) => lock,
        Err(e) => return e.into_outcome(),
    };
    // Registered as soon as the lock is held, so a forced login can stop this attempt in any step.
    let attempt = crate::oauth_login::begin_attempt(server_name, opts.timeout);
    // A forced login that started while this one waited has already looked for an attempt to stop
    // and found none; checking after registering means any later one finds this attempt instead.
    if crate::oauth_login::login_epoch(server_name) != epoch {
        return LoginOutcome::Cancelled;
    }
    let token_after = stored_access_token(server_name, server_url).await;
    if token_after.is_some() && token_after != token_before {
        tracing::info!(
            server = server_name,
            "Another login finished while this one waited; reusing it"
        );
        return LoginOutcome::Success {
            key: credential_key(server_name, server_url),
        };
    }
    let manager = match attempt
        .within(ready_login_manager(server_name, server_url))
        .await
    {
        Ok(Ok(manager)) => manager,
        Ok(Err(outcome)) => return outcome,
        Err(stop) => return stop.outcome(),
    };
    run_login_attempt_in(
        server_name,
        server_url,
        &manager,
        byo_config,
        &opts,
        &attempt,
    )
    .await
}

/// A fresh manager with the credential store attached and fail-closed discovery already done.
async fn ready_login_manager(
    server_name: &str,
    server_url: &str,
) -> Result<Arc<Mutex<AuthorizationManager>>, LoginOutcome> {
    let parsed_url = match url::Url::parse(server_url) {
        Ok(url) => url,
        Err(e) => {
            return Err(LoginOutcome::SetupFailed(format!(
                "Invalid MCP server URL: {e}"
            )));
        }
    };
    let mut manager = match crate::oauth_http::new_authorization_manager(server_url).await {
        Ok(manager) => manager,
        Err(e) => {
            return Err(LoginOutcome::SetupFailed(format!(
                "Failed to create OAuth manager: {e}"
            )));
        }
    };
    manager.set_credential_store(crate::credentials::McpCredentialStoreAdapter::new(
        server_name.to_string(),
        parsed_url,
    ));
    match discover_metadata_within(&manager, LOGIN_DISCOVERY_TIMEOUT).await {
        Ok(metadata) => manager.set_metadata(metadata),
        Err(AuthError::NoAuthorizationSupport) => {
            return Err(LoginOutcome::SetupFailed(format!(
                "'{server_name}' does not advertise OAuth support; nothing to log in to"
            )));
        }
        Err(e) => {
            return Err(LoginOutcome::SetupFailed(format!(
                "OAuth discovery failed for '{server_name}': {e}"
            )));
        }
    }
    Ok(Arc::new(Mutex::new(manager)))
}

struct InFlightEntry {
    rx: watch::Receiver<Option<Result<(), LoginOutcome>>>,
    generation: u64,
}

#[allow(clippy::type_complexity)]
static IN_FLIGHT_AUTH: std::sync::LazyLock<Mutex<HashMap<String, InFlightEntry>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) async fn authenticate_mcp_server_dedup(
    server_name: &str,
    server_url: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    byo_config: Option<&McpOAuthConfig>,
    force: bool,
) -> Result<(), LoginOutcome> {
    // Taken before anything else and carried to the lock, never re-read there: by then another
    // forced login may have bumped it. A forced login bumps so every login that began earlier sees
    // it (one that waits for the lock has no registered attempt for cancel_login to find).
    let epoch = if force {
        crate::oauth_login::supersede_logins(server_name)
    } else {
        crate::oauth_login::login_epoch(server_name)
    };
    let mut in_flight = IN_FLIGHT_AUTH.lock().await;

    if in_flight
        .get(server_name)
        .is_some_and(|e| e.rx.has_changed().is_err())
    {
        in_flight.remove(server_name);
    }

    if let Some(entry) = in_flight.get(server_name) {
        if force {
            tracing::info!(
                server = server_name,
                "User-initiated auth override; stopping the old attempt"
            );
            in_flight.remove(server_name);
            drop(in_flight);
            // The old attempt must end, and release its (possibly fixed) callback port, first.
            crate::oauth_login::cancel_login(server_name).await;
            in_flight = IN_FLIGHT_AUTH.lock().await;
        } else {
            let mut rx = entry.rx.clone();
            drop(in_flight);
            tracing::info!(
                server = server_name,
                "Another task in this process is already authenticating; waiting..."
            );
            loop {
                let snapshot = rx.borrow_and_update().clone();
                if let Some(result) = snapshot {
                    if result.is_ok() {
                        let mut mgr = auth_manager.lock().await;
                        if !ensure_oauth_ready(server_name, &mut mgr).await.hydrated {
                            return Err(LoginOutcome::SetupFailed(format!(
                                "Auth for '{server_name}' completed elsewhere but this manager failed to hydrate the stored credentials"
                            )));
                        }
                    }
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Err(LoginOutcome::Cancelled);
                }
            }
        }
    }

    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (tx, rx) = watch::channel::<Option<Result<(), LoginOutcome>>>(None);
    in_flight.insert(server_name.to_string(), InFlightEntry { rx, generation });
    drop(in_flight);

    // A forced login also takes the cross-process lock, but skips the refresh the caller just tried.
    #[cfg(unix)]
    let result = authenticate_with_fs_lock(
        server_name,
        server_url,
        auth_manager,
        byo_config,
        force,
        epoch,
    )
    .await;
    #[cfg(not(unix))]
    let result = {
        // Only the unix login lock waits on the epoch; without it there is nothing here to compare.
        let _ = epoch;
        run_browser_auth_flow(
            server_name,
            server_url,
            auth_manager,
            byo_config,
            None,
            !force,
            &crate::oauth_login::begin_attempt(server_name, BROWSER_AUTH_TIMEOUT),
        )
        .await
    };

    let _ = tx.send(Some(result.clone()));
    let mut in_flight = IN_FLIGHT_AUTH.lock().await;
    if in_flight
        .get(server_name)
        .is_some_and(|e| e.generation == generation)
    {
        in_flight.remove(server_name);
    }

    result
}

/// Why a login could not take its server's lock. Fail closed: a login without the lock could run
/// next to another one for the same server.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthLockError {
    #[error("the sign-in lock can't be used ({0})")]
    Unavailable(String),
    #[error("another sign-in for this server is still running; try again in a few minutes")]
    Busy,
    /// A forced login started after this one began waiting.
    #[error("a newer sign-in took over")]
    Superseded,
}

impl AuthLockError {
    fn into_outcome(self) -> LoginOutcome {
        match self {
            Self::Superseded => LoginOutcome::Cancelled,
            other => LoginOutcome::SetupFailed(other.to_string()),
        }
    }
}

/// Takes this server's cross-process login lock, waiting (bounded) for another login to finish.
/// Calls on_wait once if it has to wait. No home, a lock file that cannot be opened and a wait that
/// ran out are errors: the caller does not go on without the lock.
#[cfg(unix)]
async fn lock_auth(
    server_name: &str,
    on_wait: Option<crate::oauth_login::WaitHook>,
    epoch: u64,
) -> Result<Option<std::fs::File>, AuthLockError> {
    let Some(lock_path) = auth_lock_path(server_name) else {
        return Err(AuthLockError::Unavailable(
            "there is no grok home folder".to_string(),
        ));
    };
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| AuthLockError::Unavailable(e.to_string()))?;
    // Both hooks are read here, before the blocking thread: a task-local is not visible inside it.
    let scoped_hook = crate::oauth_login::scoped_wait_hook();
    let process_hook = crate::oauth_login::process_wait_hook();
    let server = server_name.to_string();
    tokio::task::spawn_blocking(move || {
        use std::os::unix::io::AsRawFd;
        let fd = lock_file.as_raw_fd();
        let deadline = std::time::Instant::now() + auth_lock_wait();
        let mut announced = false;
        loop {
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Some(lock_file));
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    if crate::oauth_login::login_epoch(&server) != epoch {
                        return Err(AuthLockError::Superseded);
                    }
                    if !announced {
                        announced = true;
                        if let Some(on_wait) = &on_wait {
                            on_wait();
                        } else if let Some(hook) = scoped_hook.as_ref().or(process_hook.as_ref()) {
                            hook(&server);
                        }
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(AuthLockError::Busy);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                _ => return Err(AuthLockError::Unavailable(err.to_string())),
            }
        }
    })
    .await
    .unwrap_or_else(|e| Err(AuthLockError::Unavailable(format!("lock task failed: {e}"))))
}

#[cfg(not(unix))]
async fn lock_auth(
    _server_name: &str,
    _on_wait: Option<crate::oauth_login::WaitHook>,
    _epoch: u64,
) -> Result<Option<std::fs::File>, AuthLockError> {
    Ok(None)
}

#[cfg(unix)]
async fn authenticate_with_fs_lock(
    server_name: &str,
    server_url: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    byo_config: Option<&McpOAuthConfig>,
    force: bool,
    epoch: u64,
) -> Result<(), LoginOutcome> {
    let token_before = stored_access_token(server_name, server_url).await;
    let _lock_guard = match lock_auth(server_name, None, epoch).await {
        Ok(lock) => lock,
        Err(e) => return login_result(e.into_outcome()),
    };
    // Registered as soon as the lock is held, so a forced login can stop this attempt in any step.
    let attempt = crate::oauth_login::begin_attempt(server_name, BROWSER_AUTH_TIMEOUT);
    if crate::oauth_login::login_epoch(server_name) != epoch {
        return Err(LoginOutcome::Cancelled);
    }

    if force {
        // The caller already refreshed and hydrated this manager; an explicit re-login goes to the browser.
        return run_browser_auth_flow(
            server_name,
            server_url,
            auth_manager,
            byo_config,
            None,
            false,
            &attempt,
        )
        .await;
    }

    let ready = attempt
        .within(async {
            let mut mgr = auth_manager.lock().await;
            let readiness = ensure_oauth_ready(server_name, &mut mgr).await;
            if readiness.hydrated {
                let token_after = stored_access_token(server_name, server_url).await;
                if token_after.is_some() && token_after != token_before {
                    tracing::info!(
                        server = server_name,
                        "Another process already authenticated; reusing fresh token"
                    );
                    return None;
                }
            }
            Some(readiness)
        })
        .await;
    let readiness = match ready {
        Ok(Some(readiness)) => readiness,
        Ok(None) => return Ok(()),
        Err(stop) => return login_result(stop.outcome()),
    };

    run_browser_auth_flow(
        server_name,
        server_url,
        auth_manager,
        byo_config,
        Some(readiness),
        true,
        &attempt,
    )
    .await
}

#[cfg(unix)]
fn auth_lock_path(server_name: &str) -> Option<std::path::PathBuf> {
    auth_lock_path_in(xai_grok_config::user_grok_home(), server_name)
}

#[cfg(unix)]
fn auth_lock_path_in(
    home: Option<std::path::PathBuf>,
    server_name: &str,
) -> Option<std::path::PathBuf> {
    let safe: String = server_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(home?.join(format!("mcp_auth_{safe}.lock")))
}

/// "readiness" carries a caller's fresh [ensure_oauth_ready] result so the flow does not re-probe.
async fn run_browser_auth_flow(
    server_name: &str,
    server_url: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    byo_config: Option<&McpOAuthConfig>,
    readiness: Option<OauthReadiness>,
    refresh: bool,
    attempt: &crate::oauth_login::AttemptGuard,
) -> Result<(), LoginOutcome> {
    if refresh {
        match attempt
            .within(try_token_refresh(server_name, auth_manager, readiness))
            .await
        {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(stop) => return login_result(stop.outcome()),
        }
    }

    let opts = LoginOpts::default();
    let outcome = run_login_attempt_in(
        server_name,
        server_url,
        auth_manager,
        byo_config,
        &opts,
        attempt,
    )
    .await;
    login_result(outcome)
}

/// A finished attempt as callers see it: signed in, or the outcome that says why not.
fn login_result(outcome: LoginOutcome) -> Result<(), LoginOutcome> {
    match outcome {
        LoginOutcome::Success { .. } => Ok(()),
        other => Err(other),
    }
}

async fn stored_access_token(server_name: &str, server_url: &str) -> Option<String> {
    let url = url::Url::parse(server_url).ok()?;
    let name = server_name.to_string();
    tokio::task::spawn_blocking(move || {
        use oauth2::TokenResponse as _;
        let store = crate::credentials::McpCredentialStore::load_default().ok()?;
        store
            .get(&name, &url)
            .and_then(|entry| entry.token_response.as_ref())
            .map(|t| t.access_token().secret().to_string())
    })
    .await
    .ok()
    .flatten()
}

async fn try_token_refresh(
    server_name: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    readiness: Option<OauthReadiness>,
) -> bool {
    let mut mgr = auth_manager.lock().await;
    let hydrated = match readiness {
        Some(r) => r.hydrated,
        None => ensure_oauth_ready(server_name, &mut mgr).await.hydrated,
    };
    if !hydrated {
        return false;
    }
    match mgr.refresh_token().await {
        Ok(_) => {
            tracing::info!(
                server = server_name,
                "Token refreshed successfully (no browser)"
            );
            true
        }
        Err(e) => {
            tracing::info!(
                server = server_name,
                %e,
                "Token refresh failed, falling through to browser auth"
            );
            false
        }
    }
}

/// What one [`ensure_oauth_ready`] pass learned, for callers to consume instead of re-probing.
pub(crate) struct OauthReadiness {
    /// The bounded discovery outcome; `Ok` means fresh metadata is set on the manager, `Err` kept whatever metadata the manager already held.
    pub(crate) discovery: Result<(), AuthError>,
    /// Whether the oauth client got hydrated from the credential store.
    pub(crate) hydrated: bool,
}

/// The one prelude to `refresh_token`: bounded discovery (degrading to held metadata), then hydrate the oauth client from the store.
/// The sole caller of `initialize_from_store`; discovery runs at most once per flow.
pub(crate) async fn ensure_oauth_ready(
    server_name: &str,
    mgr: &mut AuthorizationManager,
) -> OauthReadiness {
    let discovery = match discover_metadata_bounded(mgr).await {
        Ok(metadata) => {
            mgr.set_metadata(metadata);
            Ok(())
        }
        Err(e) => {
            tracing::warn!(
                server = server_name,
                %e,
                "OAuth metadata discovery failed; continuing with existing metadata"
            );
            Err(e)
        }
    };
    let hydrated =
        match tokio::time::timeout(OAUTH_DISCOVERY_TIMEOUT, mgr.initialize_from_store()).await {
            Ok(Ok(hydrated)) => hydrated,
            Ok(Err(e)) => {
                tracing::warn!(server = server_name, %e, "OAuth client hydration failed");
                false
            }
            Err(_) => {
                tracing::warn!(server = server_name, "OAuth client hydration timed out");
                false
            }
        };
    OauthReadiness {
        discovery,
        hydrated,
    }
}

async fn bind_loopback_callback(
    byo_config: Option<&McpOAuthConfig>,
) -> Result<(tokio::net::TcpListener, String), String> {
    let requested_port = byo_config.and_then(|b| b.callback_port).unwrap_or(0);
    let addr = SocketAddr::from(([127, 0, 0, 1], requested_port));
    // A fixed port may still be closing after an attempt that just ended (a forced login or Esc).
    let mut tries_left = if requested_port == 0 { 0 } else { 30 };
    let listener = loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => break listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries_left > 0 => {
                tries_left -= 1;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => {
                return Err(format!(
                    "Failed to bind loopback port {requested_port}: {e}"
                ));
            }
        }
    };
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed to get loopback port: {e}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    Ok((listener, redirect_uri))
}

async fn build_authorization_url(
    server_name: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    byo_config: Option<&McpOAuthConfig>,
    redirect_uri: &str,
) -> Result<String, String> {
    let byo_scopes: Vec<String> = byo_config
        .and_then(|b| b.scopes.as_ref())
        .cloned()
        .unwrap_or_default();

    let mut mgr = auth_manager.lock().await;

    let scopes: Vec<String>;
    if let Some(byo) = byo_config
        && let Some(client_id) = byo.client_id.clone()
    {
        tracing::info!(
            server = server_name,
            "Using BYO client credentials (oauth_client_id from config)"
        );
        scopes = byo_scopes;
        let mut config =
            OAuthClientConfig::new(client_id, redirect_uri.to_string()).with_scopes(scopes.clone());
        config.client_secret = byo.client_secret.clone();
        mgr.configure_client(config)
            .map_err(|e| format!("Failed to configure BYO client: {e}"))?;
    } else {
        scopes = if byo_scopes.is_empty() {
            mgr.select_scopes(None, &[])
        } else {
            byo_scopes
        };
        let scope_refs: Vec<&str> = scopes.iter().map(|s| s.as_str()).collect();
        mgr.register_client(MCP_OAUTH_CLIENT_NAME, redirect_uri, &scope_refs)
            .await
            .map_err(|e| format!("Dynamic client registration failed: {e}"))?;
    }
    let scopes: Vec<&str> = scopes.iter().map(|s| s.as_str()).collect();

    mgr.get_authorization_url(&scopes)
        .await
        .map_err(|e| format!("Failed to get authorization URL: {e}"))
}

fn open_consent_browser(server_name: &str, auth_url: &str, opts: &LoginOpts) {
    tracing::info!(server = server_name, "Opening browser for OAuth consent");
    if record_consent_url_for_test(auth_url) {
        return;
    }
    let result = match &opts.opener {
        Some(open) => open(auth_url),
        None => webbrowser::open(auth_url).map_err(|e| e.to_string()),
    };
    if let Err(e) = result {
        // eprintln! corrupts the TUI alternate screen (in-process, fd 2). The URL was already
        // delivered through the auth-URL event; log it here only for callers that installed no hook.
        let has_hook =
            opts.on_auth_url.is_some()
                || crate::oauth_login::scoped_auth_url_hook().is_some()
                || crate::oauth_login::process_auth_url_hook().is_some();
        if has_hook {
            tracing::warn!(%e, "Failed to open browser for MCP OAuth; the authorization URL was delivered to the login UI");
        } else {
            // The query carries the OAuth state, so only the endpoint is logged.
            tracing::warn!(%e, endpoint = %link_for_log(auth_url), "Failed to open browser for MCP OAuth; no link was shown because no login UI is attached");
        }
    }
}

/// The authorization link without its query and fragment, which hold the OAuth state.
fn link_for_log(auth_url: &str) -> String {
    match url::Url::parse(auth_url) {
        Ok(mut link) => {
            link.set_query(None);
            link.set_fragment(None);
            link.to_string()
        }
        Err(_) => "<unparseable link>".to_string(),
    }
}

#[cfg(debug_assertions)]
fn record_consent_url_for_test(auth_url: &str) -> bool {
    let Ok(path) = std::env::var(CONSENT_URL_FILE_ENV) else {
        return false;
    };
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{auth_url}"))
        .unwrap_or_else(|e| panic!("{CONSENT_URL_FILE_ENV} write to {path} failed: {e}"));
    true
}

#[cfg(not(debug_assertions))]
fn record_consent_url_for_test(_auth_url: &str) -> bool {
    false
}

/// Peeks the file directly: `initialize_from_store` would clobber the freshly registered client with stored values and break the pending exchange.
async fn wait_for_disk_token(
    server_name: String,
    server_url: String,
    token_snapshot: Option<String>,
    poll_interval: std::time::Duration,
) {
    if url::Url::parse(&server_url).is_err() {
        tracing::warn!(
            server = server_name,
            url = server_url,
            "could not parse server URL for credential-store poll; falling back to callback-only auth-completion detection"
        );
        std::future::pending::<()>().await;
        return;
    }
    loop {
        tokio::time::sleep(poll_interval).await;
        let token_now = stored_access_token(&server_name, &server_url).await;
        if token_now.is_some() && token_now != token_snapshot {
            return;
        }
    }
}

/// Bounds one token exchange so a hung token endpoint cannot hold the attempt (and its page) forever.
const EXCHANGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn credential_key(server_name: &str, server_url: &str) -> String {
    match url::Url::parse(server_url) {
        Ok(url) => crate::credentials::McpCredentialStore::key(server_name, &url),
        Err(_) => format!("{server_name}:{server_url}"),
    }
}

/// The one place a login hands its link to a UI. Public so a test can play the login's part.
pub fn emit_auth_url_event(opts: &LoginOpts, event: &AuthUrlEvent) {
    let hook = opts
        .on_auth_url
        .clone()
        .or_else(crate::oauth_login::scoped_auth_url_hook)
        .or_else(crate::oauth_login::process_auth_url_hook);
    if let Some(hook) = hook {
        hook(event);
    }
}

/// One login attempt after discovery: bind, register, authorize, then wait for exactly one of a pasted
/// redirect, the loopback callback, a token another process wrote, or the deadline.
async fn run_login_attempt_in(
    server_name: &str,
    server_url: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    byo_config: Option<&McpOAuthConfig>,
    opts: &LoginOpts,
    attempt: &crate::oauth_login::AttemptGuard,
) -> LoginOutcome {
    let (listener, redirect_uri) = match bind_loopback_callback(byo_config).await {
        Ok(v) => v,
        Err(e) => return LoginOutcome::SetupFailed(e),
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => return LoginOutcome::SetupFailed(format!("Failed to get loopback port: {e}")),
    };
    // Keep a handle on rmcp's pending-authorization store: rmcp deletes a state only when an
    // exchange starts, so every other ending (deadline, disk token, refusal) clears it here.
    let pending_authorizations = InMemoryStateStore::new();
    auth_manager
        .lock()
        .await
        .set_state_store(pending_authorizations.clone());
    let auth_url = match attempt
        .within(build_authorization_url(
            server_name,
            auth_manager,
            byo_config,
            &redirect_uri,
        ))
        .await
    {
        Ok(Ok(url)) => url,
        Ok(Err(e)) => return LoginOutcome::SetupFailed(e),
        Err(stop) => return stop.outcome(),
    };
    let Some(state) = auth_url_state(&auth_url) else {
        return LoginOutcome::SetupFailed("The authorization URL carried no state".to_string());
    };
    let token_before = stored_access_token(server_name, server_url).await;

    let (slot, mut pending, mut delivery_rx) = crate::oauth_login::register_for(attempt, &state);
    let _server = start_oauth_callback_server(listener, Arc::clone(&slot));

    let deadline = attempt.deadline();
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    // Surface the URL first: the open below may fail, block, or be pointless (headless host).
    emit_auth_url_event(
        opts,
        &AuthUrlEvent {
            server: server_name.to_string(),
            auth_url: auth_url.clone(),
            port,
            expires_in: remaining,
            deadline: std::time::SystemTime::now() + remaining,
        },
    );
    open_consent_browser(server_name, &auth_url, opts);

    // Tokens this attempt's exchange saves land only while this gate is open; the deadline closes it.
    let commit_gate = crate::credentials::CommitGate::new(server_name);
    let poll_store = wait_for_disk_token(
        server_name.to_string(),
        server_url.to_string(),
        token_before.clone(),
        opts.poll_interval,
    );

    let outcome = decide_login(
        server_name,
        server_url,
        auth_manager,
        &slot,
        &mut delivery_rx,
        poll_store,
        deadline,
        &commit_gate,
    )
    .await;
    let _ = pending_authorizations.delete(&state).await;
    pending.set_ending(match &outcome {
        LoginOutcome::Expired => crate::oauth_login::Closing::Expired,
        LoginOutcome::Cancelled => crate::oauth_login::Closing::Stopped,
        LoginOutcome::ExchangeFailed(_) => crate::oauth_login::Closing::Failed,
        LoginOutcome::Denied(_) => crate::oauth_login::Closing::Denied,
        LoginOutcome::Success { .. } | LoginOutcome::SetupFailed(_) => {
            crate::oauth_login::Closing::Done
        }
    });
    outcome
}

/// One attempt with its own registration, for tests that drive the attempt directly.
#[cfg(test)]
async fn run_login_attempt(
    server_name: &str,
    server_url: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    byo_config: Option<&McpOAuthConfig>,
    opts: &LoginOpts,
) -> LoginOutcome {
    let attempt = crate::oauth_login::begin_attempt(server_name, opts.timeout);
    run_login_attempt_in(
        server_name,
        server_url,
        auth_manager,
        byo_config,
        opts,
        &attempt,
    )
    .await
}

/// Waits for the first of a delivery, a disk token or the deadline. Every decision goes through the
/// attempt's latch: the disk poll and the deadline can only decide while it is still open, so a
/// delivery that already claimed it always gets its exchange (or its expiry) and its reply.
async fn decide_login(
    server_name: &str,
    server_url: &str,
    auth_manager: &Arc<Mutex<AuthorizationManager>>,
    slot: &crate::oauth_login::LoginSlot,
    delivery_rx: &mut oneshot::Receiver<crate::oauth_login::Delivery>,
    poll_store: impl std::future::Future<Output = ()>,
    deadline: tokio::time::Instant,
    commit_gate: &Arc<crate::credentials::CommitGate>,
) -> LoginOutcome {
    use crate::oauth_login::{Delivery, DeliveryMsg};

    enum Wake {
        Delivery(Result<Delivery, oneshot::error::RecvError>),
        Disk,
        Deadline,
        Cancelled,
    }
    tokio::pin!(poll_store);
    let wake = tokio::select! {
        delivery = &mut *delivery_rx => Wake::Delivery(delivery),
        _ = &mut poll_store => Wake::Disk,
        _ = tokio::time::sleep_until(deadline) => Wake::Deadline,
        () = slot.cancelled() => Wake::Cancelled,
    };
    let delivery = match wake {
        Wake::Delivery(delivery) => delivery,
        Wake::Disk if slot.close() => {
            tracing::info!(
                server = server_name,
                "Fresh tokens detected on disk from another auth flow; skipping callback wait"
            );
            return LoginOutcome::Success {
                key: credential_key(server_name, server_url),
            };
        }
        Wake::Deadline if slot.close_as(crate::oauth_login::Closing::Expired) => {
            tracing::warn!(
                server = server_name,
                "OAuth consent timed out (browser flow abandoned?)"
            );
            return LoginOutcome::Expired;
        }
        Wake::Cancelled if slot.close_as(crate::oauth_login::Closing::Stopped) => {
            tracing::info!(server = server_name, "OAuth login cancelled");
            return LoginOutcome::Cancelled;
        }
        // A delivery already holds the latch: it decides, bounded by the deadline below.
        Wake::Disk | Wake::Deadline | Wake::Cancelled => delivery_rx.await,
    };
    let Ok(Delivery { msg, reply }) = delivery else {
        return LoginOutcome::ExchangeFailed("The login attempt was cancelled".to_string());
    };
    let callback = match msg {
        DeliveryMsg::Denied(message) => {
            let _ = reply.send(Err(SubmitError::Denied(message.clone())));
            return LoginOutcome::Denied(message);
        }
        DeliveryMsg::Code(callback) => callback,
    };

    if tokio::time::Instant::now() >= deadline {
        return expire_claimed(reply, server_name, slot);
    }
    let cap = tokio::time::Instant::now() + EXCHANGE_TIMEOUT;
    let deadline_bound = deadline <= cap;
    // Dropping the timed-out future releases the manager lock and abandons the HTTP call.
    let exchanged = tokio::time::timeout_at(
        deadline.min(cap),
        crate::credentials::LOGIN_COMMIT_GATE.scope(Arc::clone(commit_gate), async {
            let mgr = auth_manager.lock().await;
            // Pass RFC 9207 iss when present (required if the AS advertises it).
            mgr.exchange_code_for_token_with_issuer(
                &callback.code,
                &callback.state,
                callback.issuer.as_deref(),
            )
            .await
        }),
    )
    .await;
    let failure = match exchanged {
        Ok(Ok(_)) => {
            tracing::info!(server = server_name, "MCP OAuth authentication successful");
            let _ = reply.send(Ok(()));
            return LoginOutcome::Success {
                key: credential_key(server_name, server_url),
            };
        }
        Ok(Err(e)) => format!("Token exchange failed: {e}"),
        Err(_) => {
            // The abandoned exchange may have a token save running that cannot be cancelled. It
            // renames its temp file into place only through the gate, so whoever takes the gate
            // first decides, and the outcome is exactly what is (or is never going to be) on disk.
            if !commit_gate.expire() {
                tracing::info!(
                    server = server_name,
                    "A token save committed just as the exchange timed out"
                );
                let _ = reply.send(Ok(()));
                return LoginOutcome::Success {
                    key: credential_key(server_name, server_url),
                };
            }
            if deadline_bound {
                return expire_claimed(reply, server_name, slot);
            }
            format!(
                "Token exchange timed out after {}s",
                EXCHANGE_TIMEOUT.as_secs()
            )
        }
    };
    tracing::warn!(server = server_name, "MCP OAuth token exchange failed");
    let _ = reply.send(Err(SubmitError::ExchangeFailed(failure.clone())));
    LoginOutcome::ExchangeFailed(failure)
}

/// The deadline passed while a claimed code was (or was about to be) exchanged: the claimant is told,
/// and the attempt ends as expired, never as a success.
fn expire_claimed(
    reply: oneshot::Sender<Result<(), SubmitError>>,
    server_name: &str,
    slot: &crate::oauth_login::LoginSlot,
) -> LoginOutcome {
    // The latch stays claimed otherwise, and a late input would hear "being checked".
    slot.settle(crate::oauth_login::Closing::Expired);
    tracing::warn!(
        server = server_name,
        "OAuth login expired during the token exchange"
    );
    let _ = reply.send(Err(SubmitError::ExchangeFailed(
        "the login expired before the token exchange finished".to_string(),
    )));
    LoginOutcome::Expired
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthCallbackPayload {
    pub(crate) code: String,
    pub(crate) state: String,
    /// RFC 9207 `iss` (optional; required when the AS advertises support).
    pub(crate) issuer: Option<String>,
}

pub(crate) fn parse_oauth_callback_params(
    params: &HashMap<String, String>,
) -> Result<OAuthCallbackPayload, String> {
    if let Some(error) = params.get("error") {
        let desc = params
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| "Unknown error".to_string());
        return Err(format!("OAuth error: {error} - {desc}"));
    }
    let code = params
        .get("code")
        .filter(|s| !s.is_empty())
        .cloned()
        .ok_or_else(|| "Missing authorization code".to_string())?;
    let state = params
        .get("state")
        .filter(|s| !s.is_empty())
        .cloned()
        .ok_or_else(|| "Missing state parameter".to_string())?;
    let issuer = params.get("iss").cloned();
    Ok(OAuthCallbackPayload {
        code,
        state,
        issuer,
    })
}

/// Dropping this stops the listener gracefully: new connections are refused at once, a response that
/// is already being written is allowed to finish (bounded by [CALLBACK_SERVER_LINGER]).
pub(crate) struct CallbackServer {
    stop: watch::Sender<bool>,
}

impl Drop for CallbackServer {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

const CALLBACK_SERVER_LINGER: std::time::Duration = std::time::Duration::from_secs(5);

fn callback_page(title: &str, heading: &str, msg: &str, close_script: bool) -> String {
    let msg = html_escape(msg);
    let script = if close_script {
        "<script>window.close();</script>"
    } else {
        ""
    };
    format!(
        r#"<!DOCTYPE html><html><head><title>{title}</title></head>
<body style="font-family: sans-serif; text-align: center; padding: 50px;">
<h1>{heading}</h1>
<p>{msg}</p>
{script}</body></html>"#
    )
}

/// The page is rendered only after the exchange has finished, so it reports the real result.
fn callback_response(
    result: Result<(), SubmitError>,
) -> (axum::http::StatusCode, axum::response::Html<String>) {
    use axum::http::StatusCode;
    let (status, html) = match result {
        Ok(()) => (
            StatusCode::OK,
            callback_page(
                "Authorization Complete",
                "Authorization Complete",
                "You can close this window and return to the terminal.",
                true,
            ),
        ),
        Err(SubmitError::AlreadyCompleted) => (
            StatusCode::CONFLICT,
            callback_page(
                "Already Handled",
                "Already Handled",
                "This login attempt has already finished. Return to the terminal.",
                false,
            ),
        ),
        Err(SubmitError::InProgress) => (
            StatusCode::CONFLICT,
            callback_page(
                "Still Checking",
                "Still Checking",
                "This sign-in is being checked. Return to the terminal.",
                false,
            ),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            callback_page(
                "Authorization Failed",
                "Authorization Failed",
                &format!("{e}. You can close this window and return to the terminal."),
                false,
            ),
        ),
    };
    (status, axum::response::Html(html))
}

/// Serves `/callback` for one attempt. Every request goes through the attempt's [LoginSlot]:
/// the first valid one wins, later or invalid ones get a failure page and never start a second exchange.
fn start_oauth_callback_server(
    listener: tokio::net::TcpListener,
    slot: Arc<crate::oauth_login::LoginSlot>,
) -> CallbackServer {
    use axum::{Router, extract::Query, routing::get};

    let handler = move |Query(params): Query<HashMap<String, String>>| {
        let slot = Arc::clone(&slot);
        async move { callback_response(slot.deliver(&params).await) }
    };
    let app = Router::new().route("/callback", get(handler.clone()).post(handler));

    let (stop, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut graceful = stop_rx.clone();
        let mut deadline = stop_rx;
        let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = graceful.wait_for(|stopped| *stopped).await;
        });
        tokio::select! {
            _ = serve => {}
            _ = async {
                let _ = deadline.wait_for(|stopped| *stopped).await;
                tokio::time::sleep(CALLBACK_SERVER_LINGER).await;
            } => {}
        }
    });
    CallbackServer { stop }
}

#[cfg(test)]
#[path = "oauth_login_tests.rs"]
mod login_race_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmcp::transport::auth::{
        AuthorizationManager, AuthorizationMetadata, OAuthClientConfig,
    };

    const TEST_ISSUER: &str = "https://auth.example.com";

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn callback_parses_code_state_and_rfc9207_iss() {
        let p = params(&[
            ("code", "auth-code"),
            ("state", "csrf"),
            ("iss", TEST_ISSUER),
        ]);
        let got = parse_oauth_callback_params(&p).unwrap();
        assert_eq!(got.code, "auth-code");
        assert_eq!(got.state, "csrf");
        assert_eq!(got.issuer.as_deref(), Some(TEST_ISSUER));
    }

    #[test]
    fn callback_issuer_optional_for_legacy_servers() {
        let p = params(&[("code", "c"), ("state", "s")]);
        let got = parse_oauth_callback_params(&p).unwrap();
        assert!(got.issuer.is_none());
    }

    #[test]
    fn callback_requires_code_and_state() {
        assert!(parse_oauth_callback_params(&params(&[("state", "s")])).is_err());
        assert!(parse_oauth_callback_params(&params(&[("code", "c")])).is_err());
    }

    #[test]
    fn callback_surfaces_oauth_error() {
        let p = params(&[
            ("error", "access_denied"),
            ("error_description", "user said no"),
        ]);
        let err = parse_oauth_callback_params(&p).unwrap_err();
        assert!(err.contains("access_denied"));
        assert!(err.contains("user said no"));
    }

    fn require_iss_metadata(token_endpoint: String) -> AuthorizationMetadata {
        // non_exhaustive: build via Default.
        let mut meta = AuthorizationMetadata::default();
        meta.authorization_endpoint = "https://auth.example.com/authorize".to_string();
        meta.token_endpoint = token_endpoint;
        meta.issuer = Some(TEST_ISSUER.to_string());
        meta.additional_fields.insert(
            "authorization_response_iss_parameter_supported".to_string(),
            serde_json::json!(true),
        );
        meta
    }

    async fn manager_ready_for_exchange(token_endpoint: String) -> (AuthorizationManager, String) {
        let mut mgr = crate::oauth_http::new_authorization_manager("http://localhost/mcp")
            .await
            .unwrap();
        mgr.set_metadata(require_iss_metadata(token_endpoint));
        mgr.configure_client(
            OAuthClientConfig::new("grok-test-client", "http://127.0.0.1:0/callback")
                .with_application_type("native"),
        )
        .unwrap();
        let auth_url = mgr.get_authorization_url(&[]).await.unwrap();
        let state = url::Url::parse(&auth_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .expect("auth URL must include state")
            .1
            .into_owned();
        (mgr, state)
    }

    async fn start_mock_token_endpoint() -> String {
        use axum::{Router, body::Body, http::Response, routing::post};
        let app = Router::new().route(
            "/token",
            post(|| async {
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"access_token":"at-ok","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-ok"}"#,
                    ))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/token")
    }

    #[tokio::test]
    async fn after_fix_passes_iss_and_token_exchange_succeeds() {
        let token_ep = start_mock_token_endpoint().await;
        let (mgr, state) = manager_ready_for_exchange(token_ep).await;

        let callback = parse_oauth_callback_params(&params(&[
            ("code", "auth-code"),
            ("state", &state),
            ("iss", TEST_ISSUER),
        ]))
        .unwrap();

        let token = mgr
            .exchange_code_for_token_with_issuer(
                &callback.code,
                &callback.state,
                callback.issuer.as_deref(),
            )
            .await
            .expect("with_issuer must succeed when callback iss matches AS");

        use oauth2::TokenResponse as _;
        assert_eq!(token.access_token().secret(), "at-ok");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn browser_flow_discovers_metadata_on_demand() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::response::IntoResponse as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let discovery_hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = Arc::clone(&discovery_hits);
        let poison_prm = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handler_poison = Arc::clone(&poison_prm);
        let metadata = serde_json::json!({
            "issuer": format!("http://{addr}"),
            "authorization_endpoint": format!("http://{addr}/authorize"),
            "token_endpoint": format!("http://{addr}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        });
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let hits = Arc::clone(&handler_hits);
            let poisoned = Arc::clone(&handler_poison);
            let metadata = metadata.clone();
            async move {
                let path = req.uri().path().to_string();
                if poisoned.load(Ordering::SeqCst) && path.contains("oauth-protected-resource") {
                    return axum::Json(serde_json::json!({
                        "resource": "https://mismatch.example/",
                    }))
                    .into_response();
                }
                if path.contains("oauth-authorization-server") {
                    hits.fetch_add(1, Ordering::SeqCst);
                    return axum::Json(metadata).into_response();
                }
                axum::http::StatusCode::NOT_FOUND.into_response()
            }
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}/mcp");
        let mgr = Arc::new(Mutex::new(
            crate::oauth_http::new_authorization_manager(server_url.as_str())
                .await
                .unwrap(),
        ));

        let err = run_browser_auth_flow(
            "fake",
            &server_url,
            &mgr,
            None,
            None,
            true,
            &crate::oauth_login::begin_attempt("fake", BROWSER_AUTH_TIMEOUT),
        )
        .await
        .expect_err("no registration endpoint: flow must fail before the browser");
        let err = crate::oauth_login::copy::outcome_line(&err);
        assert_eq!(
            discovery_hits.load(Ordering::SeqCst),
            1,
            "browser flow must discover metadata on demand, exactly once: {err}"
        );
        assert!(
            err.contains("Dynamic client registration"),
            "must fail at registration, past discovery: {err}"
        );

        poison_prm.store(true, Ordering::SeqCst);
        let err = run_browser_auth_flow(
            "fake",
            &server_url,
            &mgr,
            None,
            None,
            true,
            &crate::oauth_login::begin_attempt("fake", BROWSER_AUTH_TIMEOUT),
        )
        .await
        .expect_err("registration still fails");
        let err = crate::oauth_login::copy::outcome_line(&err);
        assert!(
            err.contains("Dynamic client registration"),
            "a discovery failure must degrade to existing metadata, not abort: {err}"
        );
    }

    #[tokio::test]
    async fn callback_http_server_forwards_iss_query_param() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (slot, _pending, rx) = crate::oauth_login::register("s1");
        let _server = start_oauth_callback_server(listener, slot);

        let url = format!(
            "http://{addr}/callback?code=c1&state=s1&iss={}",
            urlencoding_encode(TEST_ISSUER)
        );
        let page = tokio::spawn(async move { reqwest::get(&url).await.unwrap() });

        let delivery = rx.await.unwrap();
        let crate::oauth_login::DeliveryMsg::Code(payload) = delivery.msg else {
            panic!("expected an authorization code delivery");
        };
        assert_eq!(payload.code, "c1");
        assert_eq!(payload.state, "s1");
        assert_eq!(payload.issuer.as_deref(), Some(TEST_ISSUER));
        delivery.reply.send(Ok(())).unwrap();

        let resp = page.await.unwrap();
        assert!(resp.status().is_success());
        assert!(
            resp.text()
                .await
                .unwrap()
                .contains("Authorization Complete")
        );
    }

    fn urlencoding_encode(s: &str) -> String {
        s.replace(':', "%3A").replace('/', "%2F")
    }
}
