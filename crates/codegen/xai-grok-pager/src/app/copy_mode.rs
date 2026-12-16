//! Copy mode: leave the alternate screen, print the transcript into the terminal's own scrollback, and hand the mouse
//! to the terminal so a plain drag selects and the terminal's copy key copies. The next key press comes back.
//!
//! The terminal-facing writes are single ordered writes (mouse off before `?1049l`; `?1049h` before mouse on), the
//! print is queued before input is read again, and a key that ends copy mode is handled once, after the restore.
//! A Ctrl+C typed in the copy view never reaches the session: it ends copy mode only, and the exit fence drops any
//! Ctrl+C read before the terminal answered the post-restore cursor query (older cursor replies are read and dropped
//! first). With no round trip (the reader would not park, or a local Windows console) it drops Ctrl+C for a bounded
//! window after the exit instead.

use crossterm::Command as _;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
};

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::event_loop::{TimedInputEvent, drain_immediate};
use super::{PagerTerminal, ScreenMode};
use crate::app::app_view::AppView;
use crate::terminal::TerminalName;

/// State held while the terminal is out of the alternate screen.
#[derive(Debug)]
pub(crate) struct CopyModeSession {
    /// Mouse capture as it was at entry; the exit restores exactly this (a user's capture-off wins).
    pub(crate) capture_was_on: bool,
    /// Whether the kitty keyboard flags were pushed at entry (popped for the main screen, re-pushed on return).
    pub(crate) kitty_pushed: bool,
    /// The flags popped at entry; re-pushed verbatim on return.
    kitty_flags: Option<KeyboardEnhancementFlags>,
    /// The newest resize seen while out; replayed first on exit so layout sees the real size.
    last_resize: Option<TimedInputEvent>,
}

impl CopyModeSession {
    pub(crate) fn new(capture_was_on: bool, kitty_pushed: bool) -> Self {
        Self {
            capture_was_on,
            kitty_pushed,
            kitty_flags: None,
            last_resize: None,
        }
    }

    /// Route one input batch read while in copy mode.
    /// `None`: stay (mouse, focus, key releases and resizes are absorbed; nothing redraws).
    /// `Some(replay)`: leave copy mode, then handle `replay` in order after the restore.
    pub(crate) fn on_batch(&mut self, batch: Vec<TimedInputEvent>) -> Option<Vec<TimedInputEvent>> {
        let mut events = batch.into_iter();
        let exit = loop {
            let timed = events.next()?;
            match &timed.event {
                Event::Key(key) if key.kind == KeyEventKind::Release => {}
                Event::Key(_) | Event::Paste(_) => break timed,
                Event::Resize(..) => self.last_resize = Some(timed),
                Event::Mouse(_) | Event::FocusGained | Event::FocusLost => {}
            }
        };
        let mut replay: Vec<TimedInputEvent> = self.last_resize.take().into_iter().collect();
        let swallowed =
            matches!(&exit.event, Event::Key(key) if is_ctrl_c(key) || is_copy_mode_key(key));
        if !swallowed {
            replay.push(exit);
        }
        replay.extend(fence_filter(events.collect()));
        Some(replay)
    }
}

/// Events read between the exit key and the fence reply were typed into the copy view: drop Ctrl+C and in-flight mouse reports.
pub(crate) fn fence_filter(events: Vec<TimedInputEvent>) -> Vec<TimedInputEvent> {
    events.into_iter().filter(fence_keeps).collect()
}

/// Keys (Ctrl+C aside), pastes, resizes and focus changes pass the fence.
fn fence_keeps(timed: &TimedInputEvent) -> bool {
    match &timed.event {
        Event::Mouse(_) => false,
        Event::Key(key) => !is_ctrl_c(key),
        _ => true,
    }
}

/// How long the exit fence drops Ctrl+C and mouse reports when the reader would not park, so no round trip could run.
pub(crate) const PARK_FAILED_FENCE_WINDOW: Duration = Duration::from_secs(2);
/// How long the exit fence drops Ctrl+C and mouse reports on a local Windows console, whose cursor query has no round trip.
pub(crate) const WINDOWS_CONSOLE_FENCE_WINDOW: Duration = Duration::from_millis(300);
/// Replies a probe reads and drops before it gives up on seeing its own.
const MAX_STALE_CURSOR_REPLIES: usize = 4;

/// How the exit proves that input typed into the copy view has all been read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitFence {
    /// A cursor-position round trip after the restore write.
    CursorReply,
    /// No round trip: drop Ctrl+C and mouse reports that arrive within this long of the exit.
    DropWindow(Duration),
}

