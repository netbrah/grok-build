//! Public-API tests for one MCP OAuth login attempt: paste, loopback callback and disk poll race
//! for a single token exchange. Everything runs against a mock authorization server on 127.0.0.1.
#![allow(
    clippy::field_reassign_with_default,
    reason = "LoginOpts starts from its production Default and each test changes the few fields it needs"
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serial_test::serial;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use xai_grok_mcp::credentials::McpCredentialStore;
use xai_grok_mcp::oauth::{
    AuthUrlEvent, LoginOpts, LoginOutcome, PasteError, SubmitError, auth_url_state, cancel_login,
    login_mcp_server, parse_pasted_redirect, set_wait_hook, submit_redirect,
};
use xai_grok_mcp::oauth_config::McpOAuthConfig;
use xai_grok_mcp::rmcp;

mod common;
use common::{Mock, TokenMode, spawn_mock};

// ---------------------------------------------------------------- pure paste parsing

const PORT: u16 = 41234;
const GOOD: &str = "http://127.0.0.1:41234/callback?code=abc-secret-code&state=xyz-state";

#[test]
fn paste_accepts_the_exact_redirect() {
    let got = parse_pasted_redirect(GOOD, PORT).expect("exact redirect parses");
    assert_eq!(got.url, GOOD);
    assert_eq!(got.state, "xyz-state");
}

#[test]
fn paste_tolerates_whitespace_quotes_brackets_and_wrapped_lines() {
    for input in [
        format!("  \n{GOOD}\n  "),
        format!("\"{GOOD}\""),
        format!("'{GOOD}'"),
        format!("<{GOOD}>"),
        "http://127.0.0.1:41234/call\nback?code=abc-secret-code&\n   state=xyz-state\n".to_string(),
        format!("{GOOD}#"),
    ] {
        let got = parse_pasted_redirect(&input, PORT)
            .unwrap_or_else(|e| panic!("input {input:?} should parse: {e}"));
        assert_eq!(got.state, "xyz-state", "input {input:?}");
        assert!(
            got.url.starts_with("http://127.0.0.1:41234/callback?"),
            "input {input:?}"
        );
        assert!(!got.url.contains(char::is_whitespace), "input {input:?}");
    }
}

#[test]
fn paste_rejects_anything_but_the_loopback_callback_on_the_expected_port() {
    assert_eq!(parse_pasted_redirect("", PORT), Err(PasteError::Empty));
    assert_eq!(
        parse_pasted_redirect(" \n\t ", PORT),
        Err(PasteError::Empty)
    );
    for bad in [
        "not a url",
        "https://127.0.0.1:41234/callback?code=c&state=s",
        "http://localhost:41234/callback?code=c&state=s",
        "http://127.0.0.1:41234/other?code=c&state=s",
        format!("http://127.0.0.1:{PORT}\u{40}evil.example/callback?code=c&state=s").as_str(),
        "http://127.0.0.1.evil.example:41234/callback?code=c&state=s",
        "ftp://127.0.0.1:41234/callback?code=c&state=s",
    ] {
        assert_eq!(
            parse_pasted_redirect(bad, PORT),
            Err(PasteError::NotCallbackUrl {
                expected_port: PORT
            }),
            "input {bad:?}"
        );
    }
    assert_eq!(
        parse_pasted_redirect("http://127.0.0.1:9/callback?code=c&state=s", PORT),
        Err(PasteError::WrongPort {
            got: 9,
            expected_port: PORT
        })
    );
}

#[test]
fn paste_reports_incomplete_urls_so_a_reader_can_keep_reading() {
    assert_eq!(
        parse_pasted_redirect("http://127.0.0.1:41234/callback", PORT),
        Err(PasteError::Incomplete("code"))
    );
    assert_eq!(
        parse_pasted_redirect("http://127.0.0.1:41234/callback?state=s", PORT),
        Err(PasteError::Incomplete("code"))
    );
    assert_eq!(
        parse_pasted_redirect("http://127.0.0.1:41234/callback?code=c", PORT),
        Err(PasteError::Incomplete("state"))
    );
}

#[test]
fn paste_maps_oauth_error_to_a_clear_message() {
    let err = parse_pasted_redirect(
        "http://127.0.0.1:41234/callback?error=access_denied&error_description=user%20said%20no&state=s",
        PORT,
    )
    .unwrap_err();
    let PasteError::OAuthError(msg) = &err else {
        panic!("expected OAuthError, got {err:?}");
    };
    assert!(msg.contains("access_denied"), "{msg}");
    assert!(msg.contains("user said no"), "{msg}");
}

#[test]
fn paste_errors_and_debug_output_never_echo_code_or_state() {
    for bad in [
        "http://127.0.0.1:9/callback?code=abc-secret-code&state=xyz-state",
        "https://127.0.0.1:41234/callback?code=abc-secret-code&state=xyz-state",
        "http://127.0.0.1:41234/callback?code=abc-secret-code",
    ] {
        let err = parse_pasted_redirect(bad, PORT).unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains("abc-secret-code"), "{shown}");
        assert!(!shown.contains("xyz-state"), "{shown}");
    }
    let ok = parse_pasted_redirect(GOOD, PORT).unwrap();
    let shown = format!("{ok:?}");
    assert!(
        !shown.contains("abc-secret-code") && !shown.contains("xyz-state"),
        "{shown}"
    );
}

// ---------------------------------------------------------------- plain-language copy

#[test]
fn paste_survives_bracketed_paste_markers_and_control_characters() {
    for input in [
        format!("\u{1b}[200~{GOOD}\u{1b}[201~"),
        format!("[200~{GOOD}[201~"),
        format!("\u{1b}[200~ {GOOD} \u{1b}[201~\r\n"),
        format!("\u{7}{GOOD}\u{0}"),
    ] {
        let got = parse_pasted_redirect(&input, PORT)
            .unwrap_or_else(|e| panic!("input {input:?} should parse: {e}"));
        assert_eq!(got.url, GOOD, "input {input:?}");
        assert_eq!(got.state, "xyz-state");
    }
}

