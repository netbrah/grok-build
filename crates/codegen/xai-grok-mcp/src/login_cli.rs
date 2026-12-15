//! Terminal driver for the MCP login command: prints the sign-in steps and link, reads pasted
//! addresses from an input stream, and reports the result in plain words (see
//! [`crate::oauth_login::copy`]). Generic over the streams so the real stdin and stdout and a test
//! harness use the same code.

use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::mpsc;

use crate::oauth::{
    AuthUrlEvent, LoginOpts, LoginOutcome, PasteError, SubmitError, auth_url_state,
    login_mcp_server, parse_pasted_redirect, submit_redirect,
};
use crate::oauth_config::McpOAuthConfig;
use crate::oauth_login::copy;

/// A wrapped address is joined over at most this many input lines.
const MAX_WRAPPED_LINES: usize = 16;

/// The server to log in to, already resolved from configuration.
#[derive(Clone)]
pub struct LoginTarget {
    pub name: String,
    pub url: String,
    pub byo: Option<McpOAuthConfig>,
}

fn say<W: std::io::Write>(out: &mut W, text: &str) {
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
}

/// Short on purpose: it has to fit an 80x24 terminal together with the link.
fn print_banner<W: std::io::Write>(out: &mut W, name: &str, event: &AuthUrlEvent) {
    say(out, &copy::headline(name));
    say(out, "");
    for step in [copy::STEP_1_CLI, copy::STEP_2, copy::STEP_3, copy::STEP_4] {
        say(out, step);
    }
    say(out, "");
    say(out, copy::LINK_LABEL);
    say(out, &event.auth_url);
    say(out, "");
    say(out, &copy::lifetime(event.expires_in));
}

fn print_outcome<W: std::io::Write>(out: &mut W, target: &LoginTarget, outcome: &LoginOutcome) {
    let name = &target.name;
    match outcome {
        LoginOutcome::Success { key } => {
            say(out, &format!("{} (saved as '{key}')", copy::SIGNED_IN));
            say(
                out,
                &format!("Next: press r in /mcps, or run `grok mcp doctor {name}`."),
            );
        }
        LoginOutcome::ExchangeFailed(detail) => {
            say(out, copy::FAILED_CLI);
            say(out, &format!("({detail})"));
        }
        other => say(out, &copy::outcome_line_cli(other)),
    }
}

/// What one input line asks the driver to do.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Nothing,
    Say(String),
    Submit(String),
}

/// Judges one input line. `pending` holds earlier lines of an address that was wrapped over several.
fn handle_line(line: &str, pending: &mut String, port: u16) -> Action {
    if line.trim().is_empty() && pending.is_empty() {
        return Action::Nothing;
    }
    let combined = format!("{pending}{line}");
    // A fresh complete address on its own line beats a stale partial one; only then try the join.
    let (parsed, address) = match parse_pasted_redirect(line, port) {
        Ok(p) => (Ok(p), line.to_string()),
        Err(_) => (parse_pasted_redirect(&combined, port), combined.clone()),
    };
    match parsed {
        Ok(p) => {
            pending.clear();
            Action::Submit(p.url)
        }
        Err(error @ PasteError::Incomplete(_)) if pending.lines().count() < MAX_WRAPPED_LINES => {
            *pending = combined;
            copy::paste_error_cli(&error).map_or(Action::Nothing, Action::Say)
        }
        // A refusal is sent on so the attempt can check its state and end as cancelled.
        Err(PasteError::OAuthError(_)) => {
            pending.clear();
            Action::Submit(crate::oauth_login::clean_pasted(&address))
        }
        Err(error) => {
            pending.clear();
            copy::paste_error_cli(&error).map_or(Action::Nothing, Action::Say)
        }
    }
}

