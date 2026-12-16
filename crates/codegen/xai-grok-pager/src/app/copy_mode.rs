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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::copy_mode_input::{InputParser, Token};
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
/// Cursor replies a probe reads and drops before it gives up on seeing its own.
const MAX_STALE_CURSOR_REPLIES: usize = 4;
/// How long a probe waits for its own reply (as long as crossterm's `position()` would).
const CURSOR_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// After a probe that did not see its reply: how long it keeps reading leftover replies (its own late one among them).
const LEFTOVER_REPLY_GRACE: Duration = Duration::from_millis(100);
/// A gap this long with no input ends that read early, and bounds the wait for the rest of a sequence cut off mid-way.
const LEFTOVER_REPLY_QUIET: Duration = Duration::from_millis(25);
/// A sequence or paste cut off mid-way: how long the probe waits for its next byte before giving it up.
const MID_SEQUENCE_WAIT: Duration = Duration::from_millis(100);
/// Consecutive probes put their marker on different cells of the top row, so a late reply to one never names the next one's.
const PROBE_MARKERS: usize = 4;
static NEXT_PROBE_MARKER: AtomicUsize = AtomicUsize::new(0);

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

/// Why a probe did not see its own reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeMiss {
    /// The terminal size is unknown, so there is no marker cell.
    NoTerminal,
    /// The query could not be written in time.
    Unwritten,
    /// More older replies than [`MAX_STALE_CURSOR_REPLIES`] arrived first.
    TooManyStale,
    /// Nothing more arrived before the probe's deadline.
    TimedOut,
}

/// The fence an exit keeps after its probe. A probe that ended without its reply (gave up, timed out, or could not
/// write) proved nothing about the input, so the exit falls back to the drop window a failed park gets. A Ctrl+C whose
/// bytes arrive after that window can still cancel; that residual is accepted.
pub(crate) fn fence_after_probe(fence: ExitFence, probe: &Result<usize, ProbeMiss>) -> ExitFence {
    match probe {
        Ok(_) => fence,
        Err(_) => ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW),
    }
}

/// The terminal side of a cursor-position probe, at the byte level: the probe reads the input itself.
pub(crate) trait CursorProbeIo {
    /// Columns and rows, if known.
    fn size(&mut self) -> Option<(u16, u16)>;
    /// Write to the terminal before `deadline`; `false` if it was not written in full.
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> bool;
    /// The next input byte, or `None` once `deadline` passes.
    fn read_byte(&mut self, deadline: Instant) -> Option<u8>;
}

/// What a probe saw: `Ok` carries how many older replies it dropped; `input` is everything else it read, in order.
#[derive(Debug)]
pub(crate) struct CursorProbe {
    pub(crate) result: Result<usize, ProbeMiss>,
    pub(crate) input: Vec<Event>,
    /// [`probe_cursor_position`] only: the cursor as the terminal reported it, before the marker move.
    pub(crate) position: Option<(u16, u16)>,
    /// The reply naming the marker was read (in the wait or among the leftovers), so no reply to this probe is in flight:
    /// a terminal answers in order.
    pub(crate) marker_seen: bool,
}

impl CursorProbe {
    /// A query was written and its reply never read: it may still arrive.
    pub(crate) fn left_reply_unread(&self) -> bool {
        !self.marker_seen && !matches!(self.result, Err(ProbeMiss::NoTerminal))
    }

    pub(crate) fn ok(&self) -> Option<usize> {
        self.result.ok()
    }

    pub(crate) fn is_ok(&self) -> bool {
        self.result.is_ok()
    }

    pub(crate) fn is_err(&self) -> bool {
        self.result.is_err()
    }
}

/// One cursor query at a marker cell, then read the input until a reply names the marker. Only a reply to this query
/// can, so an older reply still in flight (a timed-out query's late answer) is read and dropped instead of ending the
/// wait, and no second query is ever written. Every other byte read on the way was typed by the user; it comes back,
/// decoded and in order, in `input`. A probe that gives up keeps reading briefly so its own late reply and other
/// leftovers are not left for crossterm. `restore` puts the cursor back in the same write.
pub(crate) fn probe_cursor(io: &mut impl CursorProbeIo, restore: bool) -> CursorProbe {
    run_probe(io, restore, false)
}

