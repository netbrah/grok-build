//! Copy mode: leave the alternate screen, print the transcript into the terminal's own scrollback, and hand the mouse
//! to the terminal so a plain drag selects and the terminal's copy key copies. The next key press comes back.
//!
//! The terminal-facing writes are single ordered writes (mouse off before `?1049l`; `?1049h` before mouse on), the
//! print is queued before input is read again, and a key that ends copy mode is handled once, after the restore.
//! A Ctrl+C typed in the copy view never reaches the session: it ends copy mode only, and the exit fence drops any
//! Ctrl+C read before the terminal answered the post-restore cursor query.

use crossterm::Command as _;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
};

use std::sync::atomic::{AtomicBool, Ordering};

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
    events
        .into_iter()
        .filter(|timed| match &timed.event {
            Event::Mouse(_) => false,
            Event::Key(key) => !is_ctrl_c(key),
            _ => true,
        })
        .collect()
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
    let parked = super::mode_switch::park_and_drain(terminal, input_paused, reader_parked).is_ok();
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
    if parked {
        // Fence: the cursor-position reply comes after every byte typed before the restore landed.
        let _ = crossterm::cursor::position();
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
    app.last_mouse_pos = None;
    input_paused.store(false, Ordering::Release);
    replay
}

#[cfg(test)]
#[path = "copy_mode_tests.rs"]
mod tests;