/// Runs one login. Prints the steps and the link to `out`, then accepts a pasted address on each
/// input line while the loopback listener also waits. A bad paste gets one explaining line and the
/// attempt keeps going. Never prints codes or tokens.
pub async fn run_cli_login<R, W>(
    target: &LoginTarget,
    mut opts: LoginOpts,
    input: R,
    out: &mut W,
) -> LoginOutcome
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: std::io::Write + Send,
{
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<AuthUrlEvent>();
    opts.on_auth_url = Some(Arc::new(move |event| {
        let _ = event_tx.send(event.clone());
    }));
    let (wait_tx, mut wait_rx) = mpsc::unbounded_channel::<()>();
    opts.on_wait = Some(Arc::new(move || {
        let _ = wait_tx.send(());
    }));
    let mut login = {
        let target = target.clone();
        tokio::spawn(async move {
            login_mcp_server(&target.name, &target.url, target.byo.as_ref(), opts).await
        })
    };

    let (result_tx, mut result_rx) = mpsc::unbounded_channel::<Result<(), SubmitError>>();
    let mut lines = input.lines();
    let mut input_open = true;
    let mut attempt: Option<(String, u16)> = None;
    let mut pending = String::new();
    let outcome = loop {
        tokio::select! {
            done = &mut login => {
                break done.unwrap_or_else(|e| LoginOutcome::SetupFailed(format!("login task failed: {e}")));
            }
            Some(()) = wait_rx.recv() => say(out, copy::WAITING),
            Some(event) = event_rx.recv() => {
                print_banner(out, &target.name, &event);
                if let Some(state) = auth_url_state(&event.auth_url) {
                    attempt = Some((state, event.port));
                }
            }
            Some(result) = result_rx.recv() => match result {
                // The final outcome reports these two.
                Ok(()) | Err(SubmitError::Denied(_) | SubmitError::ExchangeFailed(_)) => {}
                Err(error) => say(out, &copy::submit_error_cli(&error)),
            },
            line = lines.next_line(), if input_open && attempt.is_some() => match line {
                Ok(Some(line)) => {
                    if let Some((state, port)) = &attempt {
                        match handle_line(&line, &mut pending, *port) {
                            Action::Nothing => {}
                            Action::Say(text) => say(out, &text),
                            // Submitted off to the side so a second paste is answered while the
                            // first exchange is still running.
                            Action::Submit(url) => {
                                let (state, tx) = (state.clone(), result_tx.clone());
                                tokio::spawn(async move {
                                    let _ = tx.send(submit_redirect(&state, &url).await);
                                });
                            }
                        }
                    }
                }
                Ok(None) | Err(_) => input_open = false,
            },
        }
    };
    // Answers that raced with the end (a paste that lost) still get their line.
    while let Ok(result) = result_rx.try_recv() {
        if let Err(error @ SubmitError::AlreadyCompleted) = result {
            say(out, &copy::submit_error_cli(&error));
        }
    }
    print_outcome(out, target, &outcome);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORT: u16 = 40000;

    #[test]
    fn a_complete_address_is_submitted_trimmed() {
        let mut pending = String::new();
        let line =
            format!("  \u{1b}[200~http://127.0.0.1:{PORT}/callback?code=c&state=s\u{1b}[201~ ");
        assert_eq!(
            handle_line(&line, &mut pending, PORT),
            Action::Submit(format!("http://127.0.0.1:{PORT}/callback?code=c&state=s"))
        );
    }

    #[test]
    fn a_cut_off_address_waits_for_its_rest_and_a_fresh_one_wins() {
        let mut pending = String::new();
        let first = format!("http://127.0.0.1:{PORT}/callback?code=c");
        assert!(matches!(
            handle_line(&first, &mut pending, PORT),
            Action::Say(_)
        ));
        assert_eq!(
            handle_line("&state=s", &mut pending, PORT),
            Action::Submit(format!("http://127.0.0.1:{PORT}/callback?code=c&state=s"))
        );
        let mut pending = String::new();
        handle_line(&first, &mut pending, PORT);
        let fresh = format!("http://127.0.0.1:{PORT}/callback?code=d&state=t");
        assert_eq!(
            handle_line(&fresh, &mut pending, PORT),
            Action::Submit(fresh)
        );
    }

    #[test]
    fn empty_lines_are_ignored() {
        assert_eq!(
            handle_line("   ", &mut String::new(), PORT),
            Action::Nothing
        );
    }
}
