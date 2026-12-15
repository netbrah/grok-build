//! Race and cleanup tests that need the private attempt function and the manager behind it.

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
