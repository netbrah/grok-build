//! End-to-end tests for the terminal login driver: piped input, a mock authorization server
//! (discovery, registration, authorize, token) on 127.0.0.1, and the real credential store.
#![allow(
    clippy::field_reassign_with_default,
    reason = "LoginOpts starts from its production Default and each test changes the few fields it needs"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serial_test::serial;
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream};
use tokio::task::JoinHandle;
use xai_grok_mcp::credentials::McpCredentialStore;
use xai_grok_mcp::login_cli::{LoginTarget, run_cli_login};
use xai_grok_mcp::oauth::{LoginOpts, LoginOutcome, auth_url_state};
use xai_grok_mcp::oauth_login::copy;

mod common;
use common::{Mock, TokenMode, spawn_mock};

#[derive(Clone, Default)]
struct SharedOut(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedOut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SharedOut {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    async fn wait_for(&self, needle: &str) -> String {
        for _ in 0..200 {
            let text = self.text();
            if text.contains(needle) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("stdout never contained {needle:?}; got:\n{}", self.text());
    }

    /// The authorize URL is the line right after the "link:" label.
    async fn authorize_url(&self) -> String {
        let text = self.wait_for("code_challenge=").await;
        let mut lines = text.lines().map(str::trim);
        lines
            .find(|l| *l == copy::LINK_LABEL)
            .expect("a link: label is printed");
        lines.next().expect("the URL follows the label").to_string()
    }
}

static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Cli {
    mock: Mock,
    name: String,
    url: String,
    out: SharedOut,
    stdin: DuplexStream,
    task: JoinHandle<LoginOutcome>,
}

async fn start(mode: TokenMode, timeout: Duration) -> Cli {
    xai_grok_mcp::isolate_grok_home_for_tests();
    let mock = spawn_mock(true, mode).await;
    let name = format!(
        "cli-srv-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let url = format!("{}/mcp", mock.base);
    let (stdin, reader) = tokio::io::duplex(8192);
    let out = SharedOut::default();
    let mut opts = LoginOpts::default();
    opts.timeout = timeout;
    opts.poll_interval = Duration::from_millis(50);
    opts.opener = Some(Arc::new(|_| Err("no display".to_string())));
    let target = LoginTarget {
        name: name.clone(),
        url: url.clone(),
        byo: None,
    };
    let mut writer = out.clone();
    let task = tokio::spawn(async move {
        run_cli_login(&target, opts, BufReader::new(reader), &mut writer).await
    });
    Cli {
        mock,
        name,
        url,
        out,
        stdin,
        task,
    }
}

impl Cli {
    async fn address(&self, code: &str, state_override: Option<&str>) -> String {
        let auth_url = self.out.authorize_url().await;
        let state = auth_url_state(&auth_url).unwrap();
        let parsed = url::Url::parse(&auth_url).unwrap();
        let redirect_uri = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .expect("authorize URL carries redirect_uri")
            .1
            .into_owned();
        format!(
            "{redirect_uri}?code={code}&state={}",
            state_override.unwrap_or(&state)
        )
    }

    async fn redirect(&self, code: &str) -> String {
        self.address(code, None).await
    }

    async fn type_line(&mut self, line: &str) {
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn finish(&mut self) -> LoginOutcome {
        tokio::time::timeout(Duration::from_secs(20), &mut self.task)
            .await
            .expect("the login finishes")
            .expect("the login does not panic")
    }

    fn key(&self) -> String {
        McpCredentialStore::key(&self.name, &url::Url::parse(&self.url).unwrap())
    }

    fn has_stored_token(&self) -> bool {
        McpCredentialStore::load_default()
            .unwrap_or_default()
            .get(&self.name, &url::Url::parse(&self.url).unwrap())
            .is_some_and(|c| c.token_response.is_some())
    }
}

/// Terminal lines the text occupies at the given width (a long URL wraps).
fn wrapped_lines(text: &str, width: usize) -> usize {
    text.lines()
        .map(|l| l.chars().count().div_ceil(width).max(1))
        .sum()
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_banner_is_four_plain_steps_that_fit_a_small_terminal() {
    let cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let auth_url = cli.out.authorize_url().await;
    let text = cli.out.text();
    let banner = text.trim_end();

    for step in [copy::STEP_1_CLI, copy::STEP_2, copy::STEP_3, copy::STEP_4] {
        assert!(
            banner.lines().any(|l| l.trim() == step),
            "missing {step:?} in:\n{banner}"
        );
        assert!(
            step.chars().count() <= 80,
            "{step:?} is wider than 80 columns"
        );
    }
    let positions: Vec<_> = [copy::STEP_1_CLI, copy::STEP_2, copy::STEP_3, copy::STEP_4]
        .iter()
        .map(|s| banner.find(s).unwrap())
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "steps are in order"
    );
    assert!(
        banner.find(copy::STEP_4).unwrap() < banner.find(&auth_url).unwrap(),
        "steps come before the link"
    );
    assert!(
        wrapped_lines(banner, 80) <= 24,
        "{} lines at 80 columns:\n{banner}",
        wrapped_lines(banner, 80)
    );

    let prose = banner.replace(&auth_url, "");
    let lower = prose.to_lowercase();
    for word in ["redirect", "callback", "oauth", "state"] {
        assert!(
            !lower.contains(word),
            "{word:?} leaks into the main text:\n{prose}"
        );
    }
    assert!(
        banner.contains("minute"),
        "the lifetime is shown:\n{banner}"
    );
    cli.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn piped_paste_logs_in_without_leaking_secrets() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let auth_url = cli.out.authorize_url().await;
    let state = auth_url_state(&auth_url).unwrap();

    cli.type_line("this is not a redirect").await;
    let after_bad = cli.out.wait_for(copy::NOT_A_URL).await;
    assert!(
        !after_bad.contains(copy::SIGNED_IN),
        "a bad paste must not end the attempt"
    );

    let redirect = cli.redirect("code-cli-secret").await;
    cli.type_line(&format!("  \"{redirect}\"  ")).await;
    let key = cli.key();
    assert_eq!(
        cli.finish().await,
        LoginOutcome::Success { key: key.clone() }
    );

    let out = cli.out.text();
    assert!(out.contains(copy::SIGNED_IN), "{out}");
    assert!(
        out.contains(&key),
        "the credential key name is printed: {out}"
    );
    assert!(
        out.contains("doctor") && out.contains("/mcps"),
        "next step is printed: {out}"
    );
    for secret in ["code-cli-secret", "at-mock", "rt-mock"] {
        assert!(!out.contains(secret), "stdout leaked {secret}: {out}");
    }
    assert_eq!(
        out.matches(&state).count(),
        1,
        "state appears only inside the link: {out}"
    );
    assert_eq!(cli.mock.token_calls(), 1);

    let store = McpCredentialStore::load_default().unwrap();
    let entry = store
        .get(&cli.name, &url::Url::parse(&cli.url).unwrap())
        .unwrap();
    assert!(entry.token_response.is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = std::path::PathBuf::from(std::env::var("GROK_HOME").unwrap())
            .join("mcp_credentials.json");
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_bracketed_paste_with_stray_whitespace_logs_in() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let redirect = cli.redirect("code-cli-bp").await;
    cli.type_line(&format!("\t \u{1b}[200~{redirect}\u{1b}[201~  "))
        .await;
    assert!(matches!(cli.finish().await, LoginOutcome::Success { .. }));
    assert!(cli.out.text().contains(copy::SIGNED_IN));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_sign_in_page_instead_of_the_final_one_says_to_finish_signing_in() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let port = url::Url::parse(&cli.out.authorize_url().await)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| url::Url::parse(&v).unwrap().port().unwrap())
        .unwrap();
    cli.type_line(&format!("http://127.0.0.1:{port}/callback"))
        .await;
    cli.out.wait_for(copy::NO_CODE).await;
    let redirect = cli.redirect("code-cli-nc").await;
    cli.type_line(&redirect).await;
    assert!(matches!(cli.finish().await, LoginOutcome::Success { .. }));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_older_attempts_link_says_so_and_the_attempt_stays_alive() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let older = cli.address("c", Some("some-older-state")).await;
    cli.type_line(&older).await;
    cli.out.wait_for(copy::STALE_CLI).await;
    cli.type_line("http://127.0.0.1:9/callback?code=c&state=s")
        .await;
    for _ in 0..100 {
        if cli.out.text().matches(copy::STALE_CLI).count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let out = cli.out.text();
    assert_eq!(out.matches(copy::STALE_CLI).count(), 2, "{out}");
    assert!(!out.contains("Press"), "{out}");
    assert!(!out.contains(copy::SIGNED_IN));
    let redirect = cli.redirect("code-cli-old").await;
    cli.type_line(&redirect).await;
    assert!(matches!(cli.finish().await, LoginOutcome::Success { .. }));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_rejected_code_reports_failure_and_stores_nothing() {
    let mut cli = start(TokenMode::Reject, Duration::from_secs(30)).await;
    let redirect = cli.redirect("bad-code").await;
    cli.type_line(&redirect).await;
    assert!(matches!(
        cli.finish().await,
        LoginOutcome::ExchangeFailed(_)
    ));
    let out = cli.out.text();
    assert!(out.contains(copy::FAILED_CLI), "{out}");
    assert!(!out.contains("Press"), "{out}");
    assert!(!out.contains(copy::SIGNED_IN), "{out}");
    assert!(!out.contains("bad-code"), "{out}");
    assert!(!cli.has_stored_token());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_cancelled_sign_in_ends_the_attempt_with_one_line() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let redirect = cli
        .redirect("x")
        .await
        .replace("code=x", "error=access_denied&error_description=nope");
    cli.type_line(&redirect).await;
    assert!(matches!(cli.finish().await, LoginOutcome::Denied(_)));
    let out = cli.out.text();
    assert!(out.contains(copy::DENIED), "{out}");
    assert!(
        !out.contains("access_denied"),
        "protocol words stay out of the text: {out}"
    );
    assert!(!cli.has_stored_token());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_unanswered_login_says_it_took_too_long() {
    let mut cli = start(TokenMode::Accept, Duration::from_millis(500)).await;
    assert_eq!(cli.finish().await, LoginOutcome::Expired);
    assert!(
        cli.out.text().contains(copy::EXPIRED_CLI),
        "{}",
        cli.out.text()
    );
    assert!(!cli.out.text().contains("Press"), "{}", cli.out.text());
    assert!(!cli.has_stored_token());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_second_paste_while_the_first_is_finishing_says_it_is_being_checked() {
    let mut cli = start(TokenMode::Gated, Duration::from_secs(30)).await;
    let redirect = cli.redirect("code-cli-twice").await;
    cli.type_line(&redirect).await;
    for _ in 0..100 {
        if cli.mock.token_calls() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(cli.mock.token_calls(), 1);
    cli.type_line(&redirect).await;
    cli.out.wait_for(copy::CHECKING).await;
    cli.mock.st.gate.add_permits(1);
    assert!(
        matches!(cli.finish().await, LoginOutcome::Success { .. }),
        "the first paste still completes the login"
    );
    assert_eq!(cli.mock.token_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn end_of_input_does_not_stop_the_loopback_callback() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let redirect = cli.redirect("code-cli-3").await;
    drop(std::mem::replace(&mut cli.stdin, tokio::io::duplex(1).0));
    #[allow(
        clippy::disallowed_methods,
        reason = "loopback-only test client: no TLS or proxy policy applies to 127.0.0.1"
    )]
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = client.get(&redirect).send().await.unwrap();
    assert!(resp.status().is_success());
    assert!(matches!(cli.finish().await, LoginOutcome::Success { .. }));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_command_line_has_no_key_to_press_and_never_says_to() {
    let cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let _ = cli.out.authorize_url().await;
    let banner = cli.out.text();
    assert!(
        !banner.contains("Press") && !banner.contains("press r"),
        "{banner}"
    );
    assert!(
        banner
            .lines()
            .any(|l| l.trim() == "1. Open the link below and sign in (it may already be open)."),
        "{banner}"
    );
    drop(cli);

    let mut older = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let stale = older.address("c", Some("some-older-state")).await;
    older.type_line(&stale).await;
    older.out.wait_for(copy::STALE_CLI).await;
    let stale_out = older.out.text();
    assert!(stale_out.contains("This link is from an older attempt. Run the command again."));
    let redirect = older.redirect("code-cli-nopress").await;
    older.type_line(&redirect).await;
    let _ = older.finish().await;

    let mut failed = start(TokenMode::Reject, Duration::from_secs(30)).await;
    let redirect = failed.redirect("bad-code").await;
    failed.type_line(&redirect).await;
    let _ = failed.finish().await;
    let failed_out = failed.out.text();
    assert!(failed_out.contains("That sign-in didn't work. Run the command again."));

    let mut slow = start(TokenMode::Accept, Duration::from_millis(500)).await;
    let _ = slow.finish().await;
    let slow_out = slow.out.text();
    assert!(slow_out.contains("That took too long. Run the command again."));

    for out in [stale_out, failed_out, slow_out] {
        assert!(!out.contains("Press") && !out.contains("press r"), "{out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_successful_login_says_press_exactly_once_in_the_next_step_hint() {
    let mut cli = start(TokenMode::Accept, Duration::from_secs(30)).await;
    let redirect = cli.redirect("code-cli-hint").await;
    cli.type_line(&redirect).await;
    assert!(matches!(cli.finish().await, LoginOutcome::Success { .. }));

    let out = cli.out.text();
    assert!(!out.contains("Press"), "{out}");
    // The banner's step 4 says "press Enter"; everything after the banner is the outcome.
    let after_banner: Vec<&str> = out
        .lines()
        .skip_while(|l| !l.starts_with("This link works"))
        .skip(1)
        .collect();
    let presses: Vec<&str> = after_banner
        .iter()
        .copied()
        .filter(|l| l.to_lowercase().contains("press"))
        .collect();
    assert_eq!(
        presses,
        vec![format!(
            "Next: press r in /mcps, or run `grok mcp doctor {}`.",
            cli.name
        )],
        "{out}"
    );
}