#[test]
fn every_copy_line_is_one_plain_line() {
    use xai_grok_mcp::oauth_login::copy;
    let lines = [
        copy::STEP_1,
        copy::STEP_2,
        copy::STEP_3,
        copy::STEP_4,
        copy::NOT_A_URL,
        copy::NO_CODE,
        copy::WAITING,
        copy::DENIED,
        copy::STALE,
        copy::ALREADY_SIGNED_IN,
        copy::SIGNED_IN,
        copy::EXPIRED,
        copy::FAILED,
    ];
    for line in lines {
        assert!(!line.contains('\n'), "{line:?}");
        let lower = line.to_lowercase();
        for word in ["redirect", "callback", "oauth", "state"] {
            assert!(!lower.contains(word), "{word:?} in {line:?}");
        }
    }
    assert_eq!(
        copy::NOT_A_URL,
        "That's not quite it. Copy the whole address from the address bar."
    );
    assert_eq!(copy::NO_CODE, "Finish signing in first.");
    assert_eq!(
        copy::DENIED,
        "Sign-in was cancelled. Run the command again."
    );
    assert_eq!(
        copy::STALE,
        "This link is from an older attempt. Press r to start fresh."
    );
    assert_eq!(copy::ALREADY_SIGNED_IN, "You're already signed in ✓");
    assert_eq!(copy::EXPIRED, "That took too long. Press r to try again.");
}

#[test]
fn copy_maps_paste_errors_to_the_agreed_line() {
    use xai_grok_mcp::oauth_login::copy;
    let line = |e: &PasteError| copy::paste_error(e);
    assert_eq!(line(&PasteError::Empty), None);
    assert_eq!(
        line(&PasteError::NotCallbackUrl { expected_port: 1 }).as_deref(),
        Some(copy::NOT_A_URL)
    );
    assert_eq!(
        line(&PasteError::WrongPort {
            got: 9,
            expected_port: 1
        })
        .as_deref(),
        Some(copy::STALE)
    );
    assert_eq!(
        line(&PasteError::Incomplete("code")).as_deref(),
        Some(copy::NO_CODE)
    );
    assert_eq!(
        line(&PasteError::Incomplete("state")).as_deref(),
        Some(copy::NOT_A_URL)
    );
    assert_eq!(
        line(&PasteError::OAuthError(
            "OAuth error: access_denied - nope".into()
        ))
        .as_deref(),
        Some(copy::DENIED)
    );
}

#[test]
fn copy_maps_submit_errors_and_outcomes_to_the_agreed_line() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(copy::submit_error(&SubmitError::UnknownState), copy::STALE);
    assert_eq!(copy::submit_error(&SubmitError::StateMismatch), copy::STALE);
    assert_eq!(
        copy::submit_error(&SubmitError::AlreadyCompleted),
        copy::ALREADY_SIGNED_IN
    );
    assert_eq!(
        copy::submit_error(&SubmitError::Denied("x".into())),
        copy::DENIED
    );
    assert_eq!(
        copy::submit_error(&SubmitError::ExchangeFailed("x".into())),
        copy::FAILED
    );
    assert_eq!(
        copy::submit_error(&SubmitError::Malformed("Missing authorization code".into())),
        copy::NO_CODE
    );
    assert_eq!(
        copy::submit_error(&SubmitError::Malformed("Missing state parameter".into())),
        copy::NOT_A_URL
    );
    assert_eq!(copy::outcome_line(&LoginOutcome::Expired), copy::EXPIRED);
    assert_eq!(
        copy::outcome_line(&LoginOutcome::Denied("x".into())),
        copy::DENIED
    );
    assert_eq!(
        copy::outcome_line(&LoginOutcome::ExchangeFailed("x".into())),
        copy::FAILED
    );
    assert_eq!(
        copy::outcome_line(&LoginOutcome::Success { key: "k".into() }),
        copy::SIGNED_IN
    );
    assert!(copy::outcome_line(&LoginOutcome::SetupFailed("no".into())).contains("no"));
}

// ---------------------------------------------------------------- login harness

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Run {
    mock: Mock,
    name: String,
    url: String,
    ev: AuthUrlEvent,
    state: String,
    log: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<LoginOutcome>,
}

impl Run {
    fn redirect(&self, code: &str) -> String {
        self.redirect_with_state(code, &self.state)
    }

    fn redirect_with_state(&self, code: &str, state: &str) -> String {
        format!(
            "http://127.0.0.1:{}/callback?code={code}&state={state}",
            self.ev.port
        )
    }

    fn key(&self) -> String {
        McpCredentialStore::key(&self.name, &url::Url::parse(&self.url).unwrap())
    }

    fn stored_token(&self) -> bool {
        McpCredentialStore::load_default()
            .unwrap_or_default()
            .get(&self.name, &url::Url::parse(&self.url).unwrap())
            .is_some_and(|c| c.token_response.is_some())
    }

    async fn outcome(&mut self) -> LoginOutcome {
        tokio::time::timeout(Duration::from_secs(20), &mut self.task)
            .await
            .expect("the attempt finishes")
            .expect("the attempt does not panic")
    }

    async fn still_pending(&mut self) -> bool {
        tokio::time::timeout(Duration::from_millis(250), &mut self.task)
            .await
            .is_err()
    }
}

async fn start(mode: TokenMode, tweak: impl FnOnce(&mut LoginOpts)) -> Run {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, mode).await;
    let name = format!("login-srv-{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let url = format!("{}/mcp", mock.base);
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let (tx, mut rx) = mpsc::unbounded_channel::<AuthUrlEvent>();

    let mut opts = LoginOpts::default();
    opts.timeout = Duration::from_secs(30);
    opts.poll_interval = Duration::from_millis(50);
    let open_log = Arc::clone(&log);
    let event_log = Arc::clone(&log);
    opts.opener = Some(Arc::new(move |_url| {
        let mut l = open_log.lock().unwrap();
        let seen_event = l.iter().any(|e| e == "event");
        l.push(
            if seen_event {
                "open"
            } else {
                "open-before-event"
            }
            .into(),
        );
        Ok(())
    }));
    opts.on_auth_url = Some(Arc::new(move |ev| {
        event_log.lock().unwrap().push("event".into());
        let _ = tx.send(ev.clone());
    }));
    tweak(&mut opts);

    let (n, u) = (name.clone(), url.clone());
    let task = tokio::spawn(async move { login_mcp_server(&n, &u, None, opts).await });
    let ev = match tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("auth-url event within 15s")
    {
        Some(ev) => ev,
        None => panic!(
            "the attempt ended before the auth-url event: {:?}",
            task.await
        ),
    };
    let state = auth_url_state(&ev.auth_url).expect("authorize URL carries state");
    Run {
        mock,
        name,
        url,
        ev,
        state,
        log,
        task,
    }
}

