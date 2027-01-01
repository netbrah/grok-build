//! The /mcps sign-in box: what the user sees after pressing i on a server that needs a login.
//!
//! The shell pushes x.ai/mcp/auth_url before any browser opens. The box walks the user through four short
//! steps (the same words grok mcp login prints, from xai-grok-mcp's oauth_login::copy): sign in, expect the
//! browser's "can't be reached" page, copy its address, paste it here. The pasted address carries the
//! sign-in code, so it is never rendered, logged or Debug-printed. The link sits behind l (show) and c (copy).
//!
//! Every state fits one 80x24 screen and reads the same without color: words and marks carry it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use xai_grok_shell::extensions::mcp::login_copy as copy;

use crate::clipboard::ClipboardDelivery;
use crate::theme::Theme;

pub use xai_grok_shell::extensions::mcp::McpAuthSubmitErrorKind;

/// The row-level note when an attempt expires with the box hidden or closed.
pub const EXPIRED_MESSAGE: &str = "That took too long. Press i to try again.";

/// The row while the login waits for another sign-in to the same server (x.ai/mcp/auth_waiting).
pub const WAITING_LABEL: &str = "Waiting for another sign-in…";

/// Under "Checking…". Esc only hides the box while a paste is checked; the result still reaches the user.
pub const CHECKING_HINT: &str = "Esc hides this, still checking.";

/// r waits for the old attempt's final word at most until that attempt's deadline, plus this margin for a
/// word already on its way.
pub const FINISH_GRACE_MS: u64 = 10_000;

/// The attempt each sign-in row of one agent started last, the live one. Kept on the agent, not on the
/// /mcps modal, so closing and reopening the modal does not forget which attempt is live: a link or a word
/// tagged with any other id is an older attempt's and never lands on the live box.
#[derive(Debug, Default)]
pub struct LiveAttempts(std::collections::HashMap<String, u64>);

impl LiveAttempts {
    /// Starts a new attempt for server and makes it the live one.
    pub fn begin(&mut self, server: &str) -> u64 {
        let attempt = next_attempt_id();
        self.set(server, attempt);
        attempt
    }

    pub fn set(&mut self, server: &str, attempt: u64) {
        self.0.insert(server.to_string(), attempt);
    }

    /// None when no attempt for server was started from this agent.
    pub fn live(&self, server: &str) -> Option<u64> {
        self.0.get(server).copied()
    }

    /// True when an attempt is live for server and it is not attempt.
    pub fn is_superseded(&self, server: &str, attempt: u64) -> bool {
        self.live(server).is_some_and(|live| live != attempt)
    }
}

/// A fresh id for each x.ai/mcp/auth_trigger the pager sends. The box belongs to one attempt; a final word
/// tagged with another attempt's id never lands on it.
pub fn next_attempt_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Said once the grace has passed with the old attempt's final word still out. TUI-only; like the shared
/// copy it carries no mark, the box draws the ✗. The late word still shows when it comes.
pub const LAST_TRY_STUCK: &str = "The last try didn't finish. Press r to try again.";

/// The one line that reports a finished attempt once the box is out of sight (hidden with Esc while
/// checking, or /mcps closed). The bool is true for success. None when the setup form takes over.
pub fn result_line(
    server_name: &str,
    result: &Result<crate::app::actions::McpAuthTriggerOutcome, String>,
) -> Option<(bool, String)> {
    use crate::app::actions::McpAuthTriggerOutcome as O;
    match result {
        Ok(O::Authenticated { .. }) => Some((true, format!("Connected ✓ {server_name}"))),
        Ok(O::Expired) => Some((false, format!("✗ {server_name}: {EXPIRED_MESSAGE}"))),
        Ok(O::Cancelled) => Some((false, format!("✗ {server_name}: Sign-in was cancelled. Press i to try again."))),
        Ok(O::SetupRequired(_)) => None,
        Err(_) => Some((false, format!("✗ {server_name}: That sign-in didn't work. Press i to try again."))),
    }
}

/// Every footer entry, as (id, label). Letter keys act only while nothing is pasted, so an address typed
/// without bracketed paste (it starts with "h") still lands in the field.
pub const MCP_AUTH_PASTE_KEYS: &[(&str, &str)] = &[
    (KEY_SEND, "enter send"),
    (KEY_COPY, "c copy link"),
    (KEY_LINK, "l show link"),
    (KEY_LINK_HIDE, "l hide link"),
    (KEY_DETAILS, "l show details"),
    (KEY_DETAILS_HIDE, "l hide details"),
    (KEY_RESTART, "r new link"),
    (KEY_CANCEL, "esc cancel"),
    (KEY_CLEAR, "esc clear"),
    (KEY_HIDE, "esc hide"),
    (KEY_CLOSE_ESC, "esc close"),
    (KEY_CLOSE_ENTER, "enter close"),
];
pub const KEY_SEND: &str = "send";
pub const KEY_COPY: &str = "copy";
pub const KEY_LINK: &str = "link";
pub const KEY_LINK_HIDE: &str = "link-hide";
pub const KEY_DETAILS: &str = "details";
pub const KEY_DETAILS_HIDE: &str = "details-hide";
pub const KEY_CLEAR: &str = "clear";
pub const KEY_RESTART: &str = "restart";
pub const KEY_CANCEL: &str = "cancel";
pub const KEY_HIDE: &str = "hide";
pub const KEY_CLOSE_ESC: &str = "close-esc";
pub const KEY_CLOSE_ENTER: &str = "close-enter";