/// The fence for an exit whose reader did or did not park, on a local Windows console or not.
pub(crate) fn exit_fence(parked: bool, windows_console: bool) -> ExitFence {
    match (parked, windows_console) {
        (false, _) => ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW),
        (true, true) => ExitFence::DropWindow(WINDOWS_CONSOLE_FENCE_WINDOW),
        (true, false) => ExitFence::CursorReply,
    }
}

/// Drop Ctrl+C and mouse reports that arrived inside the exit's drop window; the window closes once it has passed.
pub(crate) fn apply_exit_fence(
    app: &mut AppView,
    batch: Vec<TimedInputEvent>,
) -> Vec<TimedInputEvent> {
    let Some(until) = app.copy_exit_fence else {
        return batch;
    };
    if Instant::now() >= until {
        app.copy_exit_fence = None;
    }
    batch
        .into_iter()
        .filter(|timed| timed.arrived_at >= until || fence_keeps(timed))
        .collect()
}

/// The terminal side of a cursor-position probe.
pub(crate) trait CursorProbeIo {
    /// Columns and rows, if known.
    fn size(&mut self) -> Option<(u16, u16)>;
    fn write(&mut self, seq: &str);
    /// Write a cursor query and return the oldest reply crossterm holds, which may answer an earlier query.
    fn query(&mut self) -> std::io::Result<(u16, u16)>;
    /// Wait for one reply without writing a query.
    fn take_reply(&mut self) -> std::io::Result<(u16, u16)>;
}

/// Query the cursor at a marker cell until a reply names it. Only a reply to a query written after the move can, so an
/// older reply still queued (a timed-out query's late answer) is read and dropped instead of ending the wait. Each
/// dropped reply leaves one of the probe's own in flight; those are read without a new query, so the next query finds
/// nothing left over. `restore` puts the cursor back (entry: the inline viewport reads the real position next).
/// `Ok` carries the number of older replies dropped.
pub(crate) fn probe_cursor(io: &mut impl CursorProbeIo, restore: bool) -> std::io::Result<usize> {
    let Some((width, _)) = io.size() else {
        return io.query().map(|_| 0);
    };
    // Top right: a cell the cursor rarely rests on, so an older reply is unlikely to name it.
    let marker = (width.saturating_sub(1), 0);
    let mut setup = String::new();
    if restore {
        let _ = crossterm::cursor::SavePosition.write_ansi(&mut setup);
    }
    let _ = crossterm::cursor::MoveTo(marker.0, marker.1).write_ansi(&mut setup);
    io.write(&setup);
    let mut stale = 0;
    let result = loop {
        match io.query() {
            Ok(reply) if reply == marker => break Ok(stale),
            Ok(_) if stale < MAX_STALE_CURSOR_REPLIES => stale += 1,
            Ok(_) => {
                break Err(std::io::Error::other(
                    "no cursor reply named the probe's marker",
                ));
            }
            Err(error) => break Err(error),
        }
    };
    if result.is_ok() {
        for _ in 0..stale {
            if io.take_reply().is_err() {
                break;
            }
        }
    }
    if restore {
        let mut back = String::new();
        let _ = crossterm::cursor::RestorePosition.write_ansi(&mut back);
        io.write(&back);
    }
    result
}

/// The exit probe puts the cursor back where the restored alt screen left it, so it is not seen at the marker
/// before the repaint.
const EXIT_PROBE_RESTORES_CURSOR: bool = true;

/// The real terminal: queries go through crossterm, which reads stdin itself, so the reader must be parked.
struct TtyCursor;

impl TtyCursor {
    /// Outside raw mode (tests, a torn-down terminal) there is no tty to probe.
    fn available() -> bool {
        crossterm::terminal::is_raw_mode_enabled().unwrap_or(false)
    }
}

impl CursorProbeIo for TtyCursor {
    fn size(&mut self) -> Option<(u16, u16)> {
        crossterm::terminal::size().ok()
    }

    fn write(&mut self, seq: &str) {
        write_one(seq);
    }

    fn query(&mut self) -> std::io::Result<(u16, u16)> {
        crossterm::cursor::position()
    }

    fn take_reply(&mut self) -> std::io::Result<(u16, u16)> {
        take_reply_without_query()
    }
}

/// crossterm reads cursor replies only inside `position()`, which always writes a query first; pointing stdout at
/// /dev/null for the call keeps that query from reaching the terminal. stdout stays locked, so no other print is lost.
#[cfg(unix)]
fn take_reply_without_query() -> std::io::Result<(u16, u16)> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    lock.flush()?;
    let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
    // SAFETY: plain fd calls on fds this function owns or on fd 1, which stays open throughout.
    let saved = unsafe { libc::dup(1) };
    if saved < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::dup2(null.as_raw_fd(), 1) } < 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: `saved` came from dup above.
        unsafe { libc::close(saved) };
        return Err(error);
    }
    let reply = crossterm::cursor::position();
    let _ = lock.flush();
    // SAFETY: `saved` is the original fd 1 from dup above.
    unsafe {
        libc::dup2(saved, 1);
        libc::close(saved);
    }
    reply
}

