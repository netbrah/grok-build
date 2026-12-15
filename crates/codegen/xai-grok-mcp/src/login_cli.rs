//! Terminal driver for `grok mcp login <name>`: prints the authorize URL, reads pasted redirects from an
//! input stream, and reports the typed outcome in plain text. Generic over the streams so the real
//! stdin/stdout and a test harness use the same code.

use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::mpsc;

use crate::oauth::{
    AuthUrlEvent, LoginOpts, LoginOutcome, PasteError, SubmitError, auth_url_state,
    login_mcp_server, parse_pasted_redirect, submit_redirect,
};
use crate::oauth_config::McpOAuthConfig;

/// A wrapped redirect is joined over at most this many input lines.
const MAX_WRAPPED_LINES: usize = 16;

/// The server to log in to, already resolved from configuration.
#[derive(Clone)]
pub struct LoginTarget {
    pub name: String,
    pub url: String,
    pub byo: Option<McpOAuthConfig>,
}

fn minutes(duration: std::time::Duration) -> String {
    let mins = duration.as_secs().div_ceil(60).max(1);
    format!("{mins} minute{}", if mins == 1 { "" } else { "s" })
}

fn say<W: std::io::Write>(out: &mut W, text: &str) {
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
}

fn print_banner<W: std::io::Write>(out: &mut W, name: &str, event: &AuthUrlEvent) {
    let port = event.port;
    say(out, &format!("Log in to MCP server '{name}'."));
    say(out, "");
    say(out, "1. Open this URL in a browser and approve access:");
    say(out, "");
    say(out, &event.auth_url);
    say(out, "");
    say(
        out,
        &format!(
            "2. The browser then goes to http://127.0.0.1:{port}/callback and this command finishes by itself."
        ),
    );
    say(
        out,
        "   If the browser runs on another machine that page will not load. Copy its address",
    );
    say(
        out,
        &format!("   (http://127.0.0.1:{port}/callback?...) and paste it here, then press Enter."),
    );
    say(out, "");
    say(
        out,
        &format!("This login expires in {}.", minutes(event.expires_in)),
    );
}

fn print_outcome<W: std::io::Write>(
    out: &mut W,
    target: &LoginTarget,
    outcome: &LoginOutcome,
    timeout: std::time::Duration,
) {
    let name = &target.name;
    match outcome {
        LoginOutcome::Success { key } => {
            say(out, &format!("Logged in. Credentials saved as '{key}'."));
            say(
                out,
                &format!(
                    "In the TUI press r in /mcps, or run `grok mcp doctor {name}` to check it."
                ),
            );
        }
        LoginOutcome::Expired => say(
            out,
            &format!(
                "Login expired after {} with no redirect. Run `grok mcp login {name}` again.",
                minutes(timeout)
            ),
        ),
        LoginOutcome::ExchangeFailed(message) => say(out, &format!("Login failed: {message}")),
        LoginOutcome::Denied(message) => say(out, &format!("Login was refused: {message}")),
        LoginOutcome::SetupFailed(message) => {
            say(out, &format!("Could not start the login: {message}"))
        }
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>' | '`'))
        .collect()
}

/// Feeds one input line to the attempt. `pending` holds earlier lines of a wrapped redirect.
async fn handle_line<W: std::io::Write>(
    out: &mut W,
    line: &str,
    pending: &mut String,
    state: &str,
    port: u16,
) {
    if line.trim().is_empty() && pending.is_empty() {
        return;
    }
    let combined = format!("{pending}{line}");
    // A fresh complete address on its own line beats a stale partial one.
    let (parsed, redirect) = match parse_pasted_redirect(&combined, port) {
        Ok(p) => (Ok(p), combined.clone()),
        Err(e) => match parse_pasted_redirect(line, port) {
            Ok(p) => (Ok(p), line.to_string()),
            Err(_) => (Err(e), combined.clone()),
        },
    };
    let to_submit = match parsed {
        Ok(p) => {
            pending.clear();
            p.url
        }
        Err(PasteError::Incomplete(what)) if pending.lines().count() < MAX_WRAPPED_LINES => {
            *pending = combined;
            say(
                out,
                &format!(
                    "That address is cut off (no `{what}` parameter). Paste the rest or the whole address again."
                ),
            );
            return;
        }
        Err(PasteError::OAuthError(_)) => {
            pending.clear();
            clean(&redirect)
        }
        Err(e) => {
            pending.clear();
            say(out, &format!("{e}. Paste the address again."));
            return;
        }
    };
    match submit_redirect(state, &to_submit).await {
        Ok(()) | Err(SubmitError::Denied(_) | SubmitError::ExchangeFailed(_)) => {}
        Err(SubmitError::AlreadyCompleted) => say(out, "This login already finished."),
        Err(e) => say(out, &format!("{e}. Paste the address again.")),
    }
}

/// Runs one login. Prints the URL, port and deadline to `out`, then accepts a pasted redirect
/// on each input line (or a wrapped redirect over several) while the loopback listener also waits.
/// A bad paste is explained and re-prompted without ending the attempt. Never prints codes or tokens.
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
    let timeout = opts.timeout;
    let mut login = {
        let target = target.clone();
        tokio::spawn(async move {
            login_mcp_server(&target.name, &target.url, target.byo.as_ref(), opts).await
        })
    };

    let mut lines = input.lines();
    let mut input_open = true;
    let mut attempt: Option<(String, u16)> = None;
    let mut pending = String::new();
    let outcome = loop {
        tokio::select! {
            done = &mut login => {
                break done.unwrap_or_else(|e| LoginOutcome::SetupFailed(format!("login task failed: {e}")));
            }
            Some(event) = event_rx.recv() => {
                print_banner(out, &target.name, &event);
                if let Some(state) = auth_url_state(&event.auth_url) {
                    attempt = Some((state, event.port));
                }
            }
            line = lines.next_line(), if input_open && attempt.is_some() => match line {
                Ok(Some(line)) => {
                    if let Some((state, port)) = &attempt {
                        handle_line(out, &line, &mut pending, state, *port).await;
                    }
                }
                Ok(None) | Err(_) => input_open = false,
            },
        }
    };
    print_outcome(out, target, &outcome, timeout);
    outcome
}
