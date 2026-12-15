//! Paste-back OAuth sign-in for an MCP server on the `/mcps` tab.
//!
//! Pressing `i` starts the shell's OAuth flow, which pushes `x.ai/mcp/auth_url` before it tries a browser.
//! This sub-form shows that authorize URL (wrapped, copyable over OSC 52) with a countdown, and takes the
//! `http://127.0.0.1:<port>/callback?...` address the user's browser lands on, which on a remote host
//! never reaches the loopback listener by itself. The pasted text carries the authorization code and
//! `state`, so it is never rendered or logged: only its origin and path are previewed.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use crate::clipboard::ClipboardDelivery;
use crate::theme::Theme;

/// Single source of truth for the sub-form's keys: the footer renders these and
/// [`McpAuthPasteState::handle_key`] must have an arm for each (see the consistency test).
pub const MCP_AUTH_PASTE_KEYS: &[(&str, &str)] = &[
    (MCP_AUTH_SUBMIT_KEY, "enter submit"),
    (MCP_AUTH_COPY_KEY, "ctrl-y copy url"),
    (MCP_AUTH_HIDE_KEY, "esc hide"),
];
pub const MCP_AUTH_SUBMIT_KEY: &str = "enter";
pub const MCP_AUTH_COPY_KEY: &str = "ctrl-y";
pub const MCP_AUTH_HIDE_KEY: &str = "esc";

/// Why the shell turned a pasted redirect down, as the pager acts on it.
pub use xai_grok_shell::extensions::mcp::McpAuthSubmitErrorKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthPastePhase {
    /// URL shown; waiting for the user to paste the redirect (or for a browser on this host to finish).
    AwaitingPaste,
    /// A pasted redirect is with the shell for the token exchange.
    Submitting,
    /// The token exchange succeeded; the shell is reconnecting the server.
    Connecting,
    /// Credentials stored under `key` and the server reconnected.
    Succeeded { key: Option<String> },
    /// The attempt's deadline passed; the user has to press `i` again.
    Expired,
    /// The attempt ended without credentials (denied consent, failed exchange, ...).
    Failed(String),
}

impl McpAuthPastePhase {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. } | Self::Expired | Self::Failed(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthPasteOutcome {
    Changed,
    Unchanged,
    /// Close the sub-form. A live attempt keeps running in the shell until its deadline.
    Hide,
    /// Copy [`McpAuthPasteState::authorize_url`] to the clipboard.
    Copy,
    /// Send the redirect to the shell (`x.ai/mcp/auth_submit`).
    Submit {
        server_name: String,
        redirect_url: PastedRedirectUrl,
    },
}

pub const EXPIRED_MESSAGE: &str =
    "This sign-in attempt expired. Press i on the server to start a new one.";

/// A pasted redirect URL on its way to the shell. Debug never prints it: it carries the code and `state`.
#[derive(Clone, PartialEq, Eq)]
pub struct PastedRedirectUrl(pub String);

impl std::fmt::Debug for PastedRedirectUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PastedRedirectUrl(<redacted>)")
    }
}

#[derive(Clone)]
pub struct McpAuthPasteState {
    pub server_name: String,
    pub authorize_url: String,
    pub callback_port: u16,
    pub deadline_unix_ms: u64,
    pub phase: McpAuthPastePhase,
    /// Why the last paste was turned down; the form stays open for another try.
    pub error: Option<String>,
    /// Result of the last copy attempt.
    pub copy_notice: Option<String>,
    /// Hidden with Esc while the attempt is still live; `i` shows it again.
    pub hidden: bool,
    /// Pasted redirect. Holds the code and `state`: never rendered, logged or Debug-printed.
    input: String,
    last_shown_secs: Option<u64>,
}