/// The entry probe: where the cursor is, without trusting the oldest reply. One write queries the cursor in place, then
/// at a marker cell, then puts it back. A terminal answers in order, so the reply just before the marker's answers the
/// first query and every reply before it is older. `position` is that reply.
pub(crate) fn probe_cursor_position(io: &mut impl CursorProbeIo) -> CursorProbe {
    run_probe(io, true, true)
}

fn run_probe(io: &mut impl CursorProbeIo, restore: bool, report_position: bool) -> CursorProbe {
    let mut probe = CursorProbe {
        result: Err(ProbeMiss::NoTerminal),
        input: Vec::new(),
        position: None,
        marker_seen: false,
    };
    let Some((width, _)) = io.size() else {
        return probe;
    };
    // Top right: cells the cursor rarely rests on, so an older reply is unlikely to name them.
    let slot = NEXT_PROBE_MARKER.fetch_add(1, Ordering::Relaxed) % PROBE_MARKERS;
    let marker = (width.saturating_sub(1 + slot as u16), 0);
    let mut query = String::new();
    if report_position {
        query.push_str("\x1b[6n");
    }
    if restore {
        let _ = crossterm::cursor::SavePosition.write_ansi(&mut query);
    }
    let _ = crossterm::cursor::MoveTo(marker.0, marker.1).write_ansi(&mut query);
    query.push_str("\x1b[6n");
    if restore {
        let _ = crossterm::cursor::RestorePosition.write_ansi(&mut query);
    }
    let deadline = Instant::now() + CURSOR_PROBE_TIMEOUT;
    if !io.write(query.as_bytes(), deadline) {
        probe.result = Err(ProbeMiss::Unwritten);
        return probe;
    }
    let mut parser = InputParser::default();
    // The position query's own reply is one more before the marker's.
    let bound = MAX_STALE_CURSOR_REPLIES + usize::from(report_position);
    let mut before_marker: usize = 0;
    let mut last_before_marker = None;
    probe.result = loop {
        let Some(byte) = io.read_byte(deadline) else {
            break Err(ProbeMiss::TimedOut);
        };
        let mut answered = false;
        for token in parser.push(byte) {
            match token {
                Token::Cursor(reply) if reply == marker && !answered => answered = true,
                Token::Cursor(reply) => {
                    if !answered {
                        last_before_marker = Some(reply);
                    }
                    before_marker += 1;
                }
                Token::Event(event) => probe.input.push(event),
            }
        }
        if answered {
            probe.marker_seen = true;
            if report_position {
                probe.position = last_before_marker;
            }
            break Ok(before_marker.saturating_sub(usize::from(report_position)));
        }
        if before_marker > bound {
            break Err(ProbeMiss::TooManyStale);
        }
    };
    read_leftovers(io, &mut parser, &mut probe, marker);
    probe
}

/// After the marker's reply: finish a sequence cut off mid-way. After a probe that gave up: also read leftover replies
/// for a short grace. A sequence or paste in progress always gets [`MID_SEQUENCE_WAIT`] for its next byte, so a read
/// boundary inside it never splits it into a lone Esc and stray text.
fn read_leftovers(
    io: &mut impl CursorProbeIo,
    parser: &mut InputParser,
    probe: &mut CursorProbe,
    marker: (u16, u16),
) {
    let start = Instant::now();
    let grace_end = start + LEFTOVER_REPLY_GRACE;
    let hard_end = start + CURSOR_PROBE_TIMEOUT;
    let gave_up = probe.result.is_err();
    loop {
        let mid_sequence = !parser.is_idle();
        if !gave_up && !mid_sequence {
            break;
        }
        let now = Instant::now();
        let until = if mid_sequence {
            (now + MID_SEQUENCE_WAIT).min(hard_end)
        } else {
            (now + LEFTOVER_REPLY_QUIET).min(grace_end)
        };
        let Some(byte) = io.read_byte(until) else {
            break;
        };
        for token in parser.push(byte) {
            match token {
                Token::Event(event) => probe.input.push(event),
                Token::Cursor(reply) => probe.marker_seen |= reply == marker,
            }
        }
    }
    for token in parser.finish() {
        if let Token::Event(event) = token {
            probe.input.push(event);
        }
    }
}