/// The console answers `position()` from its buffer, so nothing is ever queued.
#[cfg(not(unix))]
fn take_reply_without_query() -> std::io::Result<(u16, u16)> {
    crossterm::cursor::position()
}

/// Ctrl+/ and its legacy encodings: Ctrl+_ (also reported with Shift) and Ctrl+7 (the C0 0x1F byte).
pub(crate) fn is_copy_mode_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
        && matches!(key.code, KeyCode::Char('/' | '_' | '7'))
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
}

/// The one line printed under the transcript. Only the copy key differs by terminal.
pub(crate) fn banner(brand: TerminalName) -> &'static str {
    banner_for(brand, cfg!(target_os = "macos"))
}

/// [`banner`] for a grok running on macOS (`macos`) or elsewhere. ⌘C is only named on a Mac.
fn banner_for(brand: TerminalName, macos: bool) -> &'static str {
    const GENERIC: &str = "Copy mode: drag to select, then copy. Any key to go back.";
    match brand {
        TerminalName::AppleTerminal
        | TerminalName::Iterm2
        | TerminalName::Ghostty
        | TerminalName::Kitty
            if macos =>
        {
            "Copy mode: drag to select, ⌘C to copy. Any key to go back."
        }
        TerminalName::WindowsTerminal => {
            "Copy mode: drag to select, Ctrl+C to copy. Any key to go back."
        }
        _ => GENERIC,
    }
}

/// Entry as one write: pop the kitty flags and turn mouse reporting off while still on the alt screen, then leave it.
pub(crate) fn enter_sequence(kitty_pushed: bool) -> String {
    let mut out = String::new();
    if kitty_pushed {
        let _ = crossterm::event::PopKeyboardEnhancementFlags.write_ansi(&mut out);
    }
    let _ = crossterm::event::DisableMouseCapture.write_ansi(&mut out);
    let _ = crossterm::terminal::LeaveAlternateScreen.write_ansi(&mut out);
    out
}

/// Exit as one write: back onto the alt screen first, then the kitty flags and (if it was on) mouse reporting.
pub(crate) fn exit_sequence(capture_on: bool, kitty: Option<KeyboardEnhancementFlags>) -> String {
    let mut out = String::new();
    let _ = crossterm::terminal::EnterAlternateScreen.write_ansi(&mut out);
    if let Some(flags) = kitty {
        let _ = crossterm::event::PushKeyboardEnhancementFlags(flags).write_ansi(&mut out);
    }
    if capture_on {
        let _ = crossterm::event::EnableMouseCapture.write_ansi(&mut out);
    }
    out
}

/// Copy mode pops the kitty flags on the alt screen; clearing the pushed record keeps teardown from popping the main screen's stack.
/// Returns what was pushed, for [`reclaim_kitty`] on the way back.
fn release_kitty_for_main_screen() -> Option<KeyboardEnhancementFlags> {
    let flags = crate::terminal::pushed_kitty_flags();
    crate::terminal::take_kitty_flags_pushed().then_some(flags)
}

/// Record the re-pushed flags again so later suspends and teardown pop them once, on the alt screen.
fn reclaim_kitty(flags: Option<KeyboardEnhancementFlags>) {
    if let Some(flags) = flags {
        crate::terminal::set_pushed_kitty_flags(flags);
    }
}

fn write_one(seq: &str) {
    xai_grok_shell::util::with_locked_stderr(|stderr| {
        use std::io::Write as _;
        let _ = stderr.write_all(seq.as_bytes());
        let _ = stderr.flush();
    });
}

