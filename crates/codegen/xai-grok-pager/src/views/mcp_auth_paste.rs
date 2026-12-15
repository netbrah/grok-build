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
    use xai_grok_shell::extensions::mcp::McpAuthUrlNotification;

    const URL: &str = "https://mcp.example.com/authorize?response_type=code&client_id=c1&redirect_uri=http%3A%2F%2F127.0.0.1%3A41234%2Fcallback&state=s1&code_challenge=x";
    const GOOD: &str = "http://127.0.0.1:41234/callback?code=SECRETCODE&state=SECRETSTATE";

    fn form() -> McpAuthPasteState {
        McpAuthPasteState::from_notification(&McpAuthUrlNotification {
            session_id: "s".into(),
            server_name: "docs".into(),
            authorize_url: URL.into(),
            callback_port: 41234,
            deadline_unix_ms: 1_000_000,
        })
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn url_ready_opens_awaiting_paste_with_countdown() {
        let f = form();
        assert_eq!(f.phase, McpAuthPastePhase::AwaitingPaste);
        assert_eq!(f.remaining_secs(1_000_000 - 581_000), 581);
        assert_eq!(
            f.pending_label(1_000_000 - 581_000),
            "authenticating... 9:41 left"
        );
        let (status, tone) = f.status_line(1_000_000 - 61_000);
        assert!(status.contains("1:01"), "{status}");
        assert_eq!(tone, StatusTone::Muted);
    }

    #[test]
    fn bad_paste_stays_open_and_never_echoes_the_input() {
        let mut f = form();
        assert!(f.apply_paste("http://127.0.0.1:9999/callback?code=SECRETCODE&state=SECRETSTATE"));
        assert_eq!(
            f.handle_key(&key(KeyCode::Enter)),
            McpAuthPasteOutcome::Changed
        );
        assert_eq!(f.phase, McpAuthPastePhase::AwaitingPaste);
        let err = f.error.clone().expect("bad paste error");
        assert!(err.contains("41234"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
        assert!(!f.has_input(), "a rejected paste is cleared");
        assert!(f.apply_paste("not a url"));
        assert_eq!(
            f.handle_key(&key(KeyCode::Enter)),
            McpAuthPasteOutcome::Changed
        );
        assert!(f.error.is_some());
        assert!(f.apply_paste("http://127.0.0.1:41234/callback?state=SECRETSTATE"));
        assert_eq!(
            f.handle_key(&key(KeyCode::Enter)),
            McpAuthPasteOutcome::Changed
        );
        assert!(
            f.error
                .as_deref()
                .unwrap()
                .contains("no authorization code")
        );
    }

    #[test]
    fn good_paste_submits_then_success_shows_the_key() {
        let mut f = form();
        // Split across wrapped lines, as a terminal selection often delivers it.
        assert!(
            f.apply_paste("http://127.0.0.1:41234/callback?code=SECRET\nCODE&state=SECRETSTATE\n")
        );
        let preview = f.input_preview().unwrap();
        assert!(
            preview.starts_with("http://127.0.0.1:41234/callback"),
            "{preview}"
        );
        assert!(!preview.contains("SECRET"), "{preview}");
        assert!(!format!("{f:?}").contains("SECRET"));
        assert!(!format!("{:?}", PastedRedirectUrl(GOOD.into())).contains("SECRET"));
        let out = f.handle_key(&key(KeyCode::Enter));
        assert_eq!(
            out,
            McpAuthPasteOutcome::Submit {
                server_name: "docs".into(),
                redirect_url: PastedRedirectUrl(GOOD.into()),
            }
        );
        assert_eq!(f.phase, McpAuthPastePhase::Submitting);
        assert!(!f.has_input());
        // Typing while submitting is ignored.
        assert_eq!(
            f.handle_key(&key(KeyCode::Char('a'))),
            McpAuthPasteOutcome::Unchanged
        );
        f.apply_submit_result(Ok(()));
        assert_eq!(f.phase, McpAuthPastePhase::Connecting);
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Authenticated {
            key: Some("docs:https://mcp.example.com/mcp".into()),
        }));
        assert_eq!(
            f.phase,
            McpAuthPastePhase::Succeeded {
                key: Some("docs:https://mcp.example.com/mcp".into())
            }
        );
        let (status, tone) = f.status_line(0);
        assert!(
            status.contains("docs:https://mcp.example.com/mcp"),
            "{status}"
        );
        assert_eq!(tone, StatusTone::Success);
        assert_eq!(
            f.handle_key(&key(KeyCode::Enter)),
            McpAuthPasteOutcome::Hide
        );
    }

    #[test]
    fn shell_rejection_of_a_paste_keeps_the_form_open() {
        let mut f = form();
        f.apply_paste(GOOD);
        assert!(matches!(
            f.handle_key(&key(KeyCode::Enter)),
            McpAuthPasteOutcome::Submit { .. }
        ));
        f.apply_submit_result(Err((
            McpAuthSubmitErrorKind::UnknownAttempt,
            "That address belongs to a different sign-in attempt.".into(),
        )));
        assert_eq!(f.phase, McpAuthPastePhase::AwaitingPaste);
        assert!(f.error.is_some());
        assert!(f.apply_paste(GOOD), "the form takes another paste");
    }

    #[test]
    fn already_completed_moves_on_and_denied_fails() {
        let mut f = form();
        f.phase = McpAuthPastePhase::Submitting;
        f.apply_submit_result(Err((
            McpAuthSubmitErrorKind::AlreadyCompleted,
            "done".into(),
        )));
        assert_eq!(f.phase, McpAuthPastePhase::Connecting);
        let mut f = form();
        f.phase = McpAuthPastePhase::Submitting;
        f.apply_submit_result(Err((
            McpAuthSubmitErrorKind::Denied,
            "access_denied".into(),
        )));
        assert_eq!(f.phase, McpAuthPastePhase::Failed("access_denied".into()));
    }

    #[test]
    fn expiry_by_deadline_by_shell_and_by_trigger_says_press_i_again() {
        let mut f = form();
        assert!(f.tick(999_000));
        assert!(!f.tick(999_100), "same second, no redraw");
        assert!(f.tick(1_000_000));
        assert_eq!(f.phase, McpAuthPastePhase::Expired);
        assert!(f.status_line(1_000_000).0.contains("Press i"));
        assert!(!f.apply_paste(GOOD), "an expired form takes no paste");

        let mut f = form();
        f.phase = McpAuthPastePhase::Submitting;
        f.apply_submit_result(Err((McpAuthSubmitErrorKind::Expired, "expired".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Expired);

        let mut f = form();
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired));
        assert_eq!(f.phase, McpAuthPastePhase::Expired);
        assert_eq!(f.status_line(0).0, EXPIRED_MESSAGE);
    }

    #[test]
    fn copy_and_hide_keys_work_in_every_phase() {
        let mut f = form();
        assert_eq!(f.handle_key(&ctrl('y')), McpAuthPasteOutcome::Copy);
        f.note_copy(ClipboardDelivery::Unverified);
        assert!(f.copy_notice.as_deref().unwrap().contains("OSC 52"));
        f.phase = McpAuthPastePhase::Expired;
        assert_eq!(f.handle_key(&ctrl('y')), McpAuthPasteOutcome::Copy);
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Hide);
    }

    /// Every footer key in [`MCP_AUTH_PASTE_KEYS`] has a handler arm.
    #[test]
    fn auth_paste_keys_match_handler() {
        for (k, label) in MCP_AUTH_PASTE_KEYS {
            let mut f = form();
            f.apply_paste(GOOD);
            let ev = match *k {
                MCP_AUTH_SUBMIT_KEY => key(KeyCode::Enter),
                MCP_AUTH_COPY_KEY => ctrl('y'),
                MCP_AUTH_HIDE_KEY => key(KeyCode::Esc),
                other => panic!("footer key {other} ({label}) has no test mapping"),
            };
            let out = f.handle_key(&ev);
            assert!(
                !matches!(
                    out,
                    McpAuthPasteOutcome::Unchanged | McpAuthPasteOutcome::Changed
                ),
                "footer key {k} ({label}) is not handled: {out:?}"
            );
        }
    }

    #[test]
    fn url_wraps_into_undecorated_rows_that_rejoin() {
        let rows = wrap_url(URL, 30);
        assert!(rows.iter().all(|r| r.chars().count() <= 30));
        assert_eq!(rows.concat(), URL);
    }

    #[test]
    fn render_shows_url_rows_and_hides_the_paste() {
        let theme = Theme::default();
        let mut f = form();
        f.apply_paste(GOOD);
        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        render_mcp_auth_paste(&mut buf, area, &f, &theme, 0);
        let text: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("docs · Sign in"));
        assert!(
            text.replace(['\n', ' '], "")
                .contains(&URL.replace(' ', ""))
        );
        assert!(!text.contains("SECRET"), "{text}");
    }
}