/// Ask the terminal nothing more once a probe left its reply unread: that reply may still arrive, land in crossterm's
/// queue (which only a crossterm cursor query reads), and be taken there for the cursor. From then on every inline
/// viewport anchors without asking (xai-ratatui-inline `Terminal::forbid_cursor_queries`).
pub(crate) fn note_unread_reply<B: ratatui::backend::Backend>(
    terminal: &mut xai_ratatui_inline::Terminal<B>,
    probe: &CursorProbe,
) {
    if probe.left_reply_unread() && !terminal.cursor_queries_forbidden() {
        tracing::info!(result = ?probe.result, "cursor probe reply unread; no more cursor queries");
        terminal.forbid_cursor_queries();
    }
}

/// The bottom row. An inline viewport anchored there sits on the last rows after appending its own height in newlines
/// from the real cursor, so its top is never above the real cursor row (xai-ratatui-inline `inline_area_at`).
fn bottom_anchor<B: ratatui::backend::Backend>(
    terminal: &xai_ratatui_inline::Terminal<B>,
) -> std::io::Result<ratatui::layout::Position> {
    let size = terminal.backend().size()?;
    Ok(ratatui::layout::Position::new(
        0,
        size.height.saturating_sub(1),
    ))
}

/// Place an inline viewport of `height` rows. With a tty to probe (`io`, reader parked), the tty-fd probe's own reply
/// anchors it; with no reply, the bottom row does, and no query is written again. Without a tty (raw mode off) the
/// viewport's own query runs, which the terminal refuses once any probe left a reply unread. `input` is what the probe read.
pub(crate) fn anchor_inline_viewport<B: ratatui::backend::Backend>(
    terminal: &mut xai_ratatui_inline::Terminal<B>,
    height: u16,
    io: Option<&mut impl CursorProbeIo>,
) -> (std::io::Result<()>, Vec<Event>) {
    let Some(io) = io else {
        return (
            terminal.set_viewport(ratatui::Viewport::Inline(height)),
            Vec::new(),
        );
    };
    let probe = probe_cursor_position(io);
    note_unread_reply(terminal, &probe);
    let anchor = match probe.position {
        Some((x, y)) => Ok(ratatui::layout::Position::new(x, y)),
        None => bottom_anchor(terminal),
    };
    let placed = anchor.and_then(|anchor| terminal.set_inline_viewport_at(height, anchor));
    (placed, probe.input)
}

/// The cursor as the tty-fd probe read it, or `None`; never a crossterm cursor query. The input it read is dropped:
/// the suspend path that calls this discards input typed around the child.
pub(crate) fn read_cursor_position<B: ratatui::backend::Backend>(
    terminal: &mut xai_ratatui_inline::Terminal<B>,
    io: Option<&mut impl CursorProbeIo>,
) -> Option<(u16, u16)> {
    let probe = probe_cursor_position(io?);
    note_unread_reply(terminal, &probe);
    probe.position
}

/// [`anchor_inline_viewport`] on the real tty: crossterm's already-decoded events come first, then what the probe read.
/// The reader must be parked.
pub(crate) fn anchor_inline_viewport_on_tty(
    terminal: &mut PagerTerminal,
    height: u16,
) -> (std::io::Result<()>, Vec<TimedInputEvent>) {
    let mut held = Vec::new();
    let mut tty = TtyCursor::open();
    if tty.is_some() {
        drain_crossterm(&mut held);
    }
    let (placed, input) = anchor_inline_viewport(terminal, height, tty.as_mut());
    let read_at = Instant::now();
    held.extend(input.into_iter().map(|event| TimedInputEvent {
        event,
        arrived_at: read_at,
    }));
    (placed, held)
}