/// What a paste (or the attempt) came to, as one plain line that says what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoginNotice {
    /// Enter with nothing pasted.
    NothingPasted,
    /// The paste is not a web address at all.
    NotAnAddress,
    /// A web address without the sign-in result: the sign-in page itself, or one cut short.
    SignInPage,
    /// The sign-in was refused or cancelled in the browser.
    Cancelled,
    /// The address belongs to an earlier sign-in attempt.
    OlderAttempt,
    /// Another way (the browser, an earlier paste) already finished this sign-in. Good news.
    AlreadySignedIn,
    /// The attempt ran out of time.
    TookTooLong,
    /// The address was right but the server would not finish the sign-in.
    CouldNotFinish,
    /// The sign-in could not even begin.
    CouldNotStart,
    /// r waited for the old attempt's final word until its deadline, and it never came.
    LastTryStuck,
}

impl LoginNotice {
    /// One line. Problems lead with ✗ and successes carry ✓, so the meaning survives without color.
    pub fn text(self) -> String {
        match self {
            Self::NothingPasted => "✗ Paste the address first.".to_string(),
            Self::NotAnAddress => format!("✗ {}", copy::NOT_A_URL),
            Self::SignInPage => format!("✗ {}", copy::NO_CODE),
            Self::Cancelled => "✗ Sign-in was cancelled. Press r to try again.".to_string(),
            Self::OlderAttempt => format!("✗ {}", copy::STALE_PRESS_R),
            Self::AlreadySignedIn => copy::ALREADY_SIGNED_IN.to_string(),
            Self::TookTooLong => format!("✗ {}", copy::EXPIRED_PRESS_R),
            Self::CouldNotFinish => format!("✗ {}", copy::FAILED_PRESS_R),
            Self::CouldNotStart => "✗ Couldn't start signing in. Press r to try again.".to_string(),
            Self::LastTryStuck => format!("✗ {LAST_TRY_STUCK}"),
        }
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::AlreadySignedIn)
    }

    /// The attempt is still alive after this notice, so another paste can finish it.
    pub fn keeps_attempt(self) -> bool {
        matches!(
            self,
            Self::NothingPasted | Self::NotAnAddress | Self::SignInPage | Self::OlderAttempt
        )
    }
}

/// A pasted address on its way to the shell. Debug never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct PastedRedirectUrl(pub String);

impl std::fmt::Debug for PastedRedirectUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PastedRedirectUrl(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthPastePhase {
    /// Steps shown; waiting for a paste (or for a browser on this machine to finish by itself).
    Waiting,
    /// A paste is being checked, or the sign-in went through and the server is reconnecting.
    Checking,
    /// Signed in and connected. key is the credential-store key.
    Connected { key: Option<String> },
    /// Another way already finished this sign-in.
    AlreadySignedIn,
    /// The attempt is over without a sign-in; r starts a new one.
    Problem(LoginNotice),
    /// r was pressed; waiting for the new link.
    Restarting,
}

impl McpAuthPastePhase {
    /// Nothing more will happen in this attempt.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Connected { .. } | Self::AlreadySignedIn | Self::Problem(_))
    }
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Connected { .. } | Self::AlreadySignedIn)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthPasteOutcome {
    Changed,
    Unchanged,
    /// Hide the box; the attempt carries on and i brings it back.
    Hide,
    /// Close the box; the attempt is already over.
    Close,
    /// Close the box and stop the attempt (x.ai/mcp/auth_cancel).
    Cancel { server_name: String },
    /// Stop the old attempt; its final word then starts a new one (the box shows "Getting a new link…").
    CancelForRestart { server_name: String },
    /// Start a new attempt now (x.ai/mcp/auth_trigger).
    Restart { server_name: String },
    /// Copy the link.
    Copy,
    /// Send the pasted address (x.ai/mcp/auth_submit).
    Submit {
        server_name: String,
        redirect_url: PastedRedirectUrl,
    },
}

