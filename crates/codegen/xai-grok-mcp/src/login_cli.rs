//! Terminal driver for `grok mcp login <name>`: prints the authorize URL, reads pasted redirects from an
//! input stream, and reports the typed outcome in plain text. Generic over the streams so the real
//! stdin/stdout and a test harness use the same code.

use tokio::io::AsyncBufRead;

use crate::oauth::{LoginOpts, LoginOutcome};
use crate::oauth_config::McpOAuthConfig;

/// The server to log in to, already resolved from configuration.
#[derive(Clone)]
pub struct LoginTarget {
    pub name: String,
    pub url: String,
    pub byo: Option<McpOAuthConfig>,
}

/// Runs one login. Prints the URL, port and deadline to `out`, then accepts a pasted redirect
/// on each input line (or a wrapped redirect over several) while the loopback listener also waits.
/// A bad paste is explained and re-prompted without ending the attempt. Never prints codes or tokens.
pub async fn run_cli_login<R, W>(
    target: &LoginTarget,
    opts: LoginOpts,
    input: R,
    out: &mut W,
) -> LoginOutcome
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: std::io::Write + Send,
{
    let _ = (target, opts, input, out);
    todo!("run_cli_login")
}