async fn get_page(port: u16, query: &str) -> (u16, String) {
    #[allow(
        clippy::disallowed_methods,
        reason = "loopback-only test client: no TLS or proxy policy applies to 127.0.0.1"
    )]
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/callback?{query}"))
        .send()
        .await
        .expect("loopback listener answers");
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

fn seed_token(name: &str, url: &str) {
    let creds: rmcp::transport::auth::StoredCredentials = serde_json::from_str(
        r#"{"client_id":"c","token_response":{"access_token":"from-elsewhere","token_type":"bearer","refresh_token":"rt-1"}}"#,
    )
    .unwrap();
    McpCredentialStore::load_default()
        .unwrap_or_default()
        .insert_and_save(name, &url::Url::parse(url).unwrap(), creds)
        .unwrap();
}

// ---------------------------------------------------------------- the race

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn paste_wins_and_the_token_is_exchanged_exactly_once() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    submit_redirect(&run.state, &run.redirect("code-1"))
        .await
        .expect("a good paste is accepted");
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
    assert_eq!(run.mock.token_calls(), 1);
    assert!(run.stored_token(), "tokens reach the credential store");
    assert_eq!(
        *run.log.lock().unwrap(),
        ["event", "open"],
        "the URL event precedes the open"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn callback_wins_and_a_later_paste_is_already_completed() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let (status, body) = get_page(run.ev.port, &format!("code=code-2&state={}", run.state)).await;
    assert_eq!(status, 200);
    assert!(body.contains("Authorization Complete"), "{body}");
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
    assert_eq!(run.mock.token_calls(), 1);

    let late = submit_redirect(&run.state, &run.redirect("code-3")).await;
    assert_eq!(late, Err(SubmitError::AlreadyCompleted));
    assert_eq!(
        run.mock.token_calls(),
        1,
        "a late paste never starts a second exchange"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_second_input_during_the_exchange_loses_cleanly() {
    let mut run = start(TokenMode::Gated, |_| {}).await;
    let (state, first_url) = (run.state.clone(), run.redirect("code-4"));
    let first = tokio::spawn(async move { submit_redirect(&state, &first_url).await });
    for _ in 0..100 {
        if run.mock.token_calls() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        run.mock.token_calls(),
        1,
        "the first paste reached the token endpoint"
    );

    assert_eq!(
        submit_redirect(&run.state, &run.redirect("code-5")).await,
        Err(SubmitError::InProgress)
    );
    let (status, body) = get_page(run.ev.port, &format!("code=code-6&state={}", run.state)).await;
    assert!(status >= 400, "status {status}");
    assert!(!body.contains("Authorization Complete"), "{body}");

    run.mock.st.gate.add_permits(1);
    assert_eq!(first.await.unwrap(), Ok(()));
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
    assert_eq!(run.mock.token_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_token_written_by_another_process_wins_without_an_exchange() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    seed_token(&run.name, &run.url);
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
    assert_eq!(run.mock.token_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn wrong_state_and_malformed_pastes_keep_the_attempt_alive() {
    let mut run = start(TokenMode::Accept, |_| {}).await;

    assert_eq!(
        submit_redirect(
            "not-a-pending-state",
            &run.redirect_with_state("c", "not-a-pending-state")
        )
        .await,
        Err(SubmitError::UnknownState)
    );
    assert_eq!(
        submit_redirect(
            &run.state,
            &run.redirect_with_state("c", "some-other-state")
        )
        .await,
        Err(SubmitError::StateMismatch)
    );
    let no_code = format!(
        "http://127.0.0.1:{}/callback?state={}",
        run.ev.port, run.state
    );
    assert!(matches!(
        submit_redirect(&run.state, &no_code).await,
        Err(SubmitError::Malformed(_))
    ));
    let (status, body) = get_page(run.ev.port, "code=c&state=some-other-state").await;
    assert!(status >= 400, "status {status}");
    assert!(!body.contains("Authorization Complete"), "{body}");

    assert!(
        run.still_pending().await,
        "bad input must not consume the attempt"
    );
    assert_eq!(run.mock.token_calls(), 0);

    submit_redirect(&run.state, &run.redirect("code-7"))
        .await
        .expect("the real paste still works");
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_pasted_refusal_ends_the_attempt_as_denied() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let refusal = format!(
        "http://127.0.0.1:{}/callback?error=access_denied&error_description=nope&state={}",
        run.ev.port, run.state
    );
    let err = submit_redirect(&run.state, &refusal).await.unwrap_err();
    assert!(
        matches!(&err, SubmitError::Denied(m) if m.contains("access_denied")),
        "{err:?}"
    );
    let outcome = run.outcome().await;
    assert!(
        matches!(&outcome, LoginOutcome::Denied(m) if m.contains("access_denied")),
        "{outcome:?}"
    );
    assert_eq!(run.mock.token_calls(), 0);
    assert!(!run.stored_token());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_refusal_on_the_callback_shows_a_failure_page() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let (status, body) = get_page(
        run.ev.port,
        &format!(
            "error=access_denied&error_description=nope&state={}",
            run.state
        ),
    )
    .await;
    assert!(status >= 400, "status {status}");
    assert!(
        body.contains("Authorization Failed") && body.contains("access_denied"),
        "{body}"
    );
    assert!(!body.contains("Authorization Complete"), "{body}");
    assert!(matches!(run.outcome().await, LoginOutcome::Denied(_)));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_rejected_code_fails_the_paste_and_stores_nothing() {
    let mut run = start(TokenMode::Reject, |_| {}).await;
    let err = submit_redirect(&run.state, &run.redirect("bad-code"))
        .await
        .unwrap_err();
    assert!(matches!(err, SubmitError::ExchangeFailed(_)), "{err:?}");
    assert!(matches!(
        run.outcome().await,
        LoginOutcome::ExchangeFailed(_)
    ));
    assert_eq!(run.mock.token_calls(), 1);
    assert!(
        !run.stored_token(),
        "a failed exchange leaves no credentials"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_rejected_code_makes_the_callback_page_report_failure() {
    let mut run = start(TokenMode::Reject, |_| {}).await;
    let (status, body) = get_page(run.ev.port, &format!("code=bad-code&state={}", run.state)).await;
    assert!(status >= 400, "status {status}");
    assert!(body.contains("Authorization Failed"), "{body}");
    assert!(
        !body.contains("Authorization Complete"),
        "the page must not claim success: {body}"
    );
    assert!(matches!(
        run.outcome().await,
        LoginOutcome::ExchangeFailed(_)
    ));
    assert!(!run.stored_token());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_success_page_waits_for_the_exchange() {
    let mut run = start(TokenMode::Gated, |_| {}).await;
    let port = run.ev.port;
    let query = format!("code=code-8&state={}", run.state);
    let mut page = tokio::spawn(async move { get_page(port, &query).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(400), &mut page)
            .await
            .is_err(),
        "no page is rendered while the token endpoint is still working"
    );
    run.mock.st.gate.add_permits(1);
    let (status, body) = page.await.unwrap();
    assert_eq!(status, 200);
    assert!(body.contains("Authorization Complete"), "{body}");
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_unanswered_attempt_expires_once_and_then_refuses_input() {
    let mut run = start(TokenMode::Accept, |o| {
        o.timeout = Duration::from_millis(400)
    })
    .await;
    assert!(run.ev.expires_in <= Duration::from_millis(400));
    assert_eq!(run.outcome().await, LoginOutcome::Expired);
    assert_eq!(
        submit_redirect(&run.state, &run.redirect("code-9")).await,
        Err(SubmitError::Expired)
    );
    assert_eq!(run.mock.token_calls(), 0);
    assert!(!run.stored_token());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_failed_browser_open_does_not_stop_the_flow() {
    let mut run = start(TokenMode::Accept, |o| {
        o.opener = Some(Arc::new(|_| Err("no display".to_string())));
    })
    .await;
    assert!(
        run.log.lock().unwrap().contains(&"event".to_string()),
        "the URL was surfaced anyway"
    );
    submit_redirect(&run.state, &run.redirect("code-10"))
        .await
        .unwrap();
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_event_carries_url_port_and_deadline_and_hides_state_from_debug() {
    let run = start(TokenMode::Accept, |_| {}).await;
    let ev = run.ev.clone();
    assert_eq!(ev.server, run.name);
    assert!(ev.port != 0);
    assert!(ev.auth_url.contains("code_challenge="), "{}", ev.auth_url);
    assert!(
        ev.auth_url.contains(&format!("127.0.0.1%3A{}", ev.port)),
        "redirect_uri names the loopback port: {}",
        ev.auth_url
    );
    assert!(ev.expires_in > Duration::ZERO && ev.expires_in <= Duration::from_secs(30));
    let shown = format!("{ev:?}");
    assert!(
        !shown.contains(&run.state) && !shown.contains("code_challenge"),
        "{shown}"
    );
    run.task.abort();
}

// ---------------------------------------------------------------- fail closed

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn discovery_failure_is_reported_never_resolved_to_no_oauth() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(false, TokenMode::Accept).await;
    let opened = Arc::new(AtomicUsize::new(0));
    let mut opts = LoginOpts::default();
    opts.timeout = Duration::from_secs(5);
    let seen = Arc::clone(&opened);
    opts.opener = Some(Arc::new(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    let outcome = login_mcp_server(
        "login-no-oauth",
        &format!("{}/mcp", mock.base),
        None,
        opts.clone(),
    )
    .await;
    assert!(
        matches!(outcome, LoginOutcome::SetupFailed(_)),
        "{outcome:?}"
    );
    assert_eq!(
        opened.load(Ordering::SeqCst),
        0,
        "no browser for a server that cannot log in"
    );

    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let outcome = login_mcp_server(
        "login-unreachable",
        &format!("http://{closed}/mcp"),
        None,
        opts,
    )
    .await;
    assert!(
        matches!(outcome, LoginOutcome::SetupFailed(_)),
        "{outcome:?}"
    );
    assert_eq!(opened.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------- formal gaps (error state, deadline, disk vs claim)

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_error_redirect_with_a_wrong_or_missing_state_keeps_the_attempt_alive() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let base = format!("http://127.0.0.1:{}/callback", run.ev.port);

    // paste path
    assert_eq!(
        submit_redirect(
            &run.state,
            &format!("{base}?error=access_denied&state=wrong")
        )
        .await,
        Err(SubmitError::StateMismatch)
    );
    assert_eq!(
        submit_redirect(&run.state, &format!("{base}?error=access_denied")).await,
        Err(SubmitError::StateMismatch)
    );
    // callback path
    for query in ["error=access_denied&state=wrong", "error=access_denied"] {
        let (status, body) = get_page(run.ev.port, query).await;
        assert!(status >= 400, "{query}: status {status}");
        assert!(!body.contains("Authorization Complete"), "{body}");
        assert!(
            !body.contains("access_denied"),
            "a stranger's refusal is not the user's: {body}"
        );
    }
    assert!(
        run.still_pending().await,
        "an unauthenticated refusal must not end the attempt"
    );
    assert_eq!(run.mock.token_calls(), 0);

    submit_redirect(&run.state, &run.redirect("code-11"))
        .await
        .expect("the real paste still works");
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_hung_exchange_is_cancelled_by_the_deadline_for_a_paste() {
    let mut run = start(TokenMode::Gated, |o| o.timeout = Duration::from_millis(600)).await;
    let (state, redirect) = (run.state.clone(), run.redirect("code-12"));
    let paste = tokio::spawn(async move { submit_redirect(&state, &redirect).await });
    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run.task)
        .await
        .expect("the deadline bounds the exchange")
        .expect("no panic");
    assert_eq!(outcome, LoginOutcome::Expired);
    let err = paste.await.unwrap().unwrap_err();
    assert!(
        matches!(&err, SubmitError::ExchangeFailed(m) if m.contains("expired")),
        "{err:?}"
    );
    assert_eq!(run.mock.token_calls(), 1);
    assert!(!run.stored_token());
    run.mock.st.gate.add_permits(1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_hung_exchange_is_cancelled_by_the_deadline_for_the_callback_page() {
    let mut run = start(TokenMode::Gated, |o| o.timeout = Duration::from_millis(600)).await;
    let (port, query) = (run.ev.port, format!("code=code-13&state={}", run.state));
    let page = tokio::spawn(async move { get_page(port, &query).await });
    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run.task)
        .await
        .expect("the deadline bounds the exchange")
        .expect("no panic");
    assert_eq!(outcome, LoginOutcome::Expired);
    let (status, body) = tokio::time::timeout(Duration::from_secs(5), page)
        .await
        .expect("the page is answered, not left hanging")
        .unwrap();
    assert!(status >= 400, "status {status}");
    assert!(body.contains("Authorization Failed"), "{body}");
    assert!(!body.contains("Authorization Complete"), "{body}");
    run.mock.st.gate.add_permits(1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_disk_token_while_a_code_holds_the_latch_waits_for_the_claimant() {
    let mut run = start(TokenMode::Gated, |_| {}).await;
    let (state, redirect) = (run.state.clone(), run.redirect("code-14"));
    let paste = tokio::spawn(async move { submit_redirect(&state, &redirect).await });
    for _ in 0..100 {
        if run.mock.token_calls() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(run.mock.token_calls(), 1);
    seed_token(&run.name, &run.url);
    assert!(
        run.still_pending().await,
        "the claimant decides; the disk token does not cancel it"
    );
    run.mock.st.gate.add_permits(1);
    assert_eq!(paste.await.unwrap(), Ok(()));
    let key = run.key();
    assert_eq!(run.outcome().await, LoginOutcome::Success { key });
    assert_eq!(run.mock.token_calls(), 1);
}

// ---------------------------------------------------------------- flushing, slow discovery, stopped logins

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_page_is_flushed_before_the_listener_closes() {
    let mut run = start(TokenMode::Gated, |_| {}).await;
    let port = run.ev.port;
    let query = format!("code=code-flush&state={}", run.state);
    let page = tokio::spawn(async move { get_page(port, &query).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The attempt finishes the moment the exchange does, and tears its listener down right away.
    run.mock.st.gate.add_permits(1);
    let (status, body) = page.await.unwrap();
    assert_eq!(status, 200);
    assert!(
        body.contains("Authorization Complete") && body.contains("</html>"),
        "the whole page arrives: {body}"
    );
    assert!(matches!(run.outcome().await, LoginOutcome::Success { .. }));
    let closed = async {
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), closed)
        .await
        .expect("the listener is gone soon after the page is delivered");
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_explicit_login_gives_a_slow_proxy_more_than_the_background_five_seconds() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, TokenMode::Accept).await;
    mock.delay_discovery(6_000);
    let (tx, mut rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let mut opts = LoginOpts::default();
    opts.timeout = Duration::from_secs(30);
    opts.opener = Some(Arc::new(|_| Ok(())));
    opts.on_auth_url = Some(Arc::new(move |ev| {
        let _ = tx.send(ev.clone());
    }));
    let url = format!("{}/mcp", mock.base);
    let task =
        tokio::spawn(async move { login_mcp_server("login-slow-proxy", &url, None, opts).await });
    let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await;
    assert!(
        matches!(ev, Ok(Some(_))),
        "discovery that takes 6s still reaches the link: {:?}",
        task.await
    );
    task.abort();
}

#[test]
fn copy_says_a_stopped_login_in_plain_words() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(copy::CANCELLED, "Sign-in was stopped.");
    assert_eq!(
        copy::outcome_line(&LoginOutcome::Cancelled),
        copy::CANCELLED
    );
}

// ---------------------------------------------------------------- one login per server at a time, late input

fn quiet_opts(tx: mpsc::UnboundedSender<AuthUrlEvent>) -> LoginOpts {
    let mut opts = LoginOpts::default();
    opts.timeout = Duration::from_secs(30);
    opts.poll_interval = Duration::from_millis(50);
    opts.opener = Some(Arc::new(|_| Ok(())));
    opts.on_auth_url = Some(Arc::new(move |ev| {
        let _ = tx.send(ev.clone());
    }));
    opts
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_second_login_for_the_same_server_waits_for_the_first_and_reuses_its_result() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let (tx, mut rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let waits = Arc::new(AtomicUsize::new(0));
    let mut opts = quiet_opts(tx);
    let seen = Arc::clone(&waits);
    opts.on_wait = Some(Arc::new(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    }));
    let (n, u) = (run.name.clone(), run.url.clone());
    let second = tokio::spawn(async move { login_mcp_server(&n, &u, None, opts).await });

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        waits.load(Ordering::SeqCst),
        1,
        "the second login says it is waiting"
    );
    assert!(
        rx.try_recv().is_err(),
        "no second link while the first is open"
    );
    assert_eq!(
        run.mock.register_calls(),
        1,
        "one client registration, not two"
    );

    submit_redirect(&run.state, &run.redirect("code-first"))
        .await
        .expect("the first login completes");
    let key = run.key();
    assert_eq!(
        run.outcome().await,
        LoginOutcome::Success { key: key.clone() }
    );
    let outcome = tokio::time::timeout(Duration::from_secs(15), second)
        .await
        .expect("the second login ends once the first did")
        .unwrap();
    assert_eq!(outcome, LoginOutcome::Success { key });
    assert!(
        rx.try_recv().is_err(),
        "the second login never opened its own attempt"
    );
    assert_eq!(run.mock.token_calls(), 1);
    assert_eq!(run.mock.register_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_second_login_takes_over_a_fixed_port_once_the_first_is_stopped() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, TokenMode::Accept).await;
    let url = format!("{}/mcp", mock.base);
    let name = "fixed-port-srv";
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let byo = McpOAuthConfig {
        client_id: Some("byo-client".to_string()),
        client_secret: None,
        scopes: None,
        callback_port: Some(port),
    };
    let (tx1, mut rx1) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let (tx2, mut rx2) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let first = {
        let (u, b, o) = (url.clone(), byo.clone(), quiet_opts(tx1));
        tokio::spawn(async move { login_mcp_server(name, &u, Some(&b), o).await })
    };
    let ev1 = tokio::time::timeout(Duration::from_secs(10), rx1.recv())
        .await
        .expect("first link")
        .unwrap();
    assert_eq!(ev1.port, port);
    let second = {
        let (u, b, o) = (url.clone(), byo.clone(), quiet_opts(tx2));
        tokio::spawn(async move { login_mcp_server(name, &u, Some(&b), o).await })
    };
    tokio::time::sleep(Duration::from_millis(4000)).await;
    assert!(
        rx2.try_recv().is_err() && !second.is_finished(),
        "the second login waits instead of failing to bind the busy port"
    );

    assert!(cancel_login(name).await);
    assert_eq!(first.await.unwrap(), LoginOutcome::Cancelled);
    let ev2 = tokio::time::timeout(Duration::from_secs(10), rx2.recv())
        .await
        .expect("the second login starts once the first is stopped")
        .unwrap();
    assert_eq!(ev2.port, port);
    assert!(cancel_login(name).await);
    assert_eq!(second.await.unwrap(), LoginOutcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_late_paste_after_the_deadline_says_expired_not_already_completed() {
    let mut run = start(TokenMode::Accept, |o| {
        o.timeout = Duration::from_millis(400)
    })
    .await;
    assert_eq!(run.outcome().await, LoginOutcome::Expired);
    assert_eq!(
        submit_redirect(&run.state, &run.redirect("late")).await,
        Err(SubmitError::Expired)
    );
    assert_eq!(run.mock.token_calls(), 0);
}

#[test]
fn copy_has_a_waiting_line_and_an_expired_line_for_a_late_paste() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(
        copy::WAITING,
        "Another sign-in for this server is running. Waiting for it…"
    );
    assert_eq!(copy::submit_error(&SubmitError::Expired), copy::EXPIRED);
}

#[test]
fn the_screen_wording_says_to_press_r() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(
        copy::STALE_PRESS_R,
        "This link is from an older attempt. Press r to start fresh."
    );
    assert_eq!(
        copy::EXPIRED_PRESS_R,
        "That took too long. Press r to try again."
    );
    for stale in [SubmitError::UnknownState, SubmitError::StateMismatch] {
        assert_eq!(copy::submit_error_in_tui(&stale), copy::STALE_PRESS_R);
    }
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::Expired),
        copy::EXPIRED_PRESS_R
    );
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::AlreadyCompleted),
        copy::ALREADY_SIGNED_IN
    );
    for line in [copy::STALE_PRESS_R, copy::EXPIRED_PRESS_R] {
        let lower = line.to_lowercase();
        for word in ["redirect", "callback", "oauth", "state"] {
            assert!(!lower.contains(word), "{word:?} in {line:?}");
        }
    }
}

// ---------------------------------------------------------------- failed and refused logins: late input, locks, logs

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_late_paste_after_a_failed_exchange_says_it_failed_not_already_signed_in() {
    let mut run = start(TokenMode::Reject, |_| {}).await;
    assert!(matches!(
        submit_redirect(&run.state, &run.redirect("bad")).await,
        Err(SubmitError::ExchangeFailed(_))
    ));
    assert!(matches!(
        run.outcome().await,
        LoginOutcome::ExchangeFailed(_)
    ));
    assert_eq!(
        submit_redirect(&run.state, &run.redirect("again")).await,
        Err(SubmitError::PreviouslyFailed)
    );
    assert_eq!(
        run.mock.token_calls(),
        1,
        "the late paste exchanged nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_late_paste_after_a_refusal_says_it_was_cancelled_not_already_signed_in() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let refusal = format!(
        "http://127.0.0.1:{}/callback?error=access_denied&state={}",
        run.ev.port, run.state
    );
    assert!(matches!(
        submit_redirect(&run.state, &refusal).await,
        Err(SubmitError::Denied(_))
    ));
    assert!(matches!(run.outcome().await, LoginOutcome::Denied(_)));
    assert_eq!(
        submit_redirect(&run.state, &run.redirect("again")).await,
        Err(SubmitError::PreviouslyDenied)
    );
    assert_eq!(run.mock.token_calls(), 0);
}

#[test]
fn copy_words_a_late_paste_after_a_failed_or_refused_login() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(
        copy::FAILED_PRESS_R,
        "That sign-in didn't work. Press r to try again."
    );
    assert_eq!(
        copy::submit_error(&SubmitError::PreviouslyFailed),
        copy::FAILED
    );
    assert_eq!(
        copy::submit_error(&SubmitError::PreviouslyDenied),
        copy::DENIED
    );
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::PreviouslyFailed),
        copy::FAILED_PRESS_R
    );
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::ExchangeFailed("x".into())),
        copy::FAILED_PRESS_R
    );
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::PreviouslyDenied),
        copy::DENIED
    );
    for error in [SubmitError::PreviouslyFailed, SubmitError::PreviouslyDenied] {
        assert_ne!(copy::submit_error(&error), copy::ALREADY_SIGNED_IN);
        assert_ne!(copy::submit_error_in_tui(&error), copy::ALREADY_SIGNED_IN);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_second_login_runs_its_own_attempt_when_the_first_one_failed() {
    let mut run = start(TokenMode::Reject, |_| {}).await;
    let (tx, mut rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let waits = Arc::new(AtomicUsize::new(0));
    let mut opts = quiet_opts(tx);
    let seen = Arc::clone(&waits);
    opts.on_wait = Some(Arc::new(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    }));
    let (n, u) = (run.name.clone(), run.url.clone());
    let second = tokio::spawn(async move { login_mcp_server(&n, &u, None, opts).await });

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(waits.load(Ordering::SeqCst), 1, "it waits for the first");
    assert!(
        rx.try_recv().is_err(),
        "no second link while the first is open"
    );

    assert!(matches!(
        submit_redirect(&run.state, &run.redirect("bad-code")).await,
        Err(SubmitError::ExchangeFailed(_))
    ));
    assert!(matches!(
        run.outcome().await,
        LoginOutcome::ExchangeFailed(_)
    ));
    let ev2 = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("a failed login does not hand its result to the waiter; it gets its own link")
        .unwrap();
    assert_ne!(auth_url_state(&ev2.auth_url).unwrap(), run.state);
    assert!(!run.stored_token());

    assert!(cancel_login(&run.name).await);
    assert_eq!(second.await.unwrap(), LoginOutcome::Cancelled);
}

/// Collects the fields of every tracing event on this thread.
struct LogSink(Arc<Mutex<Vec<String>>>);

struct LogFields(String);

impl tracing::field::Visit for LogFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={:?} ", field.name(), value));
    }
}

impl tracing::Subscriber for LogSink {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = LogFields(String::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
#[serial]
async fn a_failed_browser_open_never_writes_the_state_to_the_logs() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let _installed = tracing::subscriber::set_default(LogSink(Arc::clone(&logs)));
    let mock = spawn_mock(true, TokenMode::Accept).await;
    let url = format!("{}/mcp", mock.base);
    let name = "log-state-srv";

    let opened = Arc::new(Mutex::new(None::<String>));
    let mut opts = LoginOpts::default();
    opts.timeout = Duration::from_secs(30);
    opts.poll_interval = Duration::from_millis(50);
    let seen = Arc::clone(&opened);
    opts.opener = Some(Arc::new(move |link| {
        *seen.lock().unwrap() = Some(link.to_string());
        Err("no browser here".to_string())
    }));
    let (u, o) = (url.clone(), opts);
    let login = tokio::spawn(async move { login_mcp_server(name, &u, None, o).await });
    let link = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(link) = opened.lock().unwrap().clone() {
                break link;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the opener ran");
    let state = auth_url_state(&link).expect("the link carries a state");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(cancel_login(name).await);
    assert_eq!(login.await.unwrap(), LoginOutcome::Cancelled);

    let logs = logs.lock().unwrap().join("\n");
    assert!(
        logs.contains("Failed to open browser"),
        "the failure is logged: {logs}"
    );
    assert!(!logs.contains(&state), "the state reached the logs: {logs}");
    assert!(!logs.contains("state="), "{logs}");
}

// ---------------------------------------------------------------- closed reasons, setup under the deadline, the lock fails closed

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_late_paste_after_an_aborted_attempt_reads_as_an_older_attempt() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    run.task.abort();
    let _ = (&mut run.task).await;
    assert_eq!(
        submit_redirect(&run.state, &run.redirect("late")).await,
        Err(SubmitError::UnknownState),
        "an attempt that was dropped before it decided is not a win"
    );
    assert_eq!(run.mock.token_calls(), 0);
}

#[test]
fn copy_says_an_exchange_in_progress_is_being_checked() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(copy::submit_error(&SubmitError::InProgress), copy::CHECKING);
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::InProgress),
        copy::CHECKING
    );
    assert!(copy::CHECKING.contains("heck"), "{}", copy::CHECKING);
    assert_ne!(copy::CHECKING, copy::ALREADY_SIGNED_IN);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_forced_login_stops_an_attempt_that_is_still_in_discovery() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, TokenMode::Accept).await;
    mock.delay_discovery(6000);
    let url = format!("{}/mcp", mock.base);
    let name = "setup-force-srv";
    let (tx, _rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let first = {
        let (u, o) = (url.clone(), quiet_opts(tx));
        tokio::spawn(async move { login_mcp_server(name, &u, None, o).await })
    };
    // It holds the login lock and has not registered anything yet.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        cancel_login(name).await,
        "a forced login finds the attempt that holds the lock"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(3), first)
        .await
        .expect("the attempt stops at once, not after its discovery")
        .unwrap();
    assert_eq!(outcome, LoginOutcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_deadline_covers_discovery_and_registration() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, TokenMode::Accept).await;
    mock.delay_discovery(6000);
    let url = format!("{}/mcp", mock.base);
    let name = "setup-deadline-srv";
    let (tx, _rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let mut opts = quiet_opts(tx);
    opts.timeout = Duration::from_millis(700);
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        login_mcp_server(name, &url, None, opts),
    )
    .await
    .expect("the single deadline also bounds the setup");
    assert_eq!(outcome, LoginOutcome::Expired);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_login_lock_that_cannot_be_opened_fails_closed() {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, TokenMode::Accept).await;
    let url = format!("{}/mcp", mock.base);
    let name = "lock-dir-srv";
    let home = xai_grok_config::user_grok_home().expect("an isolated home");
    // A directory where the lock file should be: the open fails.
    std::fs::create_dir_all(home.join(format!("mcp_auth_{name}.lock"))).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let opts = quiet_opts(tx);
    let mut login = {
        let u = url.clone();
        tokio::spawn(async move { login_mcp_server(name, &u, None, opts).await })
    };
    match tokio::time::timeout(Duration::from_secs(3), &mut login).await {
        Ok(outcome) => {
            let outcome = outcome.unwrap();
            assert!(
                matches!(outcome, LoginOutcome::SetupFailed(_)),
                "{outcome:?}"
            );
        }
        Err(_) => {
            assert!(cancel_login(name).await);
            panic!("the login went on without its lock");
        }
    }
}

// ---------------------------------------------------------------- the process wait hook

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_process_wait_hook_hears_a_login_that_has_to_wait_unless_it_carries_its_own() {
    let mut run = start(TokenMode::Accept, |_| {}).await;
    let heard = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&heard);
    set_wait_hook(Some(Arc::new(move |server| {
        sink.lock().unwrap().push(server.to_string());
    })));

    // A login that carries no hook of its own is reported to the process hook.
    let (tx, _rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let plain = {
        let (n, u, o) = (run.name.clone(), run.url.clone(), quiet_opts(tx));
        tokio::spawn(async move { login_mcp_server(&n, &u, None, o).await })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(*heard.lock().unwrap(), vec![run.name.clone()]);

    // One with its own on_wait uses that, and the process hook stays quiet.
    let own = Arc::new(AtomicUsize::new(0));
    let (tx, _rx2) = mpsc::unbounded_channel::<AuthUrlEvent>();
    let mut opts = quiet_opts(tx);
    let seen = Arc::clone(&own);
    opts.on_wait = Some(Arc::new(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    }));
    let careful = {
        let (n, u) = (run.name.clone(), run.url.clone());
        tokio::spawn(async move { login_mcp_server(&n, &u, None, opts).await })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(own.load(Ordering::SeqCst), 1);
    assert_eq!(
        heard.lock().unwrap().len(),
        1,
        "the process hook heard only the plain login"
    );

    set_wait_hook(None);
    // Stop the three logins in turn; each hands the lock to the next waiter.
    assert!(cancel_login(&run.name).await);
    assert_eq!(run.outcome().await, LoginOutcome::Cancelled);
    for waiter in [plain, careful] {
        for _ in 0..100 {
            if cancel_login(&run.name).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), waiter).await;
    }
}

#[test]
fn the_cli_and_the_screen_read_from_one_set_of_strings() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(
        copy::STEP_1,
        "1. Sign in using the browser window that opened."
    );
    assert_eq!(
        copy::STEP_2,
        "2. You'll see \"This site can't be reached\". Normal, nothing broke."
    );
    assert_eq!(
        copy::NOT_A_URL,
        "That's not quite it. Copy the whole address from the address bar."
    );
    assert_eq!(copy::NO_CODE, "Finish signing in first.");
    assert_eq!(
        copy::STALE,
        "This link is from an older attempt. Press r to start fresh."
    );
    assert_eq!(copy::EXPIRED, "That took too long. Press r to try again.");
    assert_eq!(
        copy::FAILED,
        "That sign-in didn't work. Press r to try again."
    );
    assert_eq!(copy::STALE_PRESS_R, copy::STALE);
    assert_eq!(copy::EXPIRED_PRESS_R, copy::EXPIRED);
    assert_eq!(copy::FAILED_PRESS_R, copy::FAILED);
    for line in [
        copy::STEP_1,
        copy::STEP_2,
        copy::STEP_3,
        copy::STEP_4,
        copy::NOT_A_URL,
        copy::NO_CODE,
        copy::STALE,
        copy::EXPIRED,
        copy::FAILED,
        copy::DENIED,
        copy::CANCELLED,
        copy::CHECKING,
    ] {
        assert!(
            line.chars().count() + 2 <= 80,
            "{} columns with a cross in front: {line:?}",
            line.chars().count() + 2
        );
    }
    for stale in [SubmitError::UnknownState, SubmitError::StateMismatch] {
        assert_eq!(
            copy::submit_error(&stale),
            copy::submit_error_in_tui(&stale)
        );
    }
    for same in [SubmitError::Expired, SubmitError::PreviouslyFailed] {
        assert_eq!(copy::submit_error(&same), copy::submit_error_in_tui(&same));
    }
}

#[test]
fn the_address_cleaner_is_public_so_another_screen_can_share_it() {
    use xai_grok_mcp::oauth_login::clean_pasted;
    assert_eq!(
        clean_pasted("[200~ \"http://127.0.0.1:9/callback?code=a\nb\" [201~"),
        "http://127.0.0.1:9/callback?code=ab"
    );
}

#[test]
fn the_command_line_keeps_the_stem_of_each_shared_line_and_swaps_the_ending() {
    use xai_grok_mcp::oauth_login::copy;
    assert_eq!(
        copy::STEP_1_CLI,
        "1. Open the link below and sign in (it may already be open)."
    );
    assert_eq!(
        copy::STEP_1,
        "1. Sign in using the browser window that opened."
    );
    assert_eq!(
        copy::EXPIRED_CLI,
        "That took too long. Run the command again."
    );
    assert_eq!(
        copy::FAILED_CLI,
        "That sign-in didn't work. Run the command again."
    );
    assert_eq!(
        copy::STALE_CLI,
        "This link is from an older attempt. Run the command again."
    );
    for (screen, cli) in [
        (copy::EXPIRED, copy::EXPIRED_CLI),
        (copy::FAILED, copy::FAILED_CLI),
        (copy::STALE, copy::STALE_CLI),
    ] {
        let stem = screen.split(". ").next().unwrap();
        assert!(cli.starts_with(stem), "{cli:?} keeps {stem:?}");
        assert!(!cli.contains("Press"), "{cli:?}");
        assert!(cli.chars().count() + 2 <= 80, "{cli:?}");
    }
    assert_eq!(
        copy::submit_error_cli(&SubmitError::Expired),
        copy::EXPIRED_CLI
    );
    assert_eq!(
        copy::submit_error_cli(&SubmitError::PreviouslyFailed),
        copy::FAILED_CLI
    );
    assert_eq!(
        copy::submit_error_cli(&SubmitError::StateMismatch),
        copy::STALE_CLI
    );
    assert_eq!(
        copy::outcome_line_cli(&LoginOutcome::Expired),
        copy::EXPIRED_CLI
    );
    assert_eq!(
        copy::outcome_line_cli(&LoginOutcome::ExchangeFailed("x".into())),
        copy::FAILED_CLI
    );
    assert_eq!(
        copy::paste_error_cli(&PasteError::WrongPort {
            got: 9,
            expected_port: 1
        })
        .as_deref(),
        Some(copy::STALE_CLI)
    );
    assert_eq!(
        copy::paste_error_cli(&PasteError::OAuthError("bad".into())).as_deref(),
        Some(copy::FAILED_CLI)
    );
    // The screen's lines are untouched.
    assert_eq!(
        copy::submit_error_in_tui(&SubmitError::Expired),
        copy::EXPIRED
    );
}