impl std::fmt::Debug for McpAuthPasteState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpAuthPasteState")
            .field("server_name", &self.server_name)
            .field("callback_port", &self.callback_port)
            .field("deadline_unix_ms", &self.deadline_unix_ms)
            .field("phase", &self.phase)
            .field("input_len", &self.input.len())
            .finish_non_exhaustive()
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `m:ss` for a countdown.
pub fn format_countdown(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

impl McpAuthPasteState {
    /// Build the form from an `x.ai/mcp/auth_url` push.
    pub fn from_notification(n: &xai_grok_shell::extensions::mcp::McpAuthUrlNotification) -> Self {
        Self {
            server_name: n.server_name.clone(),
            authorize_url: n.authorize_url.clone(),
            callback_port: n.callback_port,
            deadline_unix_ms: n.deadline_unix_ms,
            phase: McpAuthPastePhase::AwaitingPaste,
            error: None,
            copy_notice: None,
            hidden: false,
            input: String::new(),
            last_shown_secs: None,
        }
    }

    pub fn remaining_secs(&self, now_ms: u64) -> u64 {
        self.deadline_unix_ms.saturating_sub(now_ms).div_ceil(1000)
    }

    pub fn has_input(&self) -> bool {
        !self.input.is_empty()
    }

    /// Origin and path of the paste, never its query: the query holds the code and `state`.
    pub fn input_preview(&self) -> Option<String> {
        if self.input.is_empty() {
            return None;
        }
        match url::Url::parse(&self.input) {
            Ok(u) => Some(format!(
                "{}://{}{}{} ({} chars)",
                u.scheme(),
                u.host_str().unwrap_or("?"),
                u.port().map(|p| format!(":{p}")).unwrap_or_default(),
                u.path(),
                self.input.chars().count()
            )),
            Err(_) => Some(format!("({} chars pasted)", self.input.chars().count())),
        }
    }

    /// Bracketed paste. Whitespace is dropped so a URL copied across wrapped terminal lines still parses.
    pub fn apply_paste(&mut self, text: &str) -> bool {
        if self.phase != McpAuthPastePhase::AwaitingPaste {
            return false;
        }
        self.input
            .extend(text.chars().filter(|c| !c.is_whitespace()));
        self.error = None;
        true
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> McpAuthPasteOutcome {
        if key.code == KeyCode::Esc {
            return McpAuthPasteOutcome::Hide;
        }
        if key.code == KeyCode::Char('y') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return McpAuthPasteOutcome::Copy;
        }
        match self.phase {
            McpAuthPastePhase::AwaitingPaste => {}
            ref p if p.is_terminal() && key.code == KeyCode::Enter => {
                return McpAuthPasteOutcome::Hide;
            }
            _ => return McpAuthPasteOutcome::Unchanged,
        }
        match key.code {
            KeyCode::Enter => match validate_redirect(&self.input, self.callback_port) {
                Ok(redirect_url) => {
                    self.input.clear();
                    self.error = None;
                    self.phase = McpAuthPastePhase::Submitting;
                    McpAuthPasteOutcome::Submit {
                        server_name: self.server_name.clone(),
                        redirect_url: PastedRedirectUrl(redirect_url),
                    }
                }
                Err(msg) => {
                    self.input.clear();
                    self.error = Some(msg);
                    McpAuthPasteOutcome::Changed
                }
            },
            KeyCode::Backspace => {
                if self.input.pop().is_some() {
                    McpAuthPasteOutcome::Changed
                } else {
                    McpAuthPasteOutcome::Unchanged
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.clear();
                McpAuthPasteOutcome::Changed
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_whitespace() =>
            {
                self.input.push(c);
                self.error = None;
                McpAuthPasteOutcome::Changed
            }
            _ => McpAuthPasteOutcome::Unchanged,
        }
    }

    pub fn note_copy(&mut self, delivery: ClipboardDelivery) {
        self.copy_notice = Some(
            match delivery {
                ClipboardDelivery::Confirmed => "Copied the sign-in URL.",
                ClipboardDelivery::Unverified => {
                    "Sent the URL to your terminal clipboard (OSC 52). If it did not arrive, select the URL text."
                }
                ClipboardDelivery::Failed => "Copy failed. Select the URL text instead.",
            }
            .to_string(),
        );
    }

    /// Result of `x.ai/mcp/auth_submit`. A bad paste keeps the form open for another try.
    pub fn apply_submit_result(&mut self, result: Result<(), (McpAuthSubmitErrorKind, String)>) {
        if self.phase.is_terminal() {
            return;
        }
        match result {
            Ok(()) => {
                self.error = None;
                self.phase = McpAuthPastePhase::Connecting;
            }
            Err((kind, message)) => match kind {
                McpAuthSubmitErrorKind::InvalidRedirect
                | McpAuthSubmitErrorKind::UnknownAttempt => {
                    self.phase = McpAuthPastePhase::AwaitingPaste;
                    self.error = Some(message);
                }
                McpAuthSubmitErrorKind::AlreadyCompleted => {
                    self.error = None;
                    self.phase = McpAuthPastePhase::Connecting;
                }
                McpAuthSubmitErrorKind::Expired => {
                    self.error = None;
                    self.phase = McpAuthPastePhase::Expired;
                }
                McpAuthSubmitErrorKind::Denied
                | McpAuthSubmitErrorKind::ExchangeFailed
                | McpAuthSubmitErrorKind::UnknownServer
                | McpAuthSubmitErrorKind::Other => {
                    self.error = None;
                    self.phase = McpAuthPastePhase::Failed(message);
                }
            },
        }
    }

    /// Result of the `x.ai/mcp/auth_trigger` call that started this attempt.
    pub fn apply_trigger_result(
        &mut self,
        result: &Result<crate::app::actions::McpAuthTriggerOutcome, String>,
    ) {
        use crate::app::actions::McpAuthTriggerOutcome;
        self.error = None;
        self.phase = match result {
            Ok(McpAuthTriggerOutcome::Authenticated { key }) => {
                McpAuthPastePhase::Succeeded { key: key.clone() }
            }
            Ok(McpAuthTriggerOutcome::Expired) => McpAuthPastePhase::Expired,
            Ok(McpAuthTriggerOutcome::SetupRequired(_)) => {
                McpAuthPastePhase::Failed("This server needs setup first.".to_string())
            }
            Err(e) => McpAuthPastePhase::Failed(e.clone()),
        };
        self.input.clear();
    }

    /// Per-tick countdown. Returns true when the visible state changed (a new second, or expiry).
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if matches!(
            self.phase,
            McpAuthPastePhase::AwaitingPaste | McpAuthPastePhase::Submitting
        ) && now_ms >= self.deadline_unix_ms
        {
            self.phase = McpAuthPastePhase::Expired;
            self.input.clear();
            self.error = None;
            return true;
        }
        let secs = self.remaining_secs(now_ms);
        let changed = self.last_shown_secs != Some(secs);
        self.last_shown_secs = Some(secs);
        changed && !self.phase.is_terminal()
    }

    /// Label for the row's in-flight badge.
    pub fn pending_label(&self, now_ms: u64) -> String {
        format!(
            "authenticating... {} left",
            format_countdown(self.remaining_secs(now_ms))
        )
    }

    /// One-line status under the paste field.
    pub fn status_line(&self, now_ms: u64) -> (String, StatusTone) {
        match &self.phase {
            McpAuthPastePhase::AwaitingPaste => match &self.error {
                Some(e) => (e.clone(), StatusTone::Error),
                None => (
                    format!(
                        "Expires in {}. A browser on this machine can also finish it.",
                        format_countdown(self.remaining_secs(now_ms))
                    ),
                    StatusTone::Muted,
                ),
            },
            McpAuthPastePhase::Submitting => {
                ("Exchanging the code...".to_string(), StatusTone::Muted)
            }
            McpAuthPastePhase::Connecting => {
                ("Signed in. Connecting...".to_string(), StatusTone::Muted)
            }
            McpAuthPastePhase::Succeeded { key } => (
                match key {
                    Some(k) => format!("Signed in. Credentials saved as {k}."),
                    None => "Signed in.".to_string(),
                },
                StatusTone::Success,
            ),
            McpAuthPastePhase::Expired => (EXPIRED_MESSAGE.to_string(), StatusTone::Error),
            McpAuthPastePhase::Failed(msg) => (format!("Sign-in failed: {msg}"), StatusTone::Error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Muted,
    Success,
    Error,
}

/// Local shape check before a round trip. The shell re-parses and owns the real check (state match, exchange).
/// Messages never quote the pasted text.
pub fn validate_redirect(input: &str, callback_port: u16) -> Result<String, String> {
    let trimmed: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let expected = format!("http://127.0.0.1:{callback_port}/callback?...");
    if trimmed.is_empty() {
        return Err(format!(
            "Paste the address your browser landed on ({expected})."
        ));
    }
    let Ok(url) = url::Url::parse(&trimmed) else {
        return Err(format!(
            "That is not a URL. Paste the full address ({expected})."
        ));
    };
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if url.scheme() != "http" || !loopback {
        return Err(format!(
            "That is not the callback address. Paste the one that starts with {expected}"
        ));
    }
    if url.port() != Some(callback_port) {
        return Err(format!(
            "That address is for another sign-in attempt (port {}). This one waits on port {callback_port}.",
            url.port()
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        ));
    }
    let has = |k: &str| url.query_pairs().any(|(name, _)| name == k);
    if !has("code") && !has("error") {
        return Err("That address has no authorization code. Approve in the browser first, then paste the address it lands on.".to_string());
    }
    Ok(trimmed)
}

/// Hard-wrap `text` into rows of at most `width` chars with no indent or decoration, so a native
/// terminal selection of the rows reassembles the URL (paste drops the line breaks).
pub fn wrap_url(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

fn put(buf: &mut Buffer, x: u16, y: u16, w: u16, text: &str, style: Style) {
    let clipped: String = text.chars().take(w as usize).collect();
    buf.set_string(x, y, clipped, style);
}

pub fn render_mcp_auth_paste(
    buf: &mut Buffer,
    area: Rect,
    state: &McpAuthPasteState,
    theme: &Theme,
    now_ms: u64,
) {
    if area.height < 8 || area.width < 24 {
        return;
    }
    let x = area.x + 2;
    let w = area.width.saturating_sub(4);
    let bottom = area.y + area.height;
    let base = Style::default().bg(theme.bg_base);
    let muted = base.fg(theme.gray);
    let mut y = area.y;
    put(
        buf,
        x,
        y,
        w,
        &format!("{} · Sign in", state.server_name),
        base.fg(theme.accent_user).add_modifier(Modifier::BOLD),
    );
    y += 1;
    for line in textwrap::wrap(
        "Open this URL in a browser (any machine), approve, then paste the address the browser lands on. That page failing to load is expected.",
        w as usize,
    ) {
        if y >= bottom {
            return;
        }
        put(buf, x, y, w, &line, muted);
        y += 1;
    }
    y += 1;
    // Rows reserved below the URL: blank, paste field, status, copy notice.
    let reserved = 4u16;
    let url_rows = wrap_url(&state.authorize_url, w as usize);
    let room = bottom.saturating_sub(y).saturating_sub(reserved) as usize;
    let truncated = url_rows.len() > room;
    for (i, row) in url_rows.iter().take(room).enumerate() {
        let text = if truncated && i + 1 == room {
            "… (ctrl-y copies the full URL)"
        } else {
            row.as_str()
        };
        put(buf, x, y, w, text, base.fg(theme.text_primary));
        y += 1;
    }
    y += 1;
    if y >= bottom {
        return;
    }
    let field = match state.input_preview() {
        Some(p) => format!("Redirect: {p}"),
        None => format!(
            "Redirect: paste http://127.0.0.1:{}/callback?... here",
            state.callback_port
        ),
    };
    let field_style = if state.has_input() {
        base.fg(theme.text_primary)
    } else {
        muted
    };
    put(buf, x, y, w, &field, field_style);
    y += 1;
    if y >= bottom {
        return;
    }
    let (status, tone) = state.status_line(now_ms);
    let tone_style = match tone {
        StatusTone::Muted => muted,
        StatusTone::Success => base.fg(theme.accent_success),
        StatusTone::Error => base.fg(theme.accent_error),
    };
    put(buf, x, y, w, &status, tone_style);
    y += 1;
    if y < bottom
        && let Some(ref note) = state.copy_notice
    {
        put(buf, x, y, w, note, muted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::actions::McpAuthTriggerOutcome;
    use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab, render_extensions_modal};
    use xai_grok_shell::extensions::mcp::McpAuthUrlNotification;

    const NOW: u64 = 1_765_000_000_000;
    const URL: &str = "https://mcp.example.com/authorize?response_type=code&client_id=grok-cli-0123456789&redirect_uri=http%3A%2F%2F127.0.0.1%3A41234%2Fcallback&scope=read%20write%20offline_access&state=s1-0123456789abcdef&code_challenge=Zq3x1yV0b7mN4kP2rT8wE6uI9oA5sD1fG3hJ7kL0&code_challenge_method=S256";
    const GOOD: &str = "http://127.0.0.1:41234/callback?code=SECRETCODE&state=SECRETSTATE";

    fn form() -> McpAuthPasteState {
        McpAuthPasteState::from_notification(&McpAuthUrlNotification {
            session_id: "s".into(),
            server_name: "docs".into(),
            authorize_url: URL.into(),
            callback_port: 41234,
            deadline_unix_ms: NOW + 581_000,
        })
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c))
    }
    fn docs() -> String {
        "docs".to_string()
    }

    // ── state machine ──

    #[test]
    fn steps_first_then_paste_submits_then_checking_then_connected() {
        let mut f = form();
        assert_eq!(f.phase, McpAuthPastePhase::Waiting);
        assert!(f.apply_paste("http://127.0.0.1:41234/callback?code=SECRET\nCODE&state=SECRETSTATE\r\n  "));
        assert!(!format!("{f:?}").contains("SECRET"));
        assert_eq!(
            f.handle_key(&key(KeyCode::Enter)),
            McpAuthPasteOutcome::Submit { server_name: docs(), redirect_url: PastedRedirectUrl(GOOD.into()) }
        );
        assert!(!format!("{:?}", PastedRedirectUrl(GOOD.into())).contains("SECRET"));
        assert_eq!(f.phase, McpAuthPastePhase::Checking);
        f.apply_submit_result(Ok(()));
        assert_eq!(f.phase, McpAuthPastePhase::Checking, "connected only after the final word (P2)");
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Authenticated { key: Some("docs:https://mcp.example.com/mcp".into()) }));
        assert!(f.phase.is_success());
        assert_eq!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Close);
    }

    #[test]
    fn letters_act_only_while_nothing_is_pasted() {
        let mut f = form();
        assert_eq!(f.handle_key(&ch('c')), McpAuthPasteOutcome::Copy);
        assert_eq!(f.handle_key(&ch('l')), McpAuthPasteOutcome::Changed);
        assert!(f.show_link);
        // A terminal without bracketed paste types the address; it starts with "h", then letters are text.
        for c in "http://127.0.0.1:41234/callback?code=rcl&state=s".chars() {
            f.handle_key(&ch(c));
        }
        assert!(f.has_input());
        assert!(f.show_link, "the l inside the address did not toggle the link");
        assert!(matches!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Submit { .. }));
    }

    #[test]
    fn esc_cancels_a_live_attempt_hides_while_checking_and_closes_a_finished_one() {
        let mut f = form();
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Cancel { server_name: docs() });
        f.phase = McpAuthPastePhase::Checking;
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Hide, "never abort an exchange halfway");
        f.phase = McpAuthPastePhase::Problem(LoginNotice::Cancelled);
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Cancel { server_name: docs() });
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired));
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Close);
        f.phase = McpAuthPastePhase::AlreadySignedIn;
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Close);
    }

    #[test]
    fn esc_clears_a_half_done_paste_before_it_cancels() {
        let mut f = form();
        f.apply_paste("http://127.0.0.1:41234/call");
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Changed);
        assert!(!f.has_input());
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Cancel { server_name: docs() });
    }

    #[test]
    fn r_restarts_from_problems_and_waiting_but_not_while_checking() {
        let mut f = form();
        f.phase = McpAuthPastePhase::Checking;
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::Unchanged);
        // The attempt already reported: restart at once.
        let mut f = form();
        assert!(!f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired)));
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::Restart { server_name: docs() });
        assert_eq!(f.phase, McpAuthPastePhase::Restarting);
        // Expired on the local clock while the old attempt is still out: stop it, and its final word starts the
        // new one. That stale word never shows.
        let mut f = form();
        f.tick(NOW + 600_000);
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::CancelForRestart { server_name: docs() });
        assert_eq!(f.phase, McpAuthPastePhase::Restarting);
        assert!(f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Cancelled)));
        assert_eq!(f.phase, McpAuthPastePhase::Restarting);
    }

    #[test]
    fn countdown_ticks_and_expiry_says_press_r() {
        let mut f = form();
        assert!(f.tick(NOW));
        assert!(!f.tick(NOW + 100));
        assert!(f.tick(NOW + 581_000));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::TookTooLong));
        assert!(!f.apply_paste(GOOD));
        assert_eq!(f.pending_label(NOW), "authenticating... 9:41 left");
    }

    #[test]
    fn copy_notice_reports_each_delivery() {
        let mut f = form();
        f.note_copy(ClipboardDelivery::Confirmed);
        assert_eq!(f.copy_notice, Some("Link copied."));
        f.note_copy(ClipboardDelivery::Unverified);
        assert!(f.copy_notice.unwrap().contains("Press l"));
        f.note_copy(ClipboardDelivery::Failed);
        assert!(f.copy_notice.unwrap().starts_with("Couldn't copy"));
    }

    /// Every footer entry is handled in the state whose footer shows it.
    #[test]
    fn auth_paste_keys_match_handler() {
        for (id, label) in MCP_AUTH_PASTE_KEYS {
            let mut f = form();
            let ev = match *id {
                KEY_SEND => {
                    f.apply_paste(GOOD);
                    key(KeyCode::Enter)
                }
                KEY_COPY => ch('c'),
                KEY_LINK => ch('l'),
                KEY_LINK_HIDE => {
                    f.show_link = true;
                    ch('l')
                }
                KEY_CLEAR => {
                    f.apply_paste("http://127.0.0.1");
                    key(KeyCode::Esc)
                }
                KEY_RESTART => {
                    f.phase = McpAuthPastePhase::Problem(LoginNotice::Cancelled);
                    ch('r')
                }
                KEY_CANCEL => key(KeyCode::Esc),
                KEY_HIDE => {
                    f.phase = McpAuthPastePhase::Checking;
                    key(KeyCode::Esc)
                }
                KEY_CLOSE_ESC => {
                    f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired));
                    key(KeyCode::Esc)
                }
                KEY_CLOSE_ENTER => {
                    f.phase = McpAuthPastePhase::AlreadySignedIn;
                    key(KeyCode::Enter)
                }
                other => panic!("footer key {other} ({label}) has no test mapping"),
            };
            assert!(f.footer_keys().contains(label), "{label} not in the footer of its own state");
            let out = f.handle_key(&ev);
            assert_ne!(out, McpAuthPasteOutcome::Unchanged, "footer key {id} ({label}) is not handled");
        }
    }

    // ── the outcome table: one row per formal outcome (HANDOFF-formal-oauth-race P1-P7, P3b, P4b) ──

    #[derive(Debug, Clone, Copy)]
    enum Input {
        Local(&'static str),
        Shell(McpAuthSubmitErrorKind),
        Trigger(&'static str),
    }

    /// (formal property or witness, what happens, what the user reads, the box state after)
    const OUTCOMES: &[(&str, Input, LoginNotice, &str)] = &[
        ("P4b local: not a web address", Input::Local("not a url"), LoginNotice::NotAnAddress, "waiting"),
        ("P4b local: the sign-in page itself", Input::Local("https://mcp.example.com/authorize?state=s1"), LoginNotice::SignInPage, "waiting"),
        ("P4b local: another attempt's listener", Input::Local("http://127.0.0.1:9999/callback?code=c&state=s"), LoginNotice::OlderAttempt, "waiting"),
        ("P4a/P4b: wrong state never claims the attempt", Input::Shell(McpAuthSubmitErrorKind::UnknownAttempt), LoginNotice::OlderAttempt, "waiting"),
        ("P4b: malformed result keeps the attempt", Input::Shell(McpAuthSubmitErrorKind::InvalidRedirect), LoginNotice::NotAnAddress, "waiting"),
        ("P1/P3b: a valid non-winner is already completed", Input::Shell(McpAuthSubmitErrorKind::AlreadyCompleted), LoginNotice::AlreadySignedIn, "success"),
        ("STCHKERR: a refusal with the right state ends it", Input::Shell(McpAuthSubmitErrorKind::Denied), LoginNotice::Cancelled, "problem"),
        ("P7: exchange failed, the attempt reports it", Input::Shell(McpAuthSubmitErrorKind::ExchangeFailed), LoginNotice::CouldNotFinish, "problem"),
        ("P5/P6: the deadline ends a hung exchange", Input::Shell(McpAuthSubmitErrorKind::Expired), LoginNotice::TookTooLong, "problem"),
        ("W_Timeout/P7: the attempt expired", Input::Trigger("expired"), LoginNotice::TookTooLong, "problem"),
        ("P7: the attempt failed without tokens", Input::Trigger("failed"), LoginNotice::CouldNotFinish, "problem"),
    ];

    #[test]
    fn outcome_table_maps_one_to_one() {
        let mut seen = std::collections::HashSet::new();
        for (property, input, notice, after) in OUTCOMES {
            let mut f = form();
            match *input {
                Input::Local(text) => {
                    f.apply_paste(text);
                    f.handle_key(&key(KeyCode::Enter));
                }
                Input::Shell(kind) => {
                    f.phase = McpAuthPastePhase::Checking;
                    f.apply_submit_result(Err((kind, "upstream detail".into())));
                }
                Input::Trigger("expired") => {
                    f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired));
                }
                Input::Trigger(_) => {
                    f.apply_trigger_result(&Err("token endpoint said no".into()));
                }
            }
            let shown = match &f.phase {
                McpAuthPastePhase::Waiting => f.notice,
                McpAuthPastePhase::AlreadySignedIn => Some(LoginNotice::AlreadySignedIn),
                McpAuthPastePhase::Problem(n) => Some(*n),
                _ => None,
            };
            assert_eq!(shown, Some(*notice), "{property}");
            let state = match f.phase {
                McpAuthPastePhase::Waiting => "waiting",
                ref p if p.is_success() => "success",
                McpAuthPastePhase::Problem(_) => "problem",
                _ => "other",
            };
            assert_eq!(state, *after, "{property}");
            seen.insert(*notice);
        }
        // P2: connected only after the final word.
        let mut f = form();
        f.phase = McpAuthPastePhase::Checking;
        f.apply_submit_result(Ok(()));
        assert_eq!(f.phase, McpAuthPastePhase::Checking);
        // W_Callback: the browser on this machine wins while the box is open; it flips to connected by itself.
        let mut f = form();
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Authenticated { key: None }));
        assert_eq!(f.phase, McpAuthPastePhase::Connected { key: None });
        for kind in [
            McpAuthSubmitErrorKind::InvalidRedirect,
            McpAuthSubmitErrorKind::UnknownAttempt,
            McpAuthSubmitErrorKind::AlreadyCompleted,
            McpAuthSubmitErrorKind::Expired,
            McpAuthSubmitErrorKind::Denied,
            McpAuthSubmitErrorKind::ExchangeFailed,
        ] {
            assert!(
                OUTCOMES.iter().any(|(_, i, _, _)| matches!(i, Input::Shell(k) if *k == kind)),
                "{kind:?} has no row"
            );
        }
        assert!(seen.len() >= 7);
    }

    // ── every state on one 80x24 screen ──

    fn states() -> Vec<(&'static str, McpAuthPasteState)> {
        let mut v = vec![("01-waiting", form())];
        let mut f = form();
        f.apply_paste(GOOD);
        v.push(("02-pasted", f));
        for (name, n) in [
            ("03-nothing-pasted", LoginNotice::NothingPasted),
            ("04-not-an-address", LoginNotice::NotAnAddress),
            ("05-sign-in-page", LoginNotice::SignInPage),
            ("06-older-attempt", LoginNotice::OlderAttempt),
        ] {
            let mut f = form();
            f.notice = Some(n);
            v.push((name, f));
        }
        let mut f = form();
        f.show_link = true;
        v.push(("07-link-shown", f));
        let mut f = form();
        f.note_copy(ClipboardDelivery::Unverified);
        v.push(("08-link-copied-unverified", f));
        let mut f = form();
        f.phase = McpAuthPastePhase::Checking;
        v.push(("09-checking", f));
        let mut f = form();
        f.phase = McpAuthPastePhase::Connected { key: Some("docs:https://mcp.example.com/mcp".into()) };
        v.push(("10-connected", f));
        let mut f = form();
        f.phase = McpAuthPastePhase::AlreadySignedIn;
        v.push(("11-already-signed-in", f));
        for (name, n) in [
            ("12-cancelled", LoginNotice::Cancelled),
            ("13-took-too-long", LoginNotice::TookTooLong),
            ("14-could-not-finish", LoginNotice::CouldNotFinish),
            ("15-could-not-start", LoginNotice::CouldNotStart),
        ] {
            let mut f = form();
            f.phase = McpAuthPastePhase::Problem(n);
            v.push((name, f));
        }
        let mut f = form();
        f.phase = McpAuthPastePhase::Problem(LoginNotice::CouldNotFinish);
        f.detail = Some("token endpoint returned 400 invalid_grant".into());
        f.show_link = true;
        v.push(("16-could-not-finish-details", f));
        let mut f = form();
        f.phase = McpAuthPastePhase::Restarting;
        v.push(("17-getting-a-new-link", f));
        v
    }

    fn screen(f: &McpAuthPasteState) -> (Vec<String>, (u16, u16)) {
        FROZEN_NOW_MS.with(|c| c.set(Some(NOW)));
        LAST_RENDER.with(|c| c.set(None));
        let mut modal = ExtensionsModalState::new(ExtensionsTab::McpServers);
        modal.mcps_data = crate::views::extensions_modal::TabDataState::Loaded(Vec::new());
        modal.pending_action = Some(f.pending_label(NOW));
        modal.mcp_auth = Some(f.clone());
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        render_extensions_modal(&mut buf, area, &mut modal, None, false, 0);
        let rows = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()).unwrap_or_default())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        let layout = LAST_RENDER.with(|c| c.get()).expect("the box rendered at 80x24");
        FROZEN_NOW_MS.with(|c| c.set(None));
        (rows, layout)
    }

    #[test]
    fn every_state_fits_one_80x24_screen_unclipped() {
        let mut gallery = String::new();
        for (name, f) in states() {
            let (rows, (w, h)) = screen(&f);
            let lines = f.lines(w as usize, NOW);
            assert!(
                lines.len() <= h as usize,
                "{name}: {} lines in a {h}-row box\n{}",
                lines.len(),
                rows.join("\n")
            );
            for (line, _) in &lines {
                assert!(line.chars().count() <= w as usize, "{name}: line wider than {w}: {line}");
                let needle = line.trim();
                if needle.is_empty() {
                    continue;
                }
                assert!(
                    rows.iter().any(|r| r.contains(needle)),
                    "{name}: line not shown whole: {needle:?}\n{}",
                    rows.join("\n")
                );
            }
            for label in f.footer_keys() {
                assert!(rows.iter().any(|r| r.contains(label)), "{name}: footer key {label:?} missing\n{}", rows.join("\n"));
            }
            let text = rows.join("\n");
            assert!(!text.contains("SECRET"), "{name}: the paste leaked\n{text}");
            assert!(!text.contains("… press c to copy the full link"), "{name}: clipped\n{text}");
            insta::assert_snapshot!(format!("mcp_auth_80x24_{name}"), text);
            gallery.push_str(&format!("── {name} ──\n{text}\n\n"));
        }
        if let Ok(path) = std::env::var("GROK_MCP_AUTH_GALLERY") {
            std::fs::write(path, gallery).expect("write the state gallery");
        }
    }

    #[test]
    fn copy_is_short_plain_and_marked() {
        for step in [copy::STEP_1, copy::STEP_2, copy::STEP_3, copy::STEP_4, NO_BROWSER_HINT] {
            assert!(step.chars().count() <= 72, "too long for one line: {step}");
        }
        use LoginNotice::*;
        for n in [NothingPasted, NotAnAddress, SignInPage, Cancelled, OlderAttempt, AlreadySignedIn, TookTooLong, CouldNotFinish, CouldNotStart] {
            let t = n.text();
            if n.is_success() {
                assert!(t.contains('✓'), "{n:?}: {t}");
            } else {
                assert!(t.starts_with("✗ "), "{n:?}: {t}");
            }
        }
        for (name, f) in states() {
            for (line, tone) in f.lines(76, NOW) {
                if tone == Tone::Link || line.starts_with("Details:") {
                    continue;
                }
                let lower = line.to_lowercase();
                for word in ["redirect", "callback", "oauth", "state"] {
                    assert!(!lower.contains(word), "{name}: {word:?} in {line:?}");
                }
            }
        }
    }

    #[test]
    fn url_wraps_into_rows_that_rejoin() {
        let rows = wrap_url(URL, 30);
        assert!(rows.iter().all(|r| r.chars().count() <= 30));
        assert_eq!(rows.concat(), URL);
    }
}