/// Leave the alt screen and print the transcript into native scrollback.
/// Input stays parked from before the entry write until the print is queued, so no key is read against a half-switched terminal.
pub(crate) fn enter(
    app: &mut AppView,
    terminal: &mut PagerTerminal,
    input_paused: &AtomicBool,
    reader_parked: &AtomicBool,
) -> Result<(), String> {
    if app.copy_mode.is_some() || !app.screen_mode.is_fullscreen() {
        return Ok(());
    }
    super::mode_switch::park_and_drain(terminal, input_paused, reader_parked)?;
    let capture_was_on = super::MOUSE_CAPTURE_ENABLED.swap(false, Ordering::AcqRel);
    let kitty = release_kitty_for_main_screen();
    let mut entry = enter_sequence(kitty.is_some());
    if crate::terminal::terminal_context().mouse_reporting_leaks_as_raw_text() {
        entry.push_str(&String::from_utf8_lossy(
            xai_crash_handler::terminal::MOUSE_TRACKING_RESET,
        ));
    }
    write_one(&entry);
    #[cfg(windows)]
    {
        xai_grok_shell::util::with_locked_stderr(|stderr| {
            let _ = crossterm::execute!(stderr, crossterm::event::DisableMouseCapture);
        });
        super::win_native_selection::enable_native_selection();
    }
    // Teardown and the crash handler must not leave an alt screen the terminal is no longer on.
    super::set_current_screen_mode(ScreenMode::Minimal);
    xai_crash_handler::terminal::set_main_screen_active(true);
    if !cfg!(windows) && TtyCursor::available() {
        // The inline viewport's cursor query below must read its own reply, not a late one left by an earlier query.
        let _ = probe_cursor(&mut TtyCursor, true);
    }
    if let Err(error) = terminal.set_viewport(ratatui::Viewport::Inline(1)) {
        write_one(&exit_sequence(capture_was_on, kitty));
        reclaim_kitty(kitty);
        super::MOUSE_CAPTURE_ENABLED.store(capture_was_on, Ordering::Release);
        super::set_current_screen_mode(ScreenMode::Fullscreen);
        xai_crash_handler::terminal::set_main_screen_active(false);
        input_paused.store(false, Ordering::Release);
        return Err(format!("couldn't leave the full-screen view: {error}"));
    }
    let printed = match crate::minimal_hook::hooks() {
        Some(hooks) => (hooks.copy_print)(
            app,
            terminal,
            banner(crate::terminal::terminal_context().brand),
        ),
        None => Ok(()),
    };
    if let Err(error) = printed {
        tracing::warn!(%error, "copy mode: transcript print failed");
    }
    let _ = ratatui::backend::Backend::flush(terminal.backend_mut());
    let mut session = CopyModeSession::new(capture_was_on, kitty.is_some());
    session.kitty_flags = kitty;
    app.copy_mode = Some(session);
    input_paused.store(false, Ordering::Release);
    Ok(())
}

/// Return to the alt screen. `replay` is what `on_batch` kept; anything read before the fence reply joins it through `fence_filter`.
pub(crate) fn exit(
    app: &mut AppView,
    terminal: &mut PagerTerminal,
    input_paused: &AtomicBool,
    reader_parked: &AtomicBool,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
    mut replay: Vec<TimedInputEvent>,
) -> Vec<TimedInputEvent> {
    let Some(session) = app.copy_mode.take() else {
        return replay;
    };
    // A reader that missed the park gets one more try; a second miss falls back to the drop window.
    let parked = super::mode_switch::park_and_drain(terminal, input_paused, reader_parked)
        .or_else(|_| super::mode_switch::park_and_drain(terminal, input_paused, reader_parked))
        .is_ok();
    let fence = exit_fence(parked, cfg!(windows));
    let kitty = session.kitty_flags;
    write_one(&exit_sequence(session.capture_was_on, kitty));
    reclaim_kitty(kitty);
    #[cfg(windows)]
    if session.capture_was_on {
        xai_grok_shell::util::with_locked_stderr(|stderr| {
            let _ = crossterm::execute!(stderr, crossterm::event::EnableMouseCapture);
        });
    }
    super::MOUSE_CAPTURE_ENABLED.store(session.capture_was_on, Ordering::Release);
    super::set_current_screen_mode(ScreenMode::Fullscreen);
    xai_crash_handler::terminal::set_main_screen_active(false);
    if let Err(error) = terminal.set_viewport(ratatui::Viewport::Fullscreen) {
        tracing::warn!(%error, "copy mode: fullscreen viewport restore failed");
    }
    let mut late = Vec::new();
    drain_immediate(&mut late, input_rx);
    if parked && TtyCursor::available() {
        if fence == ExitFence::CursorReply {
            // Fence: the cursor-position reply comes after every byte typed before the restore landed.
            let _ = probe_cursor(&mut TtyCursor, EXIT_PROBE_RESTORES_CURSOR);
        }
        while crossterm::event::poll(std::time::Duration::ZERO).unwrap_or(false) {
            match crossterm::event::read() {
                Ok(event) => late.push(TimedInputEvent {
                    event,
                    arrived_at: std::time::Instant::now(),
                }),
                Err(_) => break,
            }
        }
    }
    replay.extend(fence_filter(late));
    app.copy_exit_fence = match fence {
        ExitFence::DropWindow(window) => Some(Instant::now() + window),
        ExitFence::CursorReply => None,
    };
    app.last_mouse_pos = None;
    input_paused.store(false, Ordering::Release);
    replay
}

#[cfg(test)]
#[path = "copy_mode_tests.rs"]
mod tests;