/// [`read_cursor_position`] on the real tty. The reader must be parked.
pub(crate) fn read_cursor_position_on_tty(terminal: &mut PagerTerminal) -> Option<(u16, u16)> {
    read_cursor_position(terminal, TtyCursor::open().as_mut())
}

/// Input the entry probe read goes back on the reader's queue: behind what the reader sent before it parked, ahead of
/// anything it reads once it resumes.
pub(crate) fn hand_back(
    input_replay: Option<&tokio::sync::mpsc::WeakUnboundedSender<TimedInputEvent>>,
    held: Vec<TimedInputEvent>,
) {
    if held.is_empty() {
        return;
    }
    let Some(tx) = input_replay.and_then(|weak| weak.upgrade()) else {
        tracing::warn!(
            dropped = held.len(),
            "copy mode: no input queue for keys read at entry"
        );
        return;
    };
    for event in held {
        let _ = tx.send(event);
    }
}

/// The exit probe puts the cursor back where the restored alt screen left it, so it is not seen at the marker
/// before the repaint.
const EXIT_PROBE_RESTORES_CURSOR: bool = true;

/// The real terminal: the probe writes on the TUI's own output path and reads the tty input crossterm reads, so the
/// reader must be parked.
struct TtyCursor {
    input: crate::terminal::raw_input::RawTtyInput,
}

impl TtyCursor {
    /// Outside raw mode (tests, a torn-down terminal) there is no tty to probe.
    fn open() -> Option<Self> {
        // The Windows console reads the cursor through WinAPI: no reply to queue, nothing to probe.
        if cfg!(windows) || !crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            return None;
        }
        crate::terminal::raw_input::RawTtyInput::open().map(|input| Self { input })
    }
}

impl CursorProbeIo for TtyCursor {
    fn size(&mut self) -> Option<(u16, u16)> {
        crossterm::terminal::size().ok()
    }

    fn write(&mut self, bytes: &[u8], deadline: Instant) -> bool {
        crate::terminal::raw_input::write_until(bytes, deadline)
    }

    fn read_byte(&mut self, deadline: Instant) -> Option<u8> {
        self.input.read_byte_until(deadline)
    }
}

/// Events crossterm has already read and decoded; they are older than anything still unread on the tty.
fn drain_crossterm(late: &mut Vec<TimedInputEvent>) {
    while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
        match crossterm::event::read() {
            Ok(event) => late.push(TimedInputEvent {
                event,
                arrived_at: Instant::now(),
            }),
            Err(_) => break,
        }
    }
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
    input_replay: Option<&tokio::sync::mpsc::WeakUnboundedSender<TimedInputEvent>>,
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
    // The copy print lands where the viewport is anchored. An older cursor reply taken for the cursor would anchor it
    // above the real cursor and print over the output already on the main screen, so the entry reads its own reply.
    let (placed, held) = anchor_inline_viewport_on_tty(terminal, 1);
    if let Err(error) = placed {
        write_one(&exit_sequence(capture_was_on, kitty));
        reclaim_kitty(kitty);
        super::MOUSE_CAPTURE_ENABLED.store(capture_was_on, Ordering::Release);
        super::set_current_screen_mode(ScreenMode::Fullscreen);
        xai_crash_handler::terminal::set_main_screen_active(false);
        hand_back(input_replay, held);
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
    hand_back(input_replay, held);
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
    let mut fence = fence;
    if parked && let Some(mut tty) = TtyCursor::open() {
        drain_crossterm(&mut late);
        if fence == ExitFence::CursorReply {
            // Fence: the cursor-position reply comes after every byte typed before the restore landed.
            let probe = probe_cursor(&mut tty, EXIT_PROBE_RESTORES_CURSOR);
            note_unread_reply(terminal, &probe);
            let read_at = Instant::now();
            late.extend(probe.input.into_iter().map(|event| TimedInputEvent {
                event,
                arrived_at: read_at,
            }));
            fence = fence_after_probe(fence, &probe.result);
        }
        drain_crossterm(&mut late);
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
