//! Race and cleanup tests that need the private attempt function and the manager behind it.
#![allow(
    clippy::field_reassign_with_default,
    reason = "LoginOpts starts from its production Default and each test changes the few fields it needs"
)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serial_test::serial;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::*;
use crate::oauth_login::{self, SubmitError};

#[path = "../tests/common/mod.rs"]
mod common;
use common::{Mock, TokenMode, spawn_mock};

fn code_params(code: &str, state: &str) -> HashMap<String, String> {
    HashMap::from([
        ("code".to_string(), code.to_string()),
        ("state".to_string(), state.to_string()),
    ])
}

#[tokio::test]
async fn closing_an_open_latch_refuses_later_codes() {
    let (slot, _pending, _rx) = oauth_login::register("latch-open");
    assert!(slot.close());
    assert_eq!(
        slot.deliver(&code_params("c", "latch-open")).await,
        Err(SubmitError::AlreadyCompleted)
    );
}

#[tokio::test]
async fn closing_a_claimed_latch_fails_and_the_claimant_decides() {
    let (slot, _pending, rx) = oauth_login::register("latch-claimed");
    let claimant = {
        let slot = Arc::clone(&slot);
        tokio::spawn(async move { slot.deliver(&code_params("c", "latch-claimed")).await })
    };
    let delivery = rx.await.expect("the claim reaches the attempt");
    assert!(
        !slot.close(),
        "a disk token or the deadline cannot take a claimed latch"
    );
    delivery.reply.send(Ok(())).unwrap();
    assert_eq!(claimant.await.unwrap(), Ok(()));
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Attempt {
    name: String,
    mock: Mock,
    mgr: Arc<Mutex<AuthorizationManager>>,
    state: String,
    port: u16,
    task: JoinHandle<LoginOutcome>,
}

async fn start_attempt(mode: TokenMode, timeout: Duration) -> Attempt {
    crate::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, mode).await;
    let name = format!("race-srv-{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let url = format!("{}/mcp", mock.base);
    let mgr = ready_login_manager(&name, &url)
        .await
        .unwrap_or_else(|o| panic!("manager not ready: {o:?}"));
    let (tx, mut rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let mut opts = LoginOpts::default();
    opts.timeout = timeout;
    opts.poll_interval = Duration::from_millis(50);
    opts.opener = Some(Arc::new(|_| Ok(())));
    opts.on_auth_url = Some(Arc::new(move |ev| {
        let _ = tx.send(ev.clone());
    }));
    let task = {
        let (name, url, mgr) = (name.clone(), url.clone(), Arc::clone(&mgr));
        tokio::spawn(async move { run_login_attempt(&name, &url, &mgr, None, &opts).await })
    };
    let ev = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("auth-url event within 15s")
        .expect("the attempt reached the event");
    let state = auth_url_state(&ev.auth_url).expect("state in the authorize URL");
    Attempt {
        name,
        mock,
        mgr,
        state,
        port: ev.port,
        task,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_deadline_cancels_a_hung_exchange_and_frees_the_manager_lock() {
    let mut a = start_attempt(TokenMode::Gated, Duration::from_millis(600)).await;
    let redirect = format!(
        "http://127.0.0.1:{}/callback?code=c&state={}",
        a.port, a.state
    );
    let paste = {
        let state = a.state.clone();
        tokio::spawn(async move { submit_redirect(&state, &redirect).await })
    };
    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut a.task)
        .await
        .expect("the deadline bounds the exchange")
        .expect("no panic");
    assert_eq!(outcome, LoginOutcome::Expired);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), a.mgr.lock())
            .await
            .is_ok(),
        "the cancelled exchange must release the manager lock"
    );
    assert!(matches!(
        paste.await.unwrap(),
        Err(SubmitError::ExchangeFailed(_))
    ));
    assert_eq!(a.mock.token_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_expired_attempt_forgets_its_pending_authorization() {
    let mut a = start_attempt(TokenMode::Accept, Duration::from_millis(300)).await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut a.task)
        .await
        .expect("the attempt expires")
        .expect("no panic");
    assert_eq!(outcome, LoginOutcome::Expired);
    let late = a
        .mgr
        .lock()
        .await
        .exchange_code_for_token_with_issuer("late-code", &a.state, None)
        .await;
    assert!(
        late.is_err(),
        "the abandoned state must not be exchangeable"
    );
    assert_eq!(
        a.mock.token_calls(),
        0,
        "and must never reach the token endpoint"
    );
}

// ---------------------------------------------------------------- stopping, forcing and the lock

fn redirect_for(port: u16, code: &str, state: &str) -> String {
    format!("http://127.0.0.1:{port}/callback?code={code}&state={state}")
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn byo_on(port: u16) -> McpOAuthConfig {
    McpOAuthConfig {
        client_id: Some("byo-client".to_string()),
        client_secret: None,
        scopes: None,
        callback_port: Some(port),
    }
}

/// Routes the auth-url event and the browser open of attempts that carry no options of their own
/// (the TUI path) to a channel and a file, and undoes both on drop.
struct TuiPathEnv {
    consent_file: std::path::PathBuf,
}

impl TuiPathEnv {
    fn install() -> (Self, mpsc::UnboundedReceiver<AuthUrlEvent>) {
        crate::isolate_grok_home_for_tests();
        let (tx, rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
        oauth_login::set_auth_url_hook(Some(Arc::new(move |ev| {
            let _ = tx.send(ev.clone());
        })));
        let consent_file = std::env::temp_dir().join(format!(
            "mcp-consent-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        // SAFETY: these tests are #[serial]; no other thread reads the environment meanwhile.
        unsafe { std::env::set_var(CONSENT_URL_FILE_ENV, &consent_file) };
        (Self { consent_file }, rx)
    }
}

impl Drop for TuiPathEnv {
    fn drop(&mut self) {
        oauth_login::set_auth_url_hook(None);
        // SAFETY: as in install.
        unsafe { std::env::remove_var(CONSENT_URL_FILE_ENV) };
        let _ = std::fs::remove_file(&self.consent_file);
    }
}

async fn next_event(
    rx: &mut mpsc::UnboundedReceiver<AuthUrlEvent>,
    wait: Duration,
) -> Option<AuthUrlEvent> {
    tokio::time::timeout(wait, rx.recv()).await.ok().flatten()
}

struct Tui {
    mock: Mock,
    name: String,
    url: String,
    mgr: Arc<Mutex<AuthorizationManager>>,
}

async fn tui_server(mode: TokenMode) -> Tui {
    let mock = spawn_mock(true, mode).await;
    let name = format!("tui-srv-{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let url = format!("{}/mcp", mock.base);
    let mgr = ready_login_manager(&name, &url)
        .await
        .unwrap_or_else(|o| panic!("manager not ready: {o:?}"));
    Tui {
        mock,
        name,
        url,
        mgr,
    }
}

impl Tui {
    fn login(&self, port: u16, force: bool) -> JoinHandle<Result<(), LoginOutcome>> {
        let (name, url, mgr) = (self.name.clone(), self.url.clone(), Arc::clone(&self.mgr));
        tokio::spawn(async move {
            authenticate_mcp_server_dedup(&name, &url, &mgr, Some(&byo_on(port)), force).await
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn cancelling_a_login_ends_it_frees_its_state_and_a_second_cancel_finds_nothing() {
    let mut a = start_attempt(TokenMode::Accept, Duration::from_secs(30)).await;
    assert!(oauth_login::cancel_login(&a.name).await);
    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut a.task)
        .await
        .expect("a cancelled attempt ends")
        .unwrap();
    assert_eq!(outcome, LoginOutcome::Cancelled);
    assert_eq!(
        oauth_login::submit_redirect(&a.state, &redirect_for(a.port, "c", &a.state)).await,
        Err(SubmitError::UnknownState),
        "a late paste into a stopped attempt is not a win"
    );
    assert_eq!(a.mock.token_calls(), 0);
    assert!(!oauth_login::cancel_login(&a.name).await);
    assert!(!oauth_login::cancel_login("no-such-server").await);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn cancelling_does_not_interrupt_a_code_that_is_already_being_exchanged() {
    let a = start_attempt(TokenMode::Gated, Duration::from_secs(30)).await;
    let paste = {
        let (state, port) = (a.state.clone(), a.port);
        tokio::spawn(async move {
            oauth_login::submit_redirect(&state, &redirect_for(port, "code-1", &state)).await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancel = {
        let name = a.name.clone();
        tokio::spawn(async move { oauth_login::cancel_login(&name).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.mock.st.gate.add_permits(1);
    assert_eq!(
        paste.await.unwrap(),
        Ok(()),
        "the claimant still gets its exchange"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), a.task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, LoginOutcome::Success { .. }),
        "{outcome:?}"
    );
    let _ = cancel.await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_forced_login_stops_the_old_one_and_reuses_its_fixed_port() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let port = free_port();

    let first = tui.login(port, false);
    let ev1 = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("the first attempt shows its link");
    assert_eq!(ev1.port, port);
    let old_state = auth_url_state(&ev1.auth_url).unwrap();

    let second = tui.login(port, true);
    let ev2 = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("the forced attempt shows its link: the old listener released the port");
    assert_eq!(ev2.port, port);
    let new_state = auth_url_state(&ev2.auth_url).unwrap();
    assert_ne!(old_state, new_state);

    let old = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the old attempt ended")
        .unwrap();
    assert_eq!(old, Err(LoginOutcome::Cancelled));
    assert_eq!(
        oauth_login::submit_redirect(&old_state, &redirect_for(port, "c", &old_state)).await,
        Err(SubmitError::UnknownState)
    );

    oauth_login::submit_redirect(&new_state, &redirect_for(port, "c2", &new_state))
        .await
        .expect("the forced attempt completes");
    assert_eq!(second.await.unwrap(), Ok(()));
    assert_eq!(tui.mock.token_calls(), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_forced_login_still_waits_for_the_cross_process_lock() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let lock_path = auth_lock_path(&tui.name).expect("a lock path");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    {
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    }

    let forced = tui.login(free_port(), true);
    assert!(
        next_event(&mut events, Duration::from_millis(1200))
            .await
            .is_none(),
        "no second login starts while another process holds the lock"
    );
    drop(held);
    let ev = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("the forced login starts once the lock is free");
    assert!(oauth_login::cancel_login(&tui.name).await);
    let _ = ev;
    let _ = forced.await;
}

/// A login that is still waiting for the cross-process lock has no registered attempt, so a forced
/// login cannot stop it by cancelling. It must still lose to the forced one when the lock frees.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_login_waiting_for_the_lock_gives_way_to_a_forced_login_started_after_it() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let lock_path = auth_lock_path(&tui.name).expect("a lock path");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    {
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    }

    let (port_a, port_b) = (free_port(), free_port());
    let first = tui.login(port_a, false);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let forced = tui.login(port_b, true);
    tokio::time::sleep(Duration::from_millis(600)).await;
    drop(held);

    let ev = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("a login starts once the lock is free");
    assert_eq!(ev.port, port_b, "the forced login is the one that runs");
    let first_result = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the older waiting login ended while the forced one is still open")
        .unwrap();
    assert_eq!(first_result, Err(LoginOutcome::Cancelled));
    assert!(
        next_event(&mut events, Duration::from_millis(500))
            .await
            .is_none(),
        "the older login never reached its browser step"
    );
    assert!(oauth_login::cancel_login(&tui.name).await);
    let _ = forced.await;
}

/// Clears the process-wide wait hook when a test ends, passing or not.
struct WaitHookReset;

impl Drop for WaitHookReset {
    fn drop(&mut self) {
        oauth_login::set_wait_hook(None);
    }
}

/// Returns once the server's login epoch has reached at least min: a forced login has bumped it.
async fn wait_for_epoch(server: &str, min: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while oauth_login::login_epoch(server) < min {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the forced login started");
}

/// Two forced logins in one process: the second one's bump lands before the first has read the
/// epoch it was started under. The first must still be the superseded one.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_first_of_two_forced_logins_is_superseded_even_when_the_second_bumps_before_it_reads() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let lock_path = auth_lock_path(&tui.name).expect("a lock path");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    {
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    }

    let (waits_tx, mut waits) = mpsc::unbounded_channel::<String>();
    oauth_login::set_wait_hook(Some(Arc::new(move |server| {
        let _ = waits_tx.send(server.to_string());
    })));
    let _hook = WaitHookReset;

    let (port_a, port_b) = (free_port(), free_port());
    // Both forced logins bump the epoch and then queue for the in-flight table. Each bump is the
    // signal that its login has started; nothing here waits on the clock.
    let before = oauth_login::login_epoch(&tui.name);
    let in_flight = IN_FLIGHT_AUTH.lock().await;
    let first = tui.login(port_a, true);
    wait_for_epoch(&tui.name, before + 1).await;
    let second = tui.login(port_b, true);
    wait_for_epoch(&tui.name, before + 2).await;
    drop(in_flight);
    // The first is already superseded and leaves quietly; the second tells the wait hook once it is
    // queued behind the held lock, and only then does the lock free.
    let waiting = tokio::time::timeout(Duration::from_secs(10), waits.recv())
        .await
        .expect("the second forced login reaches the lock wait");
    assert_eq!(waiting.as_deref(), Some(tui.name.as_str()));
    drop(held);

    let ev = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("a login starts once the lock is free");
    assert_eq!(
        ev.port, port_b,
        "the second forced login is the one that runs"
    );
    let first_result = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the first forced login ended while the second is still open")
        .unwrap();
    assert_eq!(first_result, Err(LoginOutcome::Cancelled));
    assert!(
        next_event(&mut events, Duration::from_millis(500))
            .await
            .is_none(),
        "the first forced login never reached its browser step"
    );
    assert!(oauth_login::cancel_login(&tui.name).await);
    let _ = second.await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_forced_login_does_not_refresh_again_after_the_caller_already_tried() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let creds: crate::rmcp::transport::auth::StoredCredentials = serde_json::from_str(
        r#"{"client_id":"c","token_response":{"access_token":"old","token_type":"bearer","refresh_token":"rt-1"}}"#,
    )
    .unwrap();
    crate::credentials::McpCredentialStore::load_default()
        .unwrap_or_default()
        .insert_and_save(&tui.name, &url::Url::parse(&tui.url).unwrap(), creds)
        .unwrap();

    let forced = tui.login(free_port(), true);
    let ev = next_event(&mut events, Duration::from_secs(10)).await;
    assert!(
        ev.is_some(),
        "a forced login goes straight to the browser step"
    );
    assert_eq!(tui.mock.token_calls(), 0, "no second refresh was attempted");
    assert!(oauth_login::cancel_login(&tui.name).await);
    let _ = forced.await;
}

#[cfg(unix)]
#[test]
fn the_lock_lives_beside_the_credentials_and_is_skipped_when_there_is_no_home() {
    crate::isolate_grok_home_for_tests();
    let home = xai_grok_config::user_grok_home().expect("an isolated home");
    assert_eq!(
        auth_lock_path("my srv/1"),
        Some(home.join("mcp_auth_my_srv_1.lock"))
    );
    assert_eq!(auth_lock_path_in(None, "x"), None);
    assert_eq!(
        auth_lock_path_in(Some(std::path::PathBuf::from("/h")), "a b"),
        Some(std::path::PathBuf::from("/h/mcp_auth_a_b.lock"))
    );
}

#[test]
fn a_finished_attempt_reaches_callers_as_its_outcome_never_as_wording() {
    assert_eq!(
        login_result(LoginOutcome::Success { key: "k".into() }),
        Ok(())
    );
    for outcome in [
        LoginOutcome::Expired,
        LoginOutcome::Denied("x".into()),
        LoginOutcome::ExchangeFailed("x".into()),
        LoginOutcome::Cancelled,
        LoginOutcome::SetupFailed("no dns".into()),
    ] {
        assert_eq!(login_result(outcome.clone()), Err(outcome));
    }
}

#[tokio::test]
async fn a_hit_on_a_slot_closed_by_the_deadline_is_expired_and_by_a_stop_is_unknown() {
    let (slot, _pending, _rx) = oauth_login::register("closed-by-deadline");
    assert!(slot.close_as(oauth_login::Closing::Expired));
    assert_eq!(
        slot.deliver(&code_params("c", "closed-by-deadline")).await,
        Err(SubmitError::Expired)
    );
    let (slot, _pending, _rx) = oauth_login::register("closed-by-stop");
    assert!(slot.close_as(oauth_login::Closing::Stopped));
    assert_eq!(
        slot.deliver(&code_params("c", "closed-by-stop")).await,
        Err(SubmitError::UnknownState)
    );
    let (slot, _pending, _rx) = oauth_login::register("closed-by-disk");
    assert!(slot.close_as(oauth_login::Closing::Done));
    assert_eq!(
        slot.deliver(&code_params("c", "closed-by-disk")).await,
        Err(SubmitError::AlreadyCompleted)
    );
}

// ---------------------------------------------------------------- tokens that land after the deadline, old tombstones

struct SaveDelay;

impl SaveDelay {
    fn hold(server: &str, delay: Duration) -> Self {
        *crate::credentials::SAVE_DELAY.lock().unwrap() = Some((server.to_string(), delay));
        Self
    }
}

impl Drop for SaveDelay {
    fn drop(&mut self) {
        *crate::credentials::SAVE_DELAY.lock().unwrap() = None;
    }
}

#[cfg(unix)]
fn tmp_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect()
        })
        .unwrap_or_default()
}

fn gate_creds() -> crate::rmcp::transport::auth::StoredCredentials {
    serde_json::from_str(
        r#"{"client_id":"c","token_response":{"access_token":"tok-gate","token_type":"bearer","refresh_token":"rt-gate"}}"#,
    )
    .unwrap()
}

fn gate_url() -> url::Url {
    url::Url::parse("http://127.0.0.1:1/mcp").unwrap()
}

fn gate_stored(name: &str) -> bool {
    crate::credentials::McpCredentialStore::load_default()
        .unwrap_or_default()
        .get(name, &gate_url())
        .is_some_and(|c| c.token_response.is_some())
}

#[cfg(unix)]
#[test]
#[serial]
fn a_save_after_the_gate_expired_lands_nothing_and_leaves_no_temp_file() {
    crate::isolate_grok_home_for_tests();
    let home = xai_grok_config::user_grok_home().unwrap();
    let gate = crate::credentials::CommitGate::new("gate-a");
    assert!(gate.expire(), "nothing had committed");
    let mut store = crate::credentials::McpCredentialStore::default();
    let saved = store.insert_and_save_gated("gate-a", &gate_url(), gate_creds(), Some(&gate));
    assert!(saved.is_err(), "an expired attempt cannot save");
    assert!(!gate_stored("gate-a"));
    assert!(tmp_files(&home).is_empty(), "{:?}", tmp_files(&home));
}

#[cfg(unix)]
#[test]
#[serial]
fn a_save_that_committed_first_makes_the_deadline_lose() {
    crate::isolate_grok_home_for_tests();
    let gate = crate::credentials::CommitGate::new("gate-b");
    let mut store = crate::credentials::McpCredentialStore::default();
    store
        .insert_and_save_gated("gate-b", &gate_url(), gate_creds(), Some(&gate))
        .expect("an open gate lets the save land");
    assert!(!gate.expire(), "the tokens are already on disk");
    assert!(gate_stored("gate-b"));
}

#[cfg(unix)]
#[test]
#[serial]
fn a_slow_save_and_the_deadline_race_in_both_orders() {
    crate::isolate_grok_home_for_tests();
    let home = xai_grok_config::user_grok_home().unwrap();
    let save = |name: &'static str, gate: Arc<crate::credentials::CommitGate>| {
        std::thread::spawn(move || {
            let mut store = crate::credentials::McpCredentialStore::default();
            store.insert_and_save_gated(name, &gate_url(), gate_creds(), Some(&gate))
        })
    };

    // The deadline takes the gate while the save sits on its temp file.
    let _slow = SaveDelay::hold("gate-c", Duration::from_millis(500));
    let gate = crate::credentials::CommitGate::new("gate-c");
    let writer = save("gate-c", Arc::clone(&gate));
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !tmp_files(&home).is_empty(),
        "the save is waiting on its temp file"
    );
    assert!(gate.expire(), "the deadline got there first");
    assert!(writer.join().unwrap().is_err());
    assert!(!gate_stored("gate-c"));
    assert!(tmp_files(&home).is_empty(), "{:?}", tmp_files(&home));
    drop(_slow);

    // The save takes the gate first; the deadline then finds it committed.
    let _quick = SaveDelay::hold("gate-d", Duration::from_millis(100));
    let gate = crate::credentials::CommitGate::new("gate-d");
    let writer = save("gate-d", Arc::clone(&gate));
    std::thread::sleep(Duration::from_millis(600));
    assert!(!gate.expire(), "the save got there first");
    writer.join().unwrap().expect("the save landed");
    assert!(gate_stored("gate-d"));
    assert!(tmp_files(&home).is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_deadline_that_beats_a_slow_save_expires_and_nothing_lands() {
    let a = start_attempt(TokenMode::Accept, Duration::from_millis(900)).await;
    let url = format!("{}/mcp", a.mock.base);
    let home = xai_grok_config::user_grok_home().unwrap();
    let _slow_disk = SaveDelay::hold(&a.name, Duration::from_millis(1500));
    let paste = {
        let (state, port) = (a.state.clone(), a.port);
        tokio::spawn(async move {
            oauth_login::submit_redirect(&state, &redirect_for(port, "code-slow", &state)).await
        })
    };
    let outcome = tokio::time::timeout(Duration::from_secs(20), a.task)
        .await
        .expect("the attempt ends")
        .unwrap();
    assert_eq!(outcome, LoginOutcome::Expired);
    assert!(matches!(
        paste.await.unwrap(),
        Err(SubmitError::ExchangeFailed(_))
    ));
    // Let the abandoned save thread reach the gate and clean up after itself.
    let cleaned = async {
        while !tmp_files(&home).is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), cleaned)
        .await
        .expect("the temp file is removed");
    assert!(
        stored_access_token(&a.name, &url).await.is_none(),
        "Expired means nothing was written"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_save_that_beats_the_deadline_succeeds_and_lands() {
    let a = start_attempt(TokenMode::Accept, Duration::from_secs(5)).await;
    let url = format!("{}/mcp", a.mock.base);
    let _slow_disk = SaveDelay::hold(&a.name, Duration::from_millis(400));
    let (state, port) = (a.state.clone(), a.port);
    let pasted = oauth_login::submit_redirect(&state, &redirect_for(port, "code-ok", &state)).await;
    let outcome = tokio::time::timeout(Duration::from_secs(20), a.task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, LoginOutcome::Success { .. }),
        "{outcome:?}"
    );
    assert_eq!(pasted, Ok(()));
    assert!(stored_access_token(&a.name, &url).await.is_some());
}

#[tokio::test]
#[serial]
async fn an_evicted_tombstone_reads_as_an_older_attempt_but_a_recent_one_as_finished() {
    for i in 0..200 {
        let (_slot, mut pending, _rx) = oauth_login::register(&format!("evict-{i}"));
        pending.set_ending(oauth_login::Closing::Done);
    }
    let late = |i: usize| async move {
        oauth_login::submit_redirect(
            &format!("evict-{i}"),
            &redirect_for(1, "c", &format!("evict-{i}")),
        )
        .await
    };
    assert_eq!(late(0).await, Err(SubmitError::UnknownState));
    assert_eq!(late(199).await, Err(SubmitError::AlreadyCompleted));
    assert_eq!(
        oauth_login::copy::submit_error(&SubmitError::UnknownState),
        oauth_login::copy::STALE
    );
}

// ---------------------------------------------------------------- closed reasons, own save, lock

#[tokio::test]
async fn a_claimed_latch_that_the_deadline_expired_refuses_with_expired() {
    let (slot, _pending, rx) = oauth_login::register("claimed-then-expired");
    let claimant = {
        let slot = Arc::clone(&slot);
        tokio::spawn(async move {
            slot.deliver(&code_params("c", "claimed-then-expired"))
                .await
        })
    };
    let delivery = rx.await.expect("the claim reaches the attempt");
    assert_eq!(
        slot.deliver(&code_params("c2", "claimed-then-expired"))
            .await,
        Err(SubmitError::InProgress),
        "while the exchange runs, a second input is told it is being checked"
    );
    slot.settle(oauth_login::Closing::Expired);
    assert_eq!(
        slot.deliver(&code_params("c3", "claimed-then-expired"))
            .await,
        Err(SubmitError::Expired),
        "once the exchange expired, a second input is told so"
    );
    delivery
        .reply
        .send(Err(SubmitError::ExchangeFailed("expired".into())))
        .unwrap();
    let _ = claimant.await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_background_refresh_save_is_not_the_logins_own_token() {
    use crate::rmcp::transport::auth::CredentialStore as _;
    let a = start_attempt(TokenMode::Gated, Duration::from_millis(1200)).await;
    let paste = {
        let (state, port) = (a.state.clone(), a.port);
        tokio::spawn(async move {
            oauth_login::submit_redirect(&state, &redirect_for(port, "code-held", &state)).await
        })
    };
    // The exchange is parked at the token endpoint. Meanwhile something else (a background
    // refresh) saves a token for the same server, without the login lock.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let url = format!("{}/mcp", a.mock.base);
    let adapter = crate::credentials::McpCredentialStoreAdapter::new(
        a.name.clone(),
        url::Url::parse(&url).unwrap(),
    );
    adapter
        .save(gate_creds())
        .await
        .expect("the refresh save lands");
    assert!(stored_access_token(&a.name, &url).await.is_some());

    let outcome = tokio::time::timeout(Duration::from_secs(10), a.task)
        .await
        .expect("the attempt ends")
        .unwrap();
    assert_eq!(
        outcome,
        LoginOutcome::Expired,
        "a token the login did not exchange is not its success"
    );
    assert!(matches!(
        paste.await.unwrap(),
        Err(SubmitError::ExchangeFailed(_))
    ));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_lock_wait_that_runs_out_is_a_busy_error_not_a_login_without_the_lock() {
    use std::os::unix::io::AsRawFd as _;
    crate::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, TokenMode::Accept).await;
    let name = format!("busy-srv-{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let url = format!("{}/mcp", mock.base);
    let lock_path = auth_lock_path(&name).expect("a home");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX) }, 0);
    *AUTH_LOCK_WAIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(700));

    let (tx, _rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let mut opts = LoginOpts::default();
    opts.timeout = Duration::from_secs(30);
    opts.opener = Some(Arc::new(|_| Ok(())));
    opts.on_auth_url = Some(Arc::new(move |ev| {
        let _ = tx.send(ev.clone());
    }));
    let mut login = {
        let (n, u) = (name.clone(), url.clone());
        tokio::spawn(async move { login_mcp_server(&n, &u, None, opts).await })
    };
    let result = tokio::time::timeout(Duration::from_secs(4), &mut login).await;
    *AUTH_LOCK_WAIT_OVERRIDE.lock().unwrap() = None;
    match result {
        Ok(outcome) => {
            let outcome = outcome.unwrap();
            assert!(
                matches!(outcome, LoginOutcome::SetupFailed(_)),
                "{outcome:?}"
            );
        }
        Err(_) => {
            let _ = oauth_login::cancel_login(&name).await;
            panic!("the login went on after its lock wait ran out");
        }
    }
    drop(holder);
}

// ---------------------------------------------------------------- typed outcomes for the screen, the process wait hook

impl Tui {}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_stopped_login_from_the_screen_reports_cancelled_as_a_typed_outcome() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let login = tui.login(free_port(), false);
    next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("the link");
    assert!(oauth_login::cancel_login(&tui.name).await);
    assert_eq!(login.await.unwrap(), Err(LoginOutcome::Cancelled));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_refusal_from_the_screen_reports_denied_as_a_typed_outcome() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let login = tui.login(free_port(), false);
    let ev = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("the link");
    let state = auth_url_state(&ev.auth_url).unwrap();
    let refusal = format!(
        "http://127.0.0.1:{}/callback?error=access_denied&state={state}",
        ev.port
    );
    assert!(matches!(
        oauth_login::submit_redirect(&state, &refusal).await,
        Err(SubmitError::Denied(_))
    ));
    assert!(matches!(login.await.unwrap(), Err(LoginOutcome::Denied(_))));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_rejected_code_from_the_screen_reports_exchange_failed_as_a_typed_outcome() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Reject).await;
    let login = tui.login(free_port(), false);
    let ev = next_event(&mut events, Duration::from_secs(10))
        .await
        .expect("the link");
    let state = auth_url_state(&ev.auth_url).unwrap();
    let _ = oauth_login::submit_redirect(&state, &redirect_for(ev.port, "bad", &state)).await;
    assert!(matches!(
        login.await.unwrap(),
        Err(LoginOutcome::ExchangeFailed(_))
    ));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_forced_login_tells_the_process_wait_hook_while_another_process_holds_the_lock() {
    let (_env, mut events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let heard = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&heard);
    oauth_login::set_wait_hook(Some(Arc::new(move |server| {
        sink.lock().unwrap().push(server.to_string());
    })));
    let lock_path = auth_lock_path(&tui.name).expect("a lock path");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    {
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    }

    let forced = tui.login(free_port(), true);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let waits = heard.lock().unwrap().clone();
    drop(held);
    let _ = next_event(&mut events, Duration::from_secs(10)).await;
    oauth_login::set_wait_hook(None);
    assert!(oauth_login::cancel_login(&tui.name).await);
    let _ = forced.await;
    assert_eq!(waits, vec![tui.name.clone()], "told once, with the server");
}

#[tokio::test]
#[serial]
async fn a_scoped_link_hook_hears_only_the_logins_run_inside_its_scope() {
    use std::sync::Mutex;
    fn event(state: &str) -> AuthUrlEvent {
        AuthUrlEvent {
            server: "docs".into(),
            auth_url: format!("https://mcp.example.com/authorize?state={state}"),
            port: 41234,
            expires_in: Duration::from_secs(600),
            deadline: std::time::SystemTime::now() + Duration::from_secs(600),
        }
    }
    fn recorder() -> (Arc<Mutex<Vec<String>>>, AuthUrlHook) {
        let heard = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&heard);
        let hook: AuthUrlHook = Arc::new(move |ev| sink.lock().unwrap().push(ev.auth_url.clone()));
        (heard, hook)
    }
    let (process, process_hook) = recorder();
    oauth_login::set_auth_url_hook(Some(process_hook));
    let (one, hook_one) = recorder();
    let (two, hook_two) = recorder();
    let opts = LoginOpts::default();
    tokio::join!(
        oauth_login::with_auth_url_hook(hook_one, async {
            tokio::task::yield_now().await;
            emit_auth_url_event(&opts, &event("one"));
        }),
        oauth_login::with_auth_url_hook(hook_two, async {
            emit_auth_url_event(&opts, &event("two"));
            tokio::task::yield_now().await;
        }),
    );
    emit_auth_url_event(&opts, &event("outside"));
    oauth_login::set_auth_url_hook(None);
    let urls = |h: &Arc<Mutex<Vec<String>>>| h.lock().unwrap().clone();
    assert_eq!(urls(&one), ["https://mcp.example.com/authorize?state=one"]);
    assert_eq!(urls(&two), ["https://mcp.example.com/authorize?state=two"]);
    assert_eq!(
        urls(&process),
        ["https://mcp.example.com/authorize?state=outside"],
        "a scoped login never reaches the process-wide hook, and a login outside every scope only does"
    );
}

/// A forced login run the way auth_trigger runs it, inside a with_auth_url_hook scope: the scoped hook gets the
/// link and the process-wide hook does not. The scope is a task-local, so a tokio::spawn anywhere between
/// the scope and the emit would lose it and send the link to the process-wide hook; this fails loudly then.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_real_forced_login_hands_its_link_to_the_scoped_hook_not_the_process_one() {
    let (_env, mut process_rx) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let (tx, mut scoped_rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let hook: AuthUrlHook = Arc::new(move |ev| {
        let _ = tx.send(ev.clone());
    });
    let (name, url, mgr, port) = (tui.name.clone(), tui.url.clone(), Arc::clone(&tui.mgr), free_port());
    let login = tokio::spawn(oauth_login::with_auth_url_hook(hook, async move {
        authenticate_mcp_server_dedup(&name, &url, &mgr, Some(&byo_on(port)), true).await
    }));
    let ev = next_event(&mut scoped_rx, Duration::from_secs(15))
        .await
        .expect("the scoped hook gets the link of the login run inside its scope");
    assert_eq!(ev.server, tui.name);
    assert_eq!(ev.port, port);
    assert!(
        next_event(&mut process_rx, Duration::from_millis(300)).await.is_none(),
        "the process-wide hook must not hear a scoped login"
    );
    assert!(oauth_login::cancel_login(&tui.name).await);
    let _ = login.await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_real_forced_login_tells_the_scoped_wait_hook_while_another_process_holds_the_lock() {
    let (_env, _events) = TuiPathEnv::install();
    let tui = tui_server(TokenMode::Accept).await;
    let process = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&process);
    oauth_login::set_wait_hook(Some(Arc::new(move |server| {
        sink.lock().unwrap().push(server.to_string());
    })));
    let lock_path = auth_lock_path(&tui.name).expect("a lock path");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    {
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    }

    let scoped = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&scoped);
    let hook: oauth_login::ProcessWaitHook = Arc::new(move |server| {
        sink.lock().unwrap().push(server.to_string());
    });
    let (name, url, mgr, port) = (tui.name.clone(), tui.url.clone(), Arc::clone(&tui.mgr), free_port());
    let forced = tokio::spawn(oauth_login::with_wait_hook(hook, async move {
        authenticate_mcp_server_dedup(&name, &url, &mgr, Some(&byo_on(port)), true).await
    }));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (in_scope, outside) = (scoped.lock().unwrap().clone(), process.lock().unwrap().clone());
    drop(held);
    oauth_login::set_wait_hook(None);
    let _ = oauth_login::cancel_login(&tui.name).await;
    let _ = forced.await;
    assert_eq!(in_scope, vec![tui.name.clone()], "the scoped hook hears the wait of the login run inside its scope");
    assert!(outside.is_empty(), "the process-wide hook does not: {outside:?}");
}