#[derive(Clone)]
pub struct McpAuthPasteState {
    pub server_name: String,
    pub authorize_url: String,
    pub callback_port: u16,
    pub deadline_unix_ms: u64,
    pub phase: McpAuthPastePhase,
    /// A paste that did not work; the attempt is still alive.
    pub notice: Option<LoginNotice>,
    /// Technical reason behind a problem, shown only with the link (l).
    pub detail: Option<String>,
    pub copy_notice: Option<&'static str>,
    pub show_link: bool,
    /// Hidden with Esc while checking; i brings it back.
    pub hidden: bool,
    /// The attempt this box belongs to has not reported its final word yet. A restart waits for it, so the
    /// old attempt's result can never land on the new one.
    pub trigger_open: bool,
    /// r was pressed while the old attempt was still out: its final word starts the new one. One slot, so
    /// there is never a second live attempt.
    pub restart_queued: bool,
    /// The pasted address: never rendered, logged or Debug-printed.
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
            .field("notice", &self.notice)
            .field("input_len", &self.input.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
thread_local! {
    /// Freezes now_unix_ms so countdowns and the spinner render the same in every snapshot.
    pub(crate) static FROZEN_NOW_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// Text width and height of the last render, so the 80x24 test checks against the real layout.
    pub(crate) static LAST_RENDER: std::cell::Cell<Option<(u16, u16)>> = const { std::cell::Cell::new(None) };
}

pub fn now_unix_ms() -> u64 {
    #[cfg(test)]
    if let Some(t) = FROZEN_NOW_MS.with(|c| c.get()) {
        return t;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn format_countdown(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn spinner(now_ms: u64) -> &'static str {
    let idx = ((now_ms / 100) % SPINNER.len() as u64) as usize;
    SPINNER.get(idx).copied().unwrap_or("⠋")
}

/// Where a paste should go, decided before any round trip. The shell makes the real check.
pub fn classify_paste(input: &str, callback_port: u16) -> Result<String, LoginNotice> {
    let cleaned = xai_grok_shell::extensions::mcp::clean_pasted(input);
    if cleaned.is_empty() {
        return Err(LoginNotice::NothingPasted);
    }
    let Ok(url) = url::Url::parse(&cleaned) else {
        return Err(LoginNotice::NotAnAddress);
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(LoginNotice::NotAnAddress);
    }
    let has = |k: &str| url.query_pairs().any(|(name, _)| name == k);
    if !has("code") && !has("error") {
        return Err(LoginNotice::SignInPage);
    }
    if !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
        return Err(LoginNotice::NotAnAddress);
    }
    if url.port() != Some(callback_port) {
        return Err(LoginNotice::OlderAttempt);
    }
    Ok(cleaned)
}

/// The shell's reason for turning a paste down, in the box's words. 1:1 with the formal outcome table.
/// None while another input's exchange is still running: nothing is wrong, the box shows Checking.
pub fn notice_for_submit_error(kind: McpAuthSubmitErrorKind) -> Option<LoginNotice> {
    Some(match kind {
        McpAuthSubmitErrorKind::InProgress => return None,
        McpAuthSubmitErrorKind::InvalidRedirect => LoginNotice::NotAnAddress,
        McpAuthSubmitErrorKind::UnknownAttempt => LoginNotice::OlderAttempt,
        McpAuthSubmitErrorKind::AlreadyCompleted => LoginNotice::AlreadySignedIn,
        McpAuthSubmitErrorKind::Expired => LoginNotice::TookTooLong,
        McpAuthSubmitErrorKind::Denied => LoginNotice::Cancelled,
        McpAuthSubmitErrorKind::ExchangeFailed => LoginNotice::CouldNotFinish,
        McpAuthSubmitErrorKind::UnknownServer | McpAuthSubmitErrorKind::Other => {
            LoginNotice::CouldNotStart
        }
    })
}

impl McpAuthPasteState {
    pub fn from_notification(n: &xai_grok_shell::extensions::mcp::McpAuthUrlNotification) -> Self {
        Self {
            server_name: n.server_name.clone(),
            authorize_url: n.authorize_url.clone(),
            callback_port: n.callback_port,
            deadline_unix_ms: n.deadline_unix_ms,
            phase: McpAuthPastePhase::Waiting,
            notice: None,
            detail: None,
            copy_notice: None,
            show_link: false,
            hidden: false,
            trigger_open: true,
            restart_queued: false,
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

    /// Bracketed paste (or a terminal that types it out). All whitespace goes, so trailing newlines and
    /// line breaks from a wrapped selection never matter.
    pub fn apply_paste(&mut self, text: &str) -> bool {
        if self.phase != McpAuthPastePhase::Waiting {
            return false;
        }
        self.input.extend(text.chars().filter(|c| !c.is_whitespace()));
        self.notice = None;
        true
    }

    fn letter(&self, key: &KeyEvent, c: char) -> bool {
        key.code == KeyCode::Char(c)
            && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.input.is_empty()
    }

    fn stop(&self) -> McpAuthPasteOutcome {
        if self.trigger_open {
            McpAuthPasteOutcome::Cancel {
                server_name: self.server_name.clone(),
            }
        } else {
            McpAuthPasteOutcome::Close
        }
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> McpAuthPasteOutcome {
        let ctrl = |c: char| key.code == KeyCode::Char(c) && key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc && self.phase == McpAuthPastePhase::Waiting && self.has_input() {
            // A half-done paste goes first; a second Esc cancels.
            self.input.clear();
            return McpAuthPasteOutcome::Changed;
        }
        if key.code == KeyCode::Esc {
            return match self.phase {
                // Never abort a code exchange halfway; the box just steps aside.
                McpAuthPastePhase::Checking => McpAuthPasteOutcome::Hide,
                McpAuthPastePhase::Connected { .. } | McpAuthPastePhase::AlreadySignedIn => {
                    McpAuthPasteOutcome::Close
                }
                McpAuthPastePhase::Restarting => McpAuthPasteOutcome::Cancel {
                    server_name: self.server_name.clone(),
                },
                McpAuthPastePhase::Waiting | McpAuthPastePhase::Problem(_) => self.stop(),
            };
        }
        if self.letter(key, 'c') || ctrl('y') {
            return McpAuthPasteOutcome::Copy;
        }
        if self.letter(key, 'l') {
            self.show_link = !self.show_link;
            return McpAuthPasteOutcome::Changed;
        }
        if self.letter(key, 'r')
            && matches!(self.phase, McpAuthPastePhase::Waiting | McpAuthPastePhase::Problem(_))
        {
            self.phase = McpAuthPastePhase::Restarting;
            self.notice = None;
            self.detail = None;
            self.copy_notice = None;
            self.show_link = false;
            let server_name = self.server_name.clone();
            return if self.trigger_open {
                self.restart_queued = true;
                McpAuthPasteOutcome::CancelForRestart { server_name }
            } else {
                self.trigger_open = true;
                McpAuthPasteOutcome::Restart { server_name }
            };
        }
        if self.phase.is_terminal() {
            return if key.code == KeyCode::Enter {
                McpAuthPasteOutcome::Close
            } else {
                McpAuthPasteOutcome::Unchanged
            };
        }
        if self.phase != McpAuthPastePhase::Waiting {
            return McpAuthPasteOutcome::Unchanged;
        }
        match key.code {
            KeyCode::Enter => {
                let result = classify_paste(&self.input, self.callback_port);
                self.input.clear();
                match result {
                    Ok(redirect_url) => {
                        self.notice = None;
                        self.phase = McpAuthPastePhase::Checking;
                        McpAuthPasteOutcome::Submit {
                            server_name: self.server_name.clone(),
                            redirect_url: PastedRedirectUrl(redirect_url),
                        }
                    }
                    Err(notice) => {
                        self.notice = Some(notice);
                        McpAuthPasteOutcome::Changed
                    }
                }
            }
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
                if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_whitespace() =>
            {
                self.input.push(c);
                self.notice = None;
                McpAuthPasteOutcome::Changed
            }
            _ => McpAuthPasteOutcome::Unchanged,
        }
    }

    pub fn note_copy(&mut self, delivery: ClipboardDelivery) {
        self.copy_notice = Some(match delivery {
            ClipboardDelivery::Confirmed => "Link copied.",
            ClipboardDelivery::Unverified => "Link sent to your clipboard. Not there? Press l to see it.",
            ClipboardDelivery::Failed => "Couldn't copy. Press l to see the link.",
        });
    }

    /// The shell's answer to a paste. A paste that keeps the attempt alive leaves the box waiting with a notice.
    pub fn apply_submit_result(&mut self, result: Result<(), (McpAuthSubmitErrorKind, String)>) {
        if self.phase.is_terminal() || self.phase == McpAuthPastePhase::Restarting {
            return;
        }
        match result {
            Ok(()) => {
                self.notice = None;
                self.phase = McpAuthPastePhase::Checking;
            }
            Err((kind, message)) => {
                let Some(notice) = notice_for_submit_error(kind) else {
                    self.notice = None;
                    self.phase = McpAuthPastePhase::Checking;
                    return;
                };
                if notice.is_success() {
                    self.notice = None;
                    self.phase = McpAuthPastePhase::AlreadySignedIn;
                } else if notice.keeps_attempt() {
                    self.phase = McpAuthPastePhase::Waiting;
                    self.notice = Some(notice);
                } else {
                    self.notice = None;
                    self.detail = Some(message);
                    self.phase = McpAuthPastePhase::Problem(notice);
                }
            }
        }
    }

    /// The final word on the attempt (x.ai/mcp/auth_trigger). It wins over anything the box showed before,
    /// so a browser that finishes by itself flips the box to connected. Returns true when a queued restart
    /// should start now (the result belonged to the old attempt and is otherwise ignored).
    pub fn apply_trigger_result(
        &mut self,
        result: &Result<crate::app::actions::McpAuthTriggerOutcome, String>,
    ) -> bool {
        use crate::app::actions::McpAuthTriggerOutcome;
        self.trigger_open = false;
        if self.restart_queued {
            self.restart_queued = false;
            if !matches!(result, Ok(McpAuthTriggerOutcome::Authenticated { .. })) {
                // The old attempt's latch closed without a sign-in; the new one takes the slot.
                self.trigger_open = true;
                return true;
            }
            // The old attempt's own exchange saved a token: that wins over the restart.
        }
        self.input.clear();
        self.notice = None;
        self.phase = match result {
            Ok(McpAuthTriggerOutcome::Authenticated { key }) => {
                McpAuthPastePhase::Connected { key: key.clone() }
            }
            Ok(McpAuthTriggerOutcome::Expired) => McpAuthPastePhase::Problem(LoginNotice::TookTooLong),
            Ok(McpAuthTriggerOutcome::Cancelled) => McpAuthPastePhase::Problem(LoginNotice::Cancelled),
            Ok(McpAuthTriggerOutcome::SetupRequired(_)) => {
                McpAuthPastePhase::Problem(LoginNotice::CouldNotStart)
            }
            Err(e) => {
                self.detail = Some(e.clone());
                match &self.phase {
                    McpAuthPastePhase::Problem(n) if *n != LoginNotice::LastTryStuck => {
                        McpAuthPastePhase::Problem(*n)
                    }
                    _ => McpAuthPastePhase::Problem(LoginNotice::CouldNotFinish),
                }
            }
        };
        false
    }

    /// Per tick. True when something visible changed: a new second, the spinner, or expiry.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if self.restart_queued && now_ms >= self.deadline_unix_ms.saturating_add(FINISH_GRACE_MS) {
            // Reporting slack only: say the last try is late. The old attempt stays the one live attempt (its
            // latch closes by #84's deadline), and its final word still shows when it lands. Every r queued
            // behind it ends at this same bound, so a later r is answered at the next tick, never left waiting.
            self.restart_queued = false;
            self.phase = McpAuthPastePhase::Problem(LoginNotice::LastTryStuck);
            return true;
        }
        if matches!(self.phase, McpAuthPastePhase::Waiting | McpAuthPastePhase::Checking)
            && now_ms >= self.deadline_unix_ms
        {
            self.phase = McpAuthPastePhase::Problem(LoginNotice::TookTooLong);
            self.input.clear();
            self.notice = None;
            return true;
        }
        if matches!(self.phase, McpAuthPastePhase::Checking | McpAuthPastePhase::Restarting) {
            return true;
        }
        let secs = self.remaining_secs(now_ms);
        let changed = self.last_shown_secs != Some(secs);
        self.last_shown_secs = Some(secs);
        changed && !self.phase.is_terminal()
    }

    pub fn pending_label(&self, now_ms: u64) -> String {
        format!(
            "authenticating... {} left",
            format_countdown(self.remaining_secs(now_ms))
        )
    }

    /// Footer labels for the current state, from MCP_AUTH_PASTE_KEYS.
    pub fn footer_keys(&self) -> Vec<&'static str> {
        let link = if self.show_link { KEY_LINK_HIDE } else { KEY_LINK };
        let details = if self.show_link { KEY_DETAILS_HIDE } else { KEY_DETAILS };
        let ids: &[&str] = match self.phase {
            McpAuthPastePhase::Waiting if self.has_input() => &[KEY_SEND, KEY_CLEAR],
            McpAuthPastePhase::Waiting if self.notice == Some(LoginNotice::OlderAttempt) => {
                &[KEY_SEND, KEY_RESTART, KEY_COPY, link, KEY_CANCEL]
            }
            McpAuthPastePhase::Waiting => &[KEY_SEND, KEY_COPY, link, KEY_CANCEL],
            McpAuthPastePhase::Checking => &[KEY_HIDE],
            McpAuthPastePhase::Restarting => &[KEY_CANCEL],
            McpAuthPastePhase::Connected { .. } | McpAuthPastePhase::AlreadySignedIn => &[KEY_CLOSE_ENTER],
            McpAuthPastePhase::Problem(_) => &[KEY_RESTART, details, KEY_CLOSE_ESC],
        };
        ids.iter()
            .filter_map(|id| MCP_AUTH_PASTE_KEYS.iter().find(|(k, _)| k == id).map(|(_, label)| *label))
            .collect()
    }

    /// The lines of the box, top to bottom, wrapped to width. Plain text plus a tone per line, so the renderer
    /// and the snapshot tests read the same thing.
    pub fn lines(&self, width: usize, now_ms: u64) -> Vec<(String, Tone)> {
        let mut out: Vec<(String, Tone)> = Vec::new();
        let push_wrapped = |out: &mut Vec<(String, Tone)>, text: &str, tone: Tone| {
            for l in textwrap::wrap(text, width.max(10)) {
                out.push((l.into_owned(), tone));
            }
        };
        let title = format!("Sign in to {}", self.server_name);
        let live = matches!(self.phase, McpAuthPastePhase::Waiting | McpAuthPastePhase::Checking);
        let header = if live {
            let right = format!("expires in {}", format_countdown(self.remaining_secs(now_ms)));
            let gap = width.saturating_sub(title.chars().count() + right.chars().count()).max(2);
            format!("{title}{}{right}", " ".repeat(gap))
        } else {
            title
        };
        out.push((header, Tone::Title));
        out.push((String::new(), Tone::Muted));
        if self.show_link {
            out.push(("Link (open it in any browser):".to_string(), Tone::Muted));
            for row in wrap_url(&self.authorize_url, width) {
                out.push((row, Tone::Link));
            }
            if let Some(ref d) = self.detail {
                push_wrapped(&mut out, &format!("Details: {d}"), Tone::Muted);
            }
            out.push((String::new(), Tone::Muted));
        }
        match &self.phase {
            McpAuthPastePhase::Waiting => {
                if !self.show_link {
                    for step in [copy::STEP_1, copy::STEP_2, copy::STEP_3, copy::STEP_4] {
                        out.push((step.to_string(), Tone::Body));
                    }
                    out.push((NO_BROWSER_HINT.to_string(), Tone::Muted));
                    out.push((String::new(), Tone::Muted));
                } else {
                    out.push((copy::STEP_4.to_string(), Tone::Body));
                }
                let field = if self.input.is_empty() {
                    "› Paste the address here".to_string()
                } else {
                    masked_field(self.input.chars().count())
                };
                out.push((field, if self.input.is_empty() { Tone::Muted } else { Tone::Body }));
                if let Some(n) = self.notice {
                    push_wrapped(&mut out, &n.text(), Tone::Problem);
                }
            }
            McpAuthPastePhase::Checking => {
                out.push((format!("{} Checking…", spinner(now_ms)), Tone::Body));
                out.push((CHECKING_HINT.to_string(), Tone::Muted));
            }
            McpAuthPastePhase::Restarting if self.restart_queued => {
                out.push((format!("{} Finishing the last try…", spinner(now_ms)), Tone::Body));
            }
            McpAuthPastePhase::Restarting => {
                out.push((format!("{} Getting a new link…", spinner(now_ms)), Tone::Body));
            }
            McpAuthPastePhase::Connected { .. } => {
                push_wrapped(&mut out, &format!("Connected ✓ {}", self.server_name), Tone::Success);
            }
            McpAuthPastePhase::AlreadySignedIn => {
                push_wrapped(&mut out, &LoginNotice::AlreadySignedIn.text(), Tone::Success);
            }
            McpAuthPastePhase::Problem(n) => push_wrapped(&mut out, &n.text(), Tone::Problem),
        }
        if let Some(c) = self.copy_notice {
            push_wrapped(&mut out, c, Tone::Muted);
        }
        out
    }
}

/// The field once something is pasted: bullets stand in for the address (never shown), plus its length so a
/// cut-short paste is easy to spot.
pub fn masked_field(chars: usize) -> String {
    format!("› {} Address pasted ({chars} characters). Press Enter.", "•".repeat(chars.min(12)))
}

/// Under the steps, for hosts where no browser opens by itself.
pub const NO_BROWSER_HINT: &str = "No browser here? Press c to copy the link, or l to see it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Title,
    Body,
    Muted,
    Link,
    Success,
    Problem,
}

/// Hard-wrap a link into undecorated rows, so a native terminal selection rejoins it.
pub fn wrap_url(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

pub fn render_mcp_auth_paste(
    buf: &mut Buffer,
    area: Rect,
    state: &McpAuthPasteState,
    theme: &Theme,
    now_ms: u64,
) {
    if area.height < 4 || area.width < 24 {
        return;
    }
    let x = area.x + 1;
    let w = area.width.saturating_sub(2);
    #[cfg(test)]
    LAST_RENDER.with(|c| c.set(Some((w, area.height))));
    let base = Style::default().bg(theme.bg_base);
    let lines = state.lines(w as usize, now_ms);
    let room = area.height as usize;
    let truncated = lines.len() > room;
    for (i, (text, tone)) in lines.iter().take(room).enumerate() {
        let y = area.y + i as u16;
        let text = if truncated && i + 1 == room {
            "… press c to copy the full link"
        } else {
            text.as_str()
        };
        let style = match tone {
            Tone::Title => base.fg(theme.accent_user).add_modifier(Modifier::BOLD),
            Tone::Body | Tone::Link => base.fg(theme.text_primary),
            Tone::Muted => base.fg(theme.gray),
            Tone::Success => base.fg(theme.accent_success).add_modifier(Modifier::BOLD),
            Tone::Problem => base.fg(theme.accent_error),
        };
        let clipped: String = text.chars().take(w as usize).collect();
        buf.set_string(x, y, clipped, style);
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
            attempt_id: None,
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
                KEY_DETAILS => {
                    f.phase = McpAuthPastePhase::Problem(LoginNotice::CouldNotFinish);
                    ch('l')
                }
                KEY_DETAILS_HIDE => {
                    f.phase = McpAuthPastePhase::Problem(LoginNotice::CouldNotFinish);
                    f.show_link = true;
                    ch('l')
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
        ("W_Timeout + the deadline covers the exchange: a late paste is turned down", Input::Shell(McpAuthSubmitErrorKind::Expired), LoginNotice::TookTooLong, "problem"),
        ("W_Timeout: the attempt ran out of time", Input::Trigger("expired"), LoginNotice::TookTooLong, "problem"),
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
        // W_Ok/W_Disk: the browser on this machine wins while the box is open; the tokens are saved and the box
        // flips to connected by itself.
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

    #[test]
    fn checking_says_esc_hides_it_and_keeps_checking() {
        let mut f = form();
        f.phase = McpAuthPastePhase::Checking;
        let shown: Vec<String> = f.lines(76, NOW).into_iter().map(|(l, _)| l).collect();
        assert!(shown.iter().any(|l| l == CHECKING_HINT), "{shown:?}");
        assert_eq!(CHECKING_HINT, "Esc hides this, still checking.");
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Hide);
    }

    #[test]
    fn r_finishes_the_last_try_first_then_gets_one_new_link() {
        let mut f = form();
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::CancelForRestart { server_name: docs() });
        assert!(f.restart_queued);
        let shown = f.lines(76, NOW).into_iter().map(|(l, _)| l).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("Finishing the last try…"), "{shown}");
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::Unchanged, "one restart at a time");
        // The old attempt's word frees the slot; exactly one new attempt starts.
        assert!(f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Cancelled)));
        assert!(!f.restart_queued);
        assert!(f.trigger_open, "the new attempt holds the slot");
        let shown = f.lines(76, NOW).into_iter().map(|(l, _)| l).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("Getting a new link…"), "{shown}");
        // The new attempt failing before its link is a result, never another restart.
        assert!(!f.apply_trigger_result(&Err("no link".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::CouldNotFinish));
        assert!(!f.trigger_open);
    }

    /// r queued behind an old attempt whose final word is late: past its deadline plus the grace the box says
    /// so, but keeps the old attempt as the one live attempt.
    fn stuck_after_the_grace() -> McpAuthPasteState {
        let mut f = form();
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::CancelForRestart { server_name: docs() });
        let bound = f.deadline_unix_ms + FINISH_GRACE_MS;
        f.tick(bound - 1);
        assert_eq!(f.phase, McpAuthPastePhase::Restarting);
        assert!(f.tick(bound));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::LastTryStuck));
        assert!(!f.restart_queued);
        assert!(f.trigger_open, "the old latch has not reported closed: still the one live attempt");
        f
    }

    #[test]
    fn the_grace_only_changes_what_the_box_says() {
        assert_eq!(LAST_TRY_STUCK, "The last try didn't finish. Press r to try again.");
        assert_eq!(LoginNotice::LastTryStuck.text(), format!("✗ {LAST_TRY_STUCK}"));
        let mut f = stuck_after_the_grace();
        // r queues behind the old attempt again; no second attempt starts, and the bound has passed, so the
        // box says again that the last try didn't finish.
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::CancelForRestart { server_name: docs() });
        assert!(f.restart_queued);
        f.tick(f.deadline_unix_ms + 10 * FINISH_GRACE_MS);
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::LastTryStuck));
        assert!(f.trigger_open);
        // Its latch closes with a failure: its own word shows, and nothing is left queued.
        assert!(!f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired)));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::TookTooLong));
        assert!(!f.trigger_open);
    }

    /// A second r after the grace is spent used to wait with no bound. It ends at the old attempt's deadline
    /// plus the grace, which is already behind it, so the next tick says the last try didn't finish.
    #[test]
    fn a_second_r_after_the_grace_ends_at_the_same_bound_not_never() {
        let mut f = stuck_after_the_grace();
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::CancelForRestart { server_name: docs() });
        assert!(f.restart_queued);
        assert!(f.tick(f.deadline_unix_ms + FINISH_GRACE_MS));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::LastTryStuck));
        assert!(!f.restart_queued);
        assert!(f.trigger_open, "the old latch has not reported closed: still the one live attempt");
        // And again, however many times r is pressed.
        for _ in 0..3 {
            f.handle_key(&ch('r'));
            assert!(f.tick(f.deadline_unix_ms + FINISH_GRACE_MS + 1));
            assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::LastTryStuck));
        }
    }

    #[test]
    fn a_late_success_after_the_grace_still_shows_connected() {
        let mut f = stuck_after_the_grace();
        let key = Some("docs:https://mcp.example.com/mcp".to_string());
        assert!(!f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Authenticated { key: key.clone() })));
        assert_eq!(f.phase, McpAuthPastePhase::Connected { key: key.clone() });
        assert!(!f.trigger_open);
        // Also when r was queued again: the old attempt's own token wins over a restart.
        let mut f = stuck_after_the_grace();
        f.handle_key(&ch('r'));
        assert!(!f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Authenticated { key: key.clone() })));
        assert_eq!(f.phase, McpAuthPastePhase::Connected { key });
        assert!(!f.restart_queued);
    }

    #[test]
    fn a_late_failure_after_the_grace_shows_its_closed_reason() {
        let mut f = stuck_after_the_grace();
        assert!(!f.apply_trigger_result(&Err("token endpoint said no".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::CouldNotFinish));
        assert_eq!(f.detail.as_deref(), Some("token endpoint said no"));
        let mut f = stuck_after_the_grace();
        assert!(!f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired)));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::TookTooLong));
        let mut f = stuck_after_the_grace();
        assert!(!f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Cancelled)));
        assert_eq!(f.phase, McpAuthPastePhase::Problem(LoginNotice::Cancelled));
    }

    #[test]
    fn a_result_out_of_sight_gets_one_friendly_line() {
        use crate::app::actions::McpAuthTriggerOutcome as O;
        assert_eq!(result_line("docs", &Ok(O::Authenticated { key: None })), Some((true, "Connected ✓ docs".to_string())));
        assert_eq!(result_line("docs", &Ok(O::Expired)), Some((false, format!("✗ docs: {EXPIRED_MESSAGE}"))));
        let (ok, line) = result_line("docs", &Err("token endpoint returned 400 invalid_grant".into())).unwrap();
        assert!(!ok);
        assert_eq!(line, "✗ docs: That sign-in didn't work. Press i to try again.");
        assert_eq!(result_line("docs", &Ok(O::Cancelled)), Some((false, "✗ docs: Sign-in was cancelled. Press i to try again.".to_string())));
    }

    #[test]
    fn a_failed_sign_in_uses_the_shared_words() {
        assert_eq!(LoginNotice::CouldNotFinish.text(), format!("✗ {}", copy::FAILED_PRESS_R));
    }

    #[test]
    fn problems_offer_details_not_the_link() {
        use LoginNotice::*;
        for n in [Cancelled, TookTooLong, CouldNotFinish, CouldNotStart, LastTryStuck] {
            let mut f = form();
            f.phase = McpAuthPastePhase::Problem(n);
            assert_eq!(f.footer_keys(), vec!["r new link", "l show details", "esc close"], "{n:?}");
            f.show_link = true;
            assert!(f.footer_keys().contains(&"l hide details"), "{n:?}");
        }
    }

    #[test]
    fn an_older_link_offers_a_new_one() {
        let mut f = form();
        f.notice = Some(LoginNotice::OlderAttempt);
        assert_eq!(f.footer_keys(), vec!["enter send", "r new link", "c copy link", "l show link", "esc cancel"]);
        assert_eq!(f.handle_key(&ch('r')), McpAuthPasteOutcome::CancelForRestart { server_name: docs() });
    }

    #[test]
    fn the_shown_link_keeps_step_4_and_hide_lives_in_the_footer() {
        let mut f = form();
        f.show_link = true;
        let shown: Vec<String> = f.lines(76, NOW).into_iter().map(|(l, _)| l).collect();
        assert!(!shown.iter().any(|l| l.contains("Press l to hide")), "{shown:?}");
        assert!(shown.iter().any(|l| l == copy::STEP_4), "{shown:?}");
        assert!(f.footer_keys().contains(&"l hide link"));
    }

    #[test]
    fn a_quoted_or_bracketed_paste_is_cleaned_like_the_cli() {
        for paste in [
            format!("\"{GOOD}\""),
            format!("<{GOOD}>"),
            format!("`{GOOD}`"),
            format!("'{GOOD}'"),
            format!("\u{1b}[200~{GOOD}\u{1b}[201~"),
        ] {
            assert_eq!(classify_paste(&paste, 41234), Ok(GOOD.to_string()), "{paste:?}");
        }
    }

    #[test]
    fn a_paste_while_the_browser_is_finishing_shows_checking() {
        let mut f = form();
        f.apply_submit_result(Err((McpAuthSubmitErrorKind::InProgress, "that sign-in is still being checked".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Checking);
        assert_eq!(f.notice, None);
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
        let mut f = form();
        f.phase = McpAuthPastePhase::Restarting;
        f.restart_queued = true;
        v.push(("18-finishing-the-last-try", f));
        let mut f = form();
        f.phase = McpAuthPastePhase::Problem(LoginNotice::LastTryStuck);
        v.push(("19-last-try-did-not-finish", f));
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
        let _embedded = crate::views::modal_window::pin_embedded(false);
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
        for n in [NothingPasted, NotAnAddress, SignInPage, Cancelled, OlderAttempt, AlreadySignedIn, TookTooLong, CouldNotFinish, CouldNotStart, LastTryStuck] {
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
    fn pasted_address_shows_masked() {
        let mut f = form();
        f.apply_paste(GOOD);
        let shown: Vec<String> = f.lines(76, NOW).into_iter().map(|(l, _)| l).collect();
        assert!(shown.iter().any(|l| l.starts_with("› ••••") && l.contains("(65 characters)")), "{shown:?}");
        assert!(!shown.join("\n").contains("127.0.0.1"));
        assert!(masked_field(1000).chars().count() <= 76);
    }

    #[test]
    fn url_wraps_into_rows_that_rejoin() {
        let rows = wrap_url(URL, 30);
        assert!(rows.iter().all(|r| r.chars().count() <= 30));
        assert_eq!(rows.concat(), URL);
    }
}
