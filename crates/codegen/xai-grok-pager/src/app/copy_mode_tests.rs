//! Unit tests for [`super`] (copy mode's input routing, fence, banner and terminal writes).

use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

fn key(code: KeyCode, modifiers: KeyModifiers) -> TimedInputEvent {
    TimedInputEvent::now(Event::Key(KeyEvent::new(code, modifiers)))
}

fn release(code: KeyCode) -> TimedInputEvent {
    let mut k = KeyEvent::new(code, KeyModifiers::NONE);
    k.kind = KeyEventKind::Release;
    TimedInputEvent::now(Event::Key(k))
}

fn mouse(kind: MouseEventKind) -> TimedInputEvent {
    TimedInputEvent::now(Event::Mouse(MouseEvent {
        kind,
        column: 3,
        row: 4,
        modifiers: KeyModifiers::NONE,
    }))
}

fn ctrl_c() -> TimedInputEvent {
    key(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

fn events(replay: &[TimedInputEvent]) -> Vec<Event> {
    replay.iter().map(|e| e.event.clone()).collect()
}

fn session() -> CopyModeSession {
    CopyModeSession::new(true, true)
}

#[test]
fn mouse_focus_and_key_releases_stay_in_copy_mode() {
    let mut s = session();
    let batch = vec![
        mouse(MouseEventKind::Down(MouseButton::Left)),
        mouse(MouseEventKind::Drag(MouseButton::Left)),
        mouse(MouseEventKind::Up(MouseButton::Left)),
        mouse(MouseEventKind::ScrollUp),
        TimedInputEvent::now(Event::FocusLost),
        TimedInputEvent::now(Event::FocusGained),
        release(KeyCode::Char('/')),
    ];
    assert!(s.on_batch(batch).is_none());
}

#[test]
fn a_plain_key_exits_and_is_replayed_once() {
    let mut s = session();
    let replay = s
        .on_batch(vec![key(KeyCode::Char('k'), KeyModifiers::NONE)])
        .expect("a key press leaves copy mode");
    assert_eq!(
        events(&replay),
        vec![Event::Key(KeyEvent::new(
            KeyCode::Char('k'),
            KeyModifiers::NONE
        ))]
    );
}

#[test]
fn an_arrow_exits_and_is_replayed_not_scrolled() {
    let mut s = session();
    let replay = s
        .on_batch(vec![
            mouse(MouseEventKind::ScrollDown),
            key(KeyCode::Up, KeyModifiers::NONE),
        ])
        .expect("Up leaves copy mode");
    assert_eq!(
        events(&replay),
        vec![Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))]
    );
}

#[test]
fn ctrl_c_exits_and_is_swallowed() {
    let mut s = session();
    let replay = s.on_batch(vec![ctrl_c()]).expect("Ctrl+C leaves copy mode");
    assert!(
        replay.is_empty(),
        "Ctrl+C in copy mode never cancels: {replay:?}"
    );
}

#[test]
fn the_hotkey_exits_only() {
    for (code, modifiers) in [
        (KeyCode::Char('/'), KeyModifiers::CONTROL),
        (KeyCode::Char('_'), KeyModifiers::CONTROL),
        (
            KeyCode::Char('_'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        (KeyCode::Char('7'), KeyModifiers::CONTROL),
    ] {
        let mut s = session();
        let replay = s
            .on_batch(vec![key(code, modifiers)])
            .expect("hotkey leaves");
        assert!(
            replay.is_empty(),
            "hotkey must not re-enter: {code:?} {modifiers:?}"
        );
    }
}

#[test]
fn later_events_in_the_exit_batch_pass_the_fence() {
    let mut s = session();
    let replay = s
        .on_batch(vec![
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            ctrl_c(),
            mouse(MouseEventKind::Up(MouseButton::Left)),
            key(KeyCode::Char('b'), KeyModifiers::NONE),
        ])
        .expect("leaves");
    assert_eq!(
        events(&replay),
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
        ]
    );
}

#[test]
fn fence_filter_drops_ctrl_c_and_mouse_and_keeps_order() {
    let kept = fence_filter(vec![
        key(KeyCode::Char('x'), KeyModifiers::NONE),
        ctrl_c(),
        mouse(MouseEventKind::Down(MouseButton::Left)),
        TimedInputEvent::now(Event::Paste("p".into())),
        key(KeyCode::Enter, KeyModifiers::NONE),
    ]);
    assert_eq!(
        events(&kept),
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            Event::Paste("p".into()),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ]
    );
}

#[test]
fn a_resize_while_out_is_replayed_before_the_exit_key() {
    let mut s = session();
    assert!(
        s.on_batch(vec![TimedInputEvent::now(Event::Resize(100, 30))])
            .is_none()
    );
    assert!(
        s.on_batch(vec![TimedInputEvent::now(Event::Resize(120, 40))])
            .is_none()
    );
    let replay = s
        .on_batch(vec![key(KeyCode::Char('q'), KeyModifiers::NONE)])
        .expect("leaves");
    assert_eq!(
        events(&replay),
        vec![
            Event::Resize(120, 40),
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        ]
    );
}

#[test]
fn a_paste_exits_and_is_replayed() {
    let mut s = session();
    let replay = s
        .on_batch(vec![TimedInputEvent::now(Event::Paste("hello".into()))])
        .expect("a paste leaves copy mode");
    assert_eq!(events(&replay), vec![Event::Paste("hello".into())]);
}

#[test]
fn copy_mode_key_matches_ctrl_slash_and_its_legacy_encodings_only() {
    assert!(is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('/'),
        KeyModifiers::CONTROL
    )));
    assert!(is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('_'),
        KeyModifiers::CONTROL
    )));
    assert!(is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('_'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));
    assert!(is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('7'),
        KeyModifiers::CONTROL
    )));
    assert!(!is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('/'),
        KeyModifiers::NONE
    )));
    assert!(!is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('/'),
        KeyModifiers::CONTROL | KeyModifiers::ALT
    )));
    assert!(!is_copy_mode_key(&KeyEvent::new(
        KeyCode::Char('7'),
        KeyModifiers::NONE
    )));
}

#[test]
fn teardown_cannot_pop_kitty_on_the_main_screen_and_exit_restores_it() {
    let disambiguate = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
    let prev = crate::terminal::pushed_kitty_flags();
    crate::terminal::set_pushed_kitty_flags(disambiguate);
    let held = release_kitty_for_main_screen();
    let during = crate::terminal::kitty_flags_pushed();
    reclaim_kitty(held);
    let after = crate::terminal::pushed_kitty_flags();
    crate::terminal::set_pushed_kitty_flags(prev);
    assert_eq!(held, Some(disambiguate));
    assert!(!during, "teardown must see nothing left to pop while out");
    assert_eq!(after, disambiguate);
}

#[test]
fn banner_names_the_copy_key_per_terminal() {
    // banner() names \u{2318}C only when grok runs on macOS (see cmd_c_banner_only_when_grok_runs_on_macos).
    let cmd = if cfg!(target_os = "macos") {
        "Copy mode: drag to select, \u{2318}C to copy. Any key to go back."
    } else {
        "Copy mode: drag to select, then copy. Any key to go back."
    };
    for brand in [
        TerminalName::AppleTerminal,
        TerminalName::Iterm2,
        TerminalName::Ghostty,
        TerminalName::Kitty,
    ] {
        assert_eq!(banner(brand), cmd, "{brand:?}");
    }
    assert_eq!(
        banner(TerminalName::WindowsTerminal),
        "Copy mode: drag to select, Ctrl+C to copy. Any key to go back."
    );
    for brand in [
        TerminalName::Unknown,
        TerminalName::VsCode,
        TerminalName::Cursor,
    ] {
        assert_eq!(
            banner(brand),
            "Copy mode: drag to select, then copy. Any key to go back.",
            "{brand:?}"
        );
    }
}

#[test]
fn cmd_c_banner_only_when_grok_runs_on_macos() {
    let cmd = "Copy mode: drag to select, \u{2318}C to copy. Any key to go back.";
    let generic = "Copy mode: drag to select, then copy. Any key to go back.";
    for brand in [
        TerminalName::AppleTerminal,
        TerminalName::Iterm2,
        TerminalName::Ghostty,
        TerminalName::Kitty,
    ] {
        assert_eq!(banner_for(brand, true), cmd, "{brand:?} on macOS");
        assert_eq!(banner_for(brand, false), generic, "{brand:?} off macOS");
    }
    for macos in [true, false] {
        assert_eq!(
            banner_for(TerminalName::WindowsTerminal, macos),
            "Copy mode: drag to select, Ctrl+C to copy. Any key to go back."
        );
        assert_eq!(banner_for(TerminalName::Unknown, macos), generic);
        assert_eq!(banner_for(TerminalName::VsCode, macos), generic);
    }
    assert_eq!(
        banner(TerminalName::Ghostty),
        banner_for(TerminalName::Ghostty, cfg!(target_os = "macos"))
    );
}

fn pos(haystack: &str, needle: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} missing from {haystack:?}"))
}

#[test]
fn entry_turns_mouse_off_and_pops_kitty_before_leaving_the_alt_screen() {
    let seq = enter_sequence(true);
    let leave = pos(&seq, "\x1b[?1049l");
    for mode in ["\x1b[?1000l", "\x1b[?1002l", "\x1b[?1003l", "\x1b[?1006l"] {
        assert!(pos(&seq, mode) < leave, "{mode:?} before ?1049l");
    }
    assert!(pos(&seq, "\x1b[<1u") < leave, "kitty pop on the alt screen");
    assert!(seq.ends_with("\x1b[?1049l"), "{seq:?}");
    assert!(
        !seq.contains("\x1b[3J"),
        "never clears the user's scrollback"
    );
    assert!(
        !enter_sequence(false).contains("\x1b[<"),
        "no pop when nothing was pushed"
    );
}

#[test]
fn exit_enters_the_alt_screen_before_mouse_and_kitty() {
    let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
    let seq = exit_sequence(true, Some(flags));
    let enter = pos(&seq, "\x1b[?1049h");
    assert_eq!(enter, 0, "alt screen first: {seq:?}");
    assert!(pos(&seq, "\x1b[?1000h") > enter);
    assert!(pos(&seq, "\x1b[?1006h") > enter);
    assert!(
        pos(&seq, "\x1b[>1u") > enter,
        "kitty flags re-pushed on the alt screen"
    );

    let off = exit_sequence(false, None);
    assert!(off.starts_with("\x1b[?1049h"));
    assert!(
        !off.contains("\x1b[?1000h"),
        "a capture-off user stays off: {off:?}"
    );
    assert!(!off.contains("\x1b[>"), "no push when nothing was pushed");
}

/// Serializes tests that touch process-wide terminal state (stderr fd, screen mode, kitty record).
static GLOBAL_TERMINAL_STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
fn with_captured_stderr(f: impl FnOnce()) -> String {
    use std::io::Read as _;
    use std::os::unix::io::FromRawFd as _;
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
    let saved = unsafe { libc::dup(2) };
    assert!(saved >= 0);
    assert_eq!(unsafe { libc::dup2(fds[1], 2) }, 2);
    unsafe { libc::close(fds[1]) };
    f();
    let _ = std::io::Write::flush(&mut std::io::stderr());
    assert_eq!(unsafe { libc::dup2(saved, 2) }, 2);
    unsafe { libc::close(saved) };
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut out = Vec::new();
    reader.read_to_end(&mut out).expect("read captured stderr");
    String::from_utf8_lossy(&out).into_owned()
}

/// Runs `f` with a fake reader that parks whenever input is paused.
fn with_parking_reader<T>(f: impl FnOnce(&AtomicBool, &AtomicBool) -> T) -> T {
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                if input_paused.load(Ordering::Acquire) {
                    reader_parked.store(true, Ordering::Release);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let out = f(&input_paused, &reader_parked);
        stop.store(true, Ordering::Release);
        out
    })
}

fn fullscreen_app() -> AppView {
    let mut app = crate::app::app_view::tests::test_app_with_agent();
    app.screen_mode = ScreenMode::Fullscreen;
    app
}

#[cfg(unix)]
#[test]
fn quit_from_copy_mode_turns_mouse_off_without_leaving_the_alt_screen_or_popping_kitty() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev_mode = crate::app::current_screen_mode();
    let prev_kitty = crate::terminal::pushed_kitty_flags();
    let prev_capture = crate::app::MOUSE_CAPTURE_ENABLED.swap(false, Ordering::AcqRel);
    // The state copy-mode entry leaves behind: main screen recorded, kitty flags popped there.
    crate::app::set_current_screen_mode(ScreenMode::Minimal);
    crate::terminal::set_pushed_kitty_flags(KeyboardEnhancementFlags::empty());
    xai_crash_handler::terminal::set_main_screen_active(true);
    let out = with_captured_stderr(|| {
        crate::app::terminal_restore::emit_terminal_teardown_sequences(
            crate::app::current_screen_mode(),
            None,
        );
    });
    xai_crash_handler::terminal::set_main_screen_active(false);
    crate::app::set_current_screen_mode(prev_mode);
    crate::terminal::set_pushed_kitty_flags(prev_kitty);
    crate::app::MOUSE_CAPTURE_ENABLED.store(prev_capture, Ordering::Release);
    assert!(out.contains("\x1b[?1000l"), "mouse tracking off: {out:?}");
    assert!(
        !out.contains("\x1b[?1049l"),
        "already on the main screen: {out:?}"
    );
    assert!(
        !out.contains("\x1b[<u"),
        "kitty flags were popped on the alt screen: {out:?}"
    );
}

#[test]
fn entry_that_cannot_park_the_reader_stays_fullscreen_with_no_state_change() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = fullscreen_app();
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    let prev_mode = crate::app::current_screen_mode();
    let prev_kitty = crate::terminal::pushed_kitty_flags();
    let prev_capture = crate::app::MOUSE_CAPTURE_ENABLED.swap(true, Ordering::AcqRel);
    crate::app::set_current_screen_mode(ScreenMode::Fullscreen);
    crate::terminal::set_pushed_kitty_flags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    // No reader acknowledges the park, so entry fails before any terminal write.
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let result = enter(&mut app, &mut terminal, &input_paused, &reader_parked, None);
    let after = (
        crate::app::current_screen_mode(),
        crate::terminal::pushed_kitty_flags(),
        crate::app::MOUSE_CAPTURE_ENABLED.load(Ordering::Acquire),
        input_paused.load(Ordering::Acquire),
    );
    crate::app::set_current_screen_mode(prev_mode);
    crate::terminal::set_pushed_kitty_flags(prev_kitty);
    crate::app::MOUSE_CAPTURE_ENABLED.store(prev_capture, Ordering::Release);
    assert!(result.is_err(), "entry must report the park failure");
    assert!(app.copy_mode.is_none(), "not in copy mode");
    assert_eq!(app.screen_mode, ScreenMode::Fullscreen);
    assert_eq!(
        after.0,
        ScreenMode::Fullscreen,
        "teardown still sees fullscreen"
    );
    assert_eq!(
        after.1,
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
        "kitty record untouched"
    );
    assert!(after.2, "mouse capture untouched");
    assert!(!after.3, "input resumed");
}

#[cfg(unix)]
#[test]
fn entry_whose_viewport_switch_fails_rolls_back_to_fullscreen() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = fullscreen_app();
    // With no tty the viewport now anchors on the bottom row without asking (round 7), so the switch is made to fail.
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    FAIL_ENTRY_VIEWPORT.set(true);
    let prev_mode = crate::app::current_screen_mode();
    let prev_kitty = crate::terminal::pushed_kitty_flags();
    let prev_capture = crate::app::MOUSE_CAPTURE_ENABLED.swap(true, Ordering::AcqRel);
    crate::app::set_current_screen_mode(ScreenMode::Fullscreen);
    crate::terminal::set_pushed_kitty_flags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    let mut result = Ok(());
    let out = with_captured_stderr(|| {
        with_parking_reader(|paused, parked| {
            result = enter(&mut app, &mut terminal, paused, parked, None);
        });
    });
    FAIL_ENTRY_VIEWPORT.set(false);
    let after = (
        crate::app::current_screen_mode(),
        crate::terminal::pushed_kitty_flags(),
        crate::app::MOUSE_CAPTURE_ENABLED.load(Ordering::Acquire),
    );
    crate::app::set_current_screen_mode(prev_mode);
    crate::terminal::set_pushed_kitty_flags(prev_kitty);
    crate::app::MOUSE_CAPTURE_ENABLED.store(prev_capture, Ordering::Release);
    assert!(
        result.is_err(),
        "no tty: the inline viewport fails: {out:?}"
    );
    assert!(app.copy_mode.is_none(), "not in copy mode");
    assert_eq!(after.0, ScreenMode::Fullscreen, "rolled back to fullscreen");
    assert_eq!(
        after.1,
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
        "kitty record restored"
    );
    assert!(after.2, "mouse capture restored");
    let leave = pos(&out, "\x1b[?1049l");
    assert!(
        out[leave..].contains("\x1b[?1049h"),
        "the rollback re-enters the alt screen: {out:?}"
    );
}

/// Exit with nobody parking the reader: records the CURRENT behaviour (the fence is skipped, held for formal's ruling).
#[test]
fn exit_without_a_parked_reader_keeps_queued_input_and_drops_ctrl_c_and_mouse() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = fullscreen_app();
    app.copy_mode = Some(CopyModeSession::new(true, false));
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(key(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .unwrap();
    tx.send(TimedInputEvent::now(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    })))
    .unwrap();
    tx.send(key(KeyCode::Char('x'), KeyModifiers::NONE))
        .unwrap();
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let replay = exit(
        &mut app,
        &mut terminal,
        &input_paused,
        &reader_parked,
        &mut rx,
        vec![key(KeyCode::Char('k'), KeyModifiers::NONE)],
    );
    let codes: Vec<KeyCode> = replay
        .iter()
        .filter_map(|t| match &t.event {
            Event::Key(k) => Some(k.code),
            _ => None,
        })
        .collect();
    assert!(app.copy_mode.is_none());
    assert_eq!(
        codes,
        vec![KeyCode::Char('k'), KeyCode::Char('x')],
        "replay first, then queued input minus Ctrl+C and mouse"
    );
    assert!(!input_paused.load(Ordering::Acquire), "input resumed");
}

/// One thing the scripted terminal sends: a cursor reply (with whether it answers a query written during this test's
/// probe) or bytes the user typed.
#[derive(Debug)]
enum Sent {
    Reply((u16, u16), bool),
    /// A status report (`CSI 0 n`), with whether it answers a query written during this test's probe.
    Status(bool),
    Typed(Vec<u8>),
    /// Nothing more arrives for this long after the reader reaches it (a read boundary with a pause).
    Gap(std::time::Duration),
}

/// A terminal that answers each cursor query, in order, after anything it already sent; the probe reads its bytes.
struct ScriptedTerminal {
    cursor: (u16, u16),
    saved: Option<(u16, u16)>,
    answers: bool,
    /// Sent but not yet read, oldest first.
    queued: std::collections::VecDeque<Sent>,
    /// Bytes of the item being read.
    reading: std::collections::VecDeque<u8>,
    queries: usize,
    /// Reads that found nothing to read before their deadline.
    timeouts: usize,
    last_query_reply_fresh: Option<bool>,
    /// When the gap the reader has reached ends.
    gap_until: Option<std::time::Instant>,
}

impl ScriptedTerminal {
    fn new() -> Self {
        Self {
            cursor: (3, 4),
            saved: None,
            answers: true,
            queued: Default::default(),
            reading: Default::default(),
            queries: 0,
            timeouts: 0,
            last_query_reply_fresh: None,
            gap_until: None,
        }
    }

    fn with_stale_reply(mut self, reply: (u16, u16)) -> Self {
        self.queued.push_back(Sent::Reply(reply, false));
        self
    }

    /// A status report an earlier probe asked for, arriving late.
    fn with_stale_status(mut self) -> Self {
        self.queued.push_back(Sent::Status(false));
        self
    }

    fn with_typed(mut self, bytes: &[u8]) -> Self {
        self.queued.push_back(Sent::Typed(bytes.to_vec()));
        self
    }

    fn with_gap(mut self, millis: u64) -> Self {
        self.queued
            .push_back(Sent::Gap(std::time::Duration::from_millis(millis)));
        self
    }

    fn query(&mut self) {
        self.queries += 1;
        if self.answers {
            self.queued.push_back(Sent::Reply(self.cursor, true));
        }
    }
}

impl CursorProbeIo for ScriptedTerminal {
    fn write(&mut self, bytes: &[u8], _deadline: std::time::Instant) -> bool {
        let seq = std::str::from_utf8(bytes).expect("utf-8 writes");
        let mut rest = seq;
        while !rest.is_empty() {
            if let Some(tail) = rest.strip_prefix("\x1b7") {
                self.saved = Some(self.cursor);
                rest = tail;
            } else if let Some(tail) = rest.strip_prefix("\x1b8") {
                if let Some(saved) = self.saved {
                    self.cursor = saved;
                }
                rest = tail;
            } else if let Some(tail) = rest.strip_prefix("\x1b[6n") {
                self.query();
                rest = tail;
            } else if let Some(tail) = rest.strip_prefix("\x1b[5n") {
                self.queries += 1;
                if self.answers {
                    self.queued.push_back(Sent::Status(true));
                }
                rest = tail;
            } else if let Some(tail) = rest.strip_prefix("\x1b[") {
                let end = tail.find('H').expect("only cursor moves are scripted");
                let (row, col) = tail[..end].split_once(';').expect("row;col");
                self.cursor = (
                    col.parse::<u16>().unwrap() - 1,
                    row.parse::<u16>().unwrap() - 1,
                );
                rest = &tail[end + 1..];
            } else {
                panic!("unscripted write {rest:?}");
            }
        }
        true
    }

    fn read_byte(&mut self, deadline: std::time::Instant) -> Option<u8> {
        while self.reading.is_empty()
            && let Some(Sent::Gap(pause)) = self.queued.front()
        {
            let until = *self
                .gap_until
                .get_or_insert_with(|| std::time::Instant::now() + *pause);
            if until > deadline {
                std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
                self.timeouts += 1;
                return None;
            }
            std::thread::sleep(until.saturating_duration_since(std::time::Instant::now()));
            self.gap_until = None;
            self.queued.pop_front();
        }
        if self.reading.is_empty() {
            match self.queued.pop_front() {
                Some(Sent::Reply((col, row), fresh)) => {
                    self.last_query_reply_fresh = Some(fresh);
                    self.reading
                        .extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                }
                Some(Sent::Status(fresh)) => {
                    self.last_query_reply_fresh = Some(fresh);
                    self.reading.extend(b"\x1b[0n");
                }
                Some(Sent::Typed(bytes)) => self.reading.extend(bytes),
                Some(Sent::Gap(_)) => unreachable!("gaps are waited out above"),
                None => {
                    self.timeouts += 1;
                    return None;
                }
            }
        }
        self.reading.pop_front()
    }
}

#[test]
fn a_stale_cursor_reply_queued_before_the_fence_query_does_not_end_the_fence() {
    let mut term = ScriptedTerminal::new().with_stale_reply((0, 7));
    let result = probe_cursor(&mut term);
    assert_eq!(result.ok(), Some(1), "one stale reply read and dropped");
    assert_eq!(
        term.last_query_reply_fresh,
        Some(true),
        "the fence ends only on a reply to its own query"
    );
}

#[test]
fn the_cursor_probe_leaves_no_reply_queued_behind_it() {
    let mut term = ScriptedTerminal::new()
        .with_stale_reply((0, 7))
        .with_stale_reply((12, 2));
    assert!(probe_cursor(&mut term).is_ok());
    assert!(
        term.queued.is_empty(),
        "the next query must not read a leftover: {:?}",
        term.queued
    );
}

#[test]
fn with_no_stale_reply_the_cursor_probe_costs_one_round_trip() {
    let mut term = ScriptedTerminal::new();
    assert_eq!(probe_cursor(&mut term).ok(), Some(0));
    assert_eq!(term.queries, 1);
    assert!(term.queued.is_empty());
}

#[test]
fn the_entry_probe_puts_the_cursor_back_for_the_inline_viewport_query() {
    let mut term = ScriptedTerminal::new().with_stale_reply((0, 7));
    let probe = probe_cursor_position(&mut term);
    assert!(probe.is_ok());
    assert_eq!(probe.position, Some((3, 4)));
    assert_eq!(term.cursor, (3, 4), "cursor restored");
    assert!(term.queued.is_empty());
}

#[test]
fn cursor_replies_that_never_answer_the_probe_end_it_after_a_bound() {
    let mut term = ScriptedTerminal::new();
    for _ in 0..16 {
        term = term.with_stale_reply((0, 7));
    }
    let probe = probe_cursor(&mut term);
    assert!(probe.is_err(), "no fresh reply seen");
    assert_eq!(probe.result, Err(ProbeMiss::TooManyStale));
    // R-scm-o1: one query per probe, so the bound is on replies read, not on queries written.
    assert_eq!(term.queries, 1);
}

#[test]
fn a_terminal_that_never_answers_ends_the_probe_on_the_first_timeout() {
    let mut term = ScriptedTerminal::new();
    term.answers = false;
    assert!(probe_cursor(&mut term).is_err());
    assert_eq!(term.queries, 1);
}

#[test]
fn a_key_typed_between_two_stale_cursor_replies_is_replayed_in_order() {
    let mut term = ScriptedTerminal::new()
        .with_typed(b"a")
        .with_stale_reply((0, 7))
        .with_typed(b"b\x03")
        .with_stale_reply((12, 2))
        .with_typed("\u{e9}".as_bytes());
    let probe = probe_cursor(&mut term);
    assert_eq!(probe.ok(), Some(2));
    assert_eq!(
        probe.input,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Char('\u{e9}'), KeyModifiers::NONE)),
        ],
        "every byte that is not a cursor reply comes back, decoded and in order"
    );
}

#[test]
fn the_exit_fence_replays_the_bytes_its_probe_read_ahead_of_later_input() {
    let mut term = ScriptedTerminal::new()
        .with_stale_reply((0, 7))
        .with_typed(b"x\x03");
    let probe = probe_cursor(&mut term);
    let read: Vec<TimedInputEvent> = probe.input.into_iter().map(TimedInputEvent::now).collect();
    assert_eq!(
        events(&fence_filter(read)),
        vec![Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE
        ))],
        "the key is kept, the Ctrl+C typed into the copy view is dropped"
    );
}

#[test]
fn copy_mode_never_points_stdout_elsewhere() {
    let source = include_str!("copy_mode.rs");
    for call in ["libc::dup2", "libc::dup(", "STDOUT_FILENO"] {
        assert!(
            !source.contains(call),
            "copy mode must not redirect fd 1 ({call} found)"
        );
    }
}

#[test]
fn stale_cursor_replies_cost_no_timed_out_query() {
    let mut term = ScriptedTerminal::new()
        .with_stale_reply((0, 7))
        .with_stale_reply((12, 2));
    assert_eq!(probe_cursor(&mut term).ok(), Some(2));
    assert_eq!(
        term.queries, 1,
        "one query, however many older replies came first"
    );
    assert_eq!(term.timeouts, 0, "no read waited out a deadline");
}

#[test]
fn a_probe_that_gives_up_on_stale_replies_falls_back_to_the_drop_window() {
    let mut term = ScriptedTerminal::new();
    for _ in 0..16 {
        term = term.with_stale_reply((0, 7));
    }
    let probe = probe_cursor(&mut term);
    assert_eq!(
        fence_after_probe(ExitFence::CursorReply, &probe.result),
        ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW)
    );
    assert_eq!(
        fence_after_probe(ExitFence::CursorReply, &Ok(0)),
        ExitFence::CursorReply,
        "a probe that saw its reply needs no window"
    );
}

#[test]
fn a_probe_that_times_out_or_cannot_write_falls_back_to_the_drop_window() {
    assert_eq!(PARK_FAILED_FENCE_WINDOW, std::time::Duration::from_secs(2));
    for miss in [ProbeMiss::TimedOut, ProbeMiss::Unwritten] {
        assert_eq!(
            fence_after_probe(ExitFence::CursorReply, &Err(miss)),
            ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW),
            "{miss:?}: no reply proved nothing, so Ctrl+C and mouse are dropped for D = 2 s"
        );
    }
    let mut term = ScriptedTerminal::new();
    term.answers = false;
    let probe = probe_cursor(&mut term);
    assert_eq!(probe.result, Err(ProbeMiss::TimedOut));
    assert_eq!(
        fence_after_probe(ExitFence::CursorReply, &probe.result),
        ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW)
    );
}

#[test]
fn a_probe_that_gives_up_still_reads_the_leftover_replies() {
    let mut term = ScriptedTerminal::new();
    for _ in 0..8 {
        term = term.with_stale_reply((0, 7));
    }
    let mut term = term.with_typed(b"z");
    let probe = probe_cursor(&mut term);
    assert!(probe.is_err());
    assert!(
        term.queued.is_empty(),
        "leftover replies, the probe's own included, are read: {:?}",
        term.queued
    );
    assert_eq!(
        probe.input,
        vec![Event::Key(KeyEvent::new(
            KeyCode::Char('z'),
            KeyModifiers::NONE
        ))],
        "a key typed among them is still kept"
    );
}

fn exit_copy_mode_with(
    input_paused: &AtomicBool,
    reader_parked: &AtomicBool,
    queued: Vec<TimedInputEvent>,
) -> (AppView, Vec<TimedInputEvent>) {
    let mut app = fullscreen_app();
    app.copy_mode = Some(CopyModeSession::new(true, false));
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    for event in queued {
        tx.send(event).unwrap();
    }
    let replay = exit(
        &mut app,
        &mut terminal,
        input_paused,
        reader_parked,
        &mut rx,
        Vec::new(),
    );
    (app, replay)
}

fn restore_terminal_globals(prev: (ScreenMode, KeyboardEnhancementFlags, bool)) {
    crate::app::set_current_screen_mode(prev.0);
    crate::terminal::set_pushed_kitty_flags(prev.1);
    crate::app::MOUSE_CAPTURE_ENABLED.store(prev.2, Ordering::Release);
    xai_crash_handler::terminal::set_main_screen_active(false);
}

fn terminal_globals() -> (ScreenMode, KeyboardEnhancementFlags, bool) {
    (
        crate::app::current_screen_mode(),
        crate::terminal::pushed_kitty_flags(),
        crate::app::MOUSE_CAPTURE_ENABLED.load(Ordering::Acquire),
    )
}

#[test]
fn exit_whose_reader_never_parks_drops_ctrl_c_and_mouse_for_the_fence_window() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = terminal_globals();
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let (mut app, _) = exit_copy_mode_with(&input_paused, &reader_parked, Vec::new());
    restore_terminal_globals(prev);
    // Typed into the copy view, read by the unparked reader only after the exit returned.
    let later = vec![
        ctrl_c(),
        mouse(MouseEventKind::Down(MouseButton::Left)),
        key(KeyCode::Char('x'), KeyModifiers::NONE),
        TimedInputEvent::now(Event::Paste("p".into())),
    ];
    let kept = apply_exit_fence(&mut app, later);
    assert_eq!(
        events(&kept),
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            Event::Paste("p".into()),
        ],
        "Ctrl+C and mouse dropped, keys and pastes kept"
    );
    let window = app.copy_exit_fence.expect("fence window open");
    let after = TimedInputEvent {
        event: ctrl_c().event,
        arrived_at: window + std::time::Duration::from_millis(1),
    };
    assert_eq!(
        apply_exit_fence(&mut app, vec![after]).len(),
        1,
        "a Ctrl+C after the window passes"
    );
    assert!(!input_paused.load(Ordering::Acquire), "input resumed");
}

/// A reader that ignores the first park request and parks on the second. Requests are counted where they are made, by
/// the test-only counter in park_input_reader, keyed by this test's own input_paused flag, so none can be missed however
/// briefly input_paused is false between the failed first park and the retry.
fn parks_on_second_request(
    input_paused: &AtomicBool,
    reader_parked: &AtomicBool,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Acquire) {
        if crate::app::event_loop::park_request_counter::count(input_paused) >= 2 {
            reader_parked.store(true, Ordering::Release);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

// R-scm-o2: with no tty to probe, a parked exit opens the drop window; the probe and its fence are covered by
// a_park_that_succeeds_on_the_retry_runs_the_probe_and_opens_no_drop_window.
#[test]
fn exit_retries_a_failed_park_before_falling_back_to_the_drop_window() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = terminal_globals();
    let input_paused = AtomicBool::new(false);
    let park_requests = crate::app::event_loop::park_request_counter::register(&input_paused);
    let reader_parked = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let app = std::thread::scope(|scope| {
        scope.spawn(|| parks_on_second_request(&input_paused, &reader_parked, &stop));
        let (app, _) = exit_copy_mode_with(&input_paused, &reader_parked, Vec::new());
        stop.store(true, Ordering::Release);
        app
    });
    restore_terminal_globals(prev);
    assert_eq!(
        park_requests.count(),
        2,
        "the first park failed and the retry ran: exactly two park requests"
    );
    // The retried park succeeded, but the test has no tty to probe, so the exit opens the drop window (round 7).
    assert!(
        app.copy_exit_fence.is_some(),
        "parked with no tty to probe: the drop window, not no fence"
    );
    assert!(!input_paused.load(Ordering::Acquire), "input resumed");
}

#[test]
fn a_local_windows_console_drops_ctrl_c_for_a_short_window_after_exit() {
    match exit_fence(true, true) {
        ExitFence::DropWindow(window) => assert!(
            window > std::time::Duration::ZERO && window <= std::time::Duration::from_millis(500),
            "short and bounded: {window:?}"
        ),
        other => panic!("no round trip on the console, so no cursor fence: {other:?}"),
    }
    assert_eq!(exit_fence(true, false), ExitFence::CursorReply);
}

#[test]
fn a_park_failure_fences_with_the_full_window_on_any_console() {
    assert_eq!(
        exit_fence(false, false),
        ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW)
    );
    assert_eq!(
        exit_fence(false, true),
        ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW)
    );
}

#[test]
fn a_paste_read_during_the_exit_fence_is_kept_like_a_key() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = terminal_globals();
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let (_app, replay) = exit_copy_mode_with(
        &input_paused,
        &reader_parked,
        vec![
            TimedInputEvent::now(Event::Paste("hello".into())),
            ctrl_c(),
            key(KeyCode::Char('y'), KeyModifiers::NONE),
        ],
    );
    restore_terminal_globals(prev);
    assert_eq!(
        events(&replay),
        vec![
            Event::Paste("hello".into()),
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        ]
    );
}

#[test]
fn the_exit_probe_puts_the_cursor_back_before_the_repaint() {
    let mut term = ScriptedTerminal::new();
    assert!(probe_cursor(&mut term).is_ok());
    assert_eq!(
        term.cursor,
        (3, 4),
        "the cursor is back where the restored alt screen left it, not at the probe's marker"
    );
}

/// A backend that answers cursor queries from a queue and records where the copy print writes.
struct LandingBackend {
    size: ratatui::layout::Size,
    replies: std::collections::VecDeque<(u16, u16)>,
    cursor: ratatui::layout::Position,
    /// Rows scrolled up into the terminal's scrollback.
    scrolled: u16,
    /// Where the first transcript bytes were written.
    first_write: Option<(u16, u16)>,
    /// Cursor queries asked of this backend.
    queries: usize,
}

impl std::io::Write for LandingBackend {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if !b.is_empty() && self.first_write.is_none() {
            self.first_write = Some((self.cursor.x, self.cursor.y));
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl ratatui::backend::Backend for LandingBackend {
    fn draw<'a, I>(&mut self, _content: I) -> std::io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        Ok(())
    }
    fn hide_cursor(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn show_cursor(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
        self.queries += 1;
        let (x, y) = self
            .replies
            .pop_front()
            .ok_or_else(|| std::io::Error::other("a cursor query with no reply"))?;
        Ok(ratatui::layout::Position::new(x, y))
    }
    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> std::io::Result<()> {
        self.cursor = position.into();
        Ok(())
    }
    fn clear(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn clear_region(&mut self, _: ratatui::backend::ClearType) -> std::io::Result<()> {
        Ok(())
    }
    fn append_lines(&mut self, n: u16) -> std::io::Result<()> {
        self.scrolled = self.scrolled.saturating_add(n);
        Ok(())
    }
    fn size(&self) -> std::io::Result<ratatui::layout::Size> {
        Ok(self.size)
    }
    fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
        Ok(ratatui::backend::WindowSize {
            columns_rows: self.size,
            pixels: ratatui::layout::Size::new(0, 0),
        })
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run the entry's viewport switch and the copy print on an 80x24 main screen. `queued` is what a cursor query reads,
/// oldest first; `anchor` is a position the entry already read itself (no query then). Returns (first move, scrolled).
fn land_copy_print(
    queued: &[(u16, u16)],
    anchor: Option<(u16, u16)>,
    rows: u16,
) -> ((u16, u16), u16) {
    let backend = LandingBackend {
        size: ratatui::layout::Size::new(80, 24),
        replies: queued.iter().copied().collect(),
        cursor: ratatui::layout::Position::ORIGIN,
        scrolled: 0,
        first_write: None,
        queries: 0,
    };
    let mut term = xai_ratatui_inline::Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fullscreen,
        },
    )
    .expect("terminal");
    match anchor {
        Some((x, y)) => term.set_inline_viewport_at(1, ratatui::layout::Position::new(x, y)),
        None => term.set_viewport(ratatui::Viewport::Inline(1)),
    }
    .expect("inline viewport");
    term.backend_mut().first_write = None;
    let content: Vec<(String, bool, bool)> =
        (0..rows).map(|i| (format!("t{i}"), false, false)).collect();
    term.insert_before_rows(&content).expect("copy print");
    let backend = term.backend();
    (
        backend.first_write.expect("the print writes"),
        backend.scrolled,
    )
}

/// The real cursor after the alt screen is left: the shell's last row, under its earlier output.
const MAIN_SCREEN_CURSOR: (u16, u16) = (0, 10);

#[test]
fn with_its_own_cursor_reply_the_copy_print_starts_under_earlier_output() {
    assert_eq!(
        land_copy_print(&[MAIN_SCREEN_CURSOR], None, 3),
        ((0, 10), 0)
    );
}

#[test]
fn a_stale_cursor_reply_above_the_cursor_prints_the_transcript_over_earlier_output() {
    // A late reply to an earlier exit probe names a top-row marker cell.
    let (start, scrolled) = land_copy_print(&[(79, 0), MAIN_SCREEN_CURSOR], None, 3);
    assert_eq!(
        (start, scrolled),
        ((0, 0), 0),
        "rows 0-2 hold the shell's earlier output; the print overwrites them in place, so those lines never reach scrollback"
    );
    // A transcript taller than the space left then scrolls the overwritten rows, now transcript, into scrollback.
    let (start, scrolled) = land_copy_print(&[(79, 0), MAIN_SCREEN_CURSOR], None, 30);
    assert_eq!(start.1, 0);
    assert!(scrolled > 0, "scrolled {scrolled}");
}

#[test]
fn a_stale_cursor_reply_below_the_cursor_only_moves_the_print_down() {
    assert_eq!(
        land_copy_print(&[(0, 12), MAIN_SCREEN_CURSOR], None, 3),
        ((0, 12), 0),
        "two blank rows left above the print, nothing overwritten"
    );
}

#[test]
fn the_entry_probe_anchors_the_copy_print_on_its_own_reply() {
    let mut term = ScriptedTerminal::new()
        .with_stale_reply((0, 0))
        .with_stale_reply((12, 2));
    term.cursor = MAIN_SCREEN_CURSOR;
    let probe = probe_cursor_position(&mut term);
    assert_eq!(
        probe.position,
        Some(MAIN_SCREEN_CURSOR),
        "the reply to its own query, not the oldest one queued"
    );
    assert_eq!(probe.ok(), Some(2), "two older replies dropped");
    assert_eq!(term.cursor, MAIN_SCREEN_CURSOR, "cursor put back");
    assert!(
        term.queued.is_empty(),
        "nothing left for a later query: {:?}",
        term.queued
    );
    assert_eq!(
        land_copy_print(&[], probe.position, 3),
        ((0, 10), 0),
        "anchored on it, the print starts under earlier output and writes no query of its own"
    );
}

#[test]
fn the_entry_probe_keeps_keys_typed_among_older_replies() {
    let mut term = ScriptedTerminal::new()
        .with_typed(b"q")
        .with_stale_reply((0, 0))
        .with_typed(b"\x03");
    let probe = probe_cursor_position(&mut term);
    assert_eq!(
        probe.input,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        ]
    );
}

#[test]
fn keys_read_at_entry_go_back_on_the_input_queue_in_order() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(key(KeyCode::Char('a'), KeyModifiers::NONE))
        .unwrap();
    let weak = tx.downgrade();
    hand_back(
        Some(&weak),
        vec![
            key(KeyCode::Char('b'), KeyModifiers::NONE),
            key(KeyCode::Char('c'), KeyModifiers::NONE),
        ],
    );
    let mut got = Vec::new();
    while let Ok(event) = rx.try_recv() {
        got.push(event.event);
    }
    assert_eq!(
        got,
        ['a', 'b', 'c']
            .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
            .to_vec(),
        "behind what the reader sent before it parked"
    );
}

#[test]
fn a_key_split_across_two_raw_reads_before_the_reply_is_one_key() {
    let mut term = ScriptedTerminal::new()
        .with_typed(b"\x1b")
        .with_gap(40)
        .with_typed(b"[A");
    let probe = probe_cursor(&mut term);
    assert_eq!(probe.ok(), Some(0));
    assert_eq!(
        probe.input,
        vec![Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))]
    );
}

/// A probe that already gave up (too many older replies) and is reading leftovers.
fn gave_up_then(term: ScriptedTerminal) -> ScriptedTerminal {
    let mut t = ScriptedTerminal::new();
    for _ in 0..(MAX_STALE_CURSOR_REPLIES + 1) {
        t = t.with_stale_reply((0, 7));
    }
    t.queued.extend(term.queued);
    t
}

#[test]
fn a_key_split_across_two_raw_reads_during_the_leftover_read_is_one_key() {
    let mut term = gave_up_then(
        ScriptedTerminal::new()
            .with_typed(b"\x1b")
            .with_gap(60)
            .with_typed(b"[A"),
    );
    let probe = probe_cursor(&mut term);
    assert_eq!(probe.result, Err(ProbeMiss::TooManyStale));
    assert_eq!(
        probe.input,
        vec![Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))],
        "ESC at the end of one read and the rest in the next: not dropped, not a lone Esc"
    );
}

#[test]
fn a_paste_split_across_two_raw_reads_during_the_leftover_read_is_kept_whole() {
    let mut term = gave_up_then(
        ScriptedTerminal::new()
            .with_typed(b"\x1b[200~ab\x1b[12;3x")
            .with_gap(60)
            .with_typed(b"cd\x1b[201~"),
    );
    let probe = probe_cursor(&mut term);
    assert_eq!(
        probe.input,
        vec![Event::Paste("ab\x1b[12;3xcd".into())],
        "every byte inside the paste, unknown sequences included"
    );
}

#[test]
fn a_marker_lookalike_inside_a_paste_is_pasted_not_taken_as_the_reply() {
    let mut term = ScriptedTerminal::new()
        .with_typed(b"\x1b[200~\x1b[1;80R\x1b[1;79R\x1b[1;78R\x1b[1;77R\x1b[201~");
    let probe = probe_cursor(&mut term);
    assert_eq!(probe.ok(), Some(0));
    assert_eq!(
        probe.input,
        vec![Event::Paste(
            "\x1b[1;80R\x1b[1;79R\x1b[1;78R\x1b[1;77R".into()
        )]
    );
    assert_eq!(term.last_query_reply_fresh, Some(true));
}

// Round 6 (harness-lead on 466932363, deviation 1): no crossterm cursor query may run while a copy-mode reply can still
// be queued. A queued reply from a probe's top-row marker is what a later query would read.

/// A reply a timed-out probe left behind: the marker cell on the top row.
const LATE_MARKER_REPLY: (u16, u16) = (1, 0);

fn landing_terminal(queued: &[(u16, u16)]) -> xai_ratatui_inline::Terminal<LandingBackend> {
    xai_ratatui_inline::Terminal::with_options(
        LandingBackend {
            size: ratatui::layout::Size::new(80, 24),
            replies: queued.iter().copied().collect(),
            cursor: ratatui::layout::Position::ORIGIN,
            scrolled: 0,
            first_write: None,
            queries: 0,
        },
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fullscreen,
        },
    )
    .expect("terminal")
}

/// Where the next print into scrollback starts.
fn print_start(term: &mut xai_ratatui_inline::Terminal<LandingBackend>, rows: u16) -> (u16, u16) {
    term.backend_mut().first_write = None;
    let content: Vec<(String, bool, bool)> =
        (0..rows).map(|i| (format!("t{i}"), false, false)).collect();
    term.insert_before_rows(&content).expect("print");
    term.backend().first_write.expect("the print writes")
}

fn silent_terminal() -> ScriptedTerminal {
    let mut t = ScriptedTerminal::new();
    t.answers = false;
    t.cursor = MAIN_SCREEN_CURSOR;
    t
}

/// Copy mode's exit probe timed out, so its reply may still land in crossterm's queue.
fn after_an_unread_exit_reply(term: &mut xai_ratatui_inline::Terminal<LandingBackend>) {
    let probe = probe_cursor(&mut silent_terminal());
    assert!(probe.left_reply_unread());
    note_unread_reply(term, &probe);
}

#[test]
fn a_minimal_switch_after_copy_mode_left_a_stale_reply_never_prints_above_the_real_cursor() {
    let mut term = landing_terminal(&[LATE_MARKER_REPLY]);
    after_an_unread_exit_reply(&mut term);
    let mut tty = ScriptedTerminal::new();
    tty.cursor = MAIN_SCREEN_CURSOR;
    let (placed, _) = anchor_inline_viewport(&mut term, 3, Some(&mut tty));
    placed.expect("minimal viewport");
    let start = print_start(&mut term, 3);
    assert!(
        start.1 >= MAIN_SCREEN_CURSOR.1,
        "print starts at {start:?}, above the real cursor"
    );
    assert_eq!(term.backend().queries, 0, "no crossterm cursor query");
}

#[test]
fn a_fallback_after_a_timed_out_entry_probe_never_prints_above_the_real_cursor() {
    let mut term = landing_terminal(&[LATE_MARKER_REPLY]);
    let mut tty = silent_terminal();
    let (placed, _) = anchor_inline_viewport(&mut term, 1, Some(&mut tty));
    placed.expect("copy viewport");
    // One probe writes two queries (the cursor, then the marker); the fallback writes none.
    assert_eq!(tty.queries, 2, "the fallback does not query again");
    assert_eq!(term.backend().queries, 0, "no crossterm cursor query");
    assert!(
        term.cursor_queries_forbidden(),
        "the unread reply forbids later queries"
    );
    let start = print_start(&mut term, 3);
    assert!(
        start.1 >= MAIN_SCREEN_CURSOR.1,
        "print starts at {start:?}, above the real cursor"
    );
}

#[test]
fn after_a_reply_went_unread_a_resize_anchors_without_asking() {
    let mut term = landing_terminal(&[LATE_MARKER_REPLY]);
    term.set_inline_viewport_at(3, ratatui::layout::Position::new(0, MAIN_SCREEN_CURSOR.1))
        .expect("minimal viewport");
    after_an_unread_exit_reply(&mut term);
    term.backend_mut().size = ratatui::layout::Size::new(70, 24);
    term.resize(ratatui::layout::Rect::new(0, 0, 70, 24))
        .expect("resize");
    assert_eq!(term.backend().queries, 0, "no crossterm cursor query");
    let top = term.viewport_area().y;
    assert!(
        top >= MAIN_SCREEN_CURSOR.1,
        "viewport top {top} climbed above the real cursor"
    );
    let start = print_start(&mut term, 3);
    assert!(
        start.1 >= MAIN_SCREEN_CURSOR.1,
        "print starts at {start:?}, above the real cursor"
    );
}

#[test]
fn the_suspend_cursor_reads_never_take_a_stale_reply() {
    let mut term = landing_terminal(&[(0, 0)]);
    let mut tty = ScriptedTerminal::new().with_stale_reply((0, 0));
    tty.cursor = MAIN_SCREEN_CURSOR;
    assert_eq!(
        read_cursor_position(&mut term, Some(&mut tty)),
        Some(MAIN_SCREEN_CURSOR)
    );
    assert_eq!(term.backend().queries, 0, "no crossterm cursor query");
}

#[test]
fn a_reply_read_among_the_leftovers_leaves_nothing_unread() {
    let probe = probe_cursor(&mut ScriptedTerminal::new());
    assert!(probe.is_ok());
    assert!(!probe.left_reply_unread());
    let mut term = landing_terminal(&[]);
    note_unread_reply(&mut term, &probe);
    assert!(!term.cursor_queries_forbidden());
}

#[test]
fn the_pager_paths_that_run_after_copy_mode_never_ask_crossterm_for_the_cursor() {
    for (file, source) in [
        ("event_loop.rs", include_str!("event_loop.rs")),
        ("mode_switch.rs", include_str!("mode_switch.rs")),
        ("copy_mode.rs", include_str!("copy_mode.rs")),
    ] {
        assert!(
            !source.contains("cursor::position("),
            "{file} asks crossterm for the cursor"
        );
    }
}

// Round 7 (harness-lead's delta review of d5f90c943). A cursor reply cannot say which query it answers, so no reply
// may end a probe by naming a cell.

/// The four top-row cells the marker rotated through at d5f90c943, on an 80-column terminal.
const OLD_MARKER_CELLS: [(u16, u16); 4] = [(79, 0), (78, 0), (77, 0), (76, 0)];

#[test]
fn the_entry_probe_reads_its_own_reply_wherever_the_cursor_rests() {
    for cell in OLD_MARKER_CELLS {
        // Enough probes that any rotation puts a marker on the cell.
        for _ in 0..OLD_MARKER_CELLS.len() {
            let mut term = ScriptedTerminal::new();
            term.cursor = cell;
            let probe = probe_cursor_position(&mut term);
            assert_eq!(probe.position, Some(cell), "the cursor at {cell:?}");
            assert!(probe.is_ok(), "{:?}", probe.result);
            assert!(!probe.left_reply_unread(), "the probe's own reply was read");
            assert!(
                term.queued.is_empty(),
                "nothing left for crossterm: {:?}",
                term.queued
            );
        }
    }
}

#[test]
fn a_stale_reply_naming_an_old_marker_cell_does_not_end_the_probe() {
    for cell in OLD_MARKER_CELLS {
        for _ in 0..OLD_MARKER_CELLS.len() {
            let mut term = ScriptedTerminal::new().with_stale_reply(cell);
            let probe = probe_cursor(&mut term);
            assert_eq!(
                probe.ok(),
                Some(1),
                "the stale {cell:?} is read and dropped"
            );
            assert_eq!(
                term.last_query_reply_fresh,
                Some(true),
                "ended on its own reply"
            );
            assert!(
                term.queued.is_empty(),
                "nothing left for crossterm: {:?}",
                term.queued
            );

            let mut term = ScriptedTerminal::new().with_stale_reply(cell);
            term.cursor = MAIN_SCREEN_CURSOR;
            let probe = probe_cursor_position(&mut term);
            assert_eq!(
                probe.position,
                Some(MAIN_SCREEN_CURSOR),
                "not the stale {cell:?}"
            );
            assert!(
                term.queued.is_empty(),
                "nothing left for crossterm: {:?}",
                term.queued
            );
        }
    }
}

#[test]
fn a_late_reply_from_an_earlier_timed_out_probe_is_never_taken_for_a_later_probes_own() {
    let mut term = landing_terminal(&[LATE_MARKER_REPLY]);
    after_an_unread_exit_reply(&mut term);
    let late = || {
        ScriptedTerminal::new()
            .with_stale_reply(LATE_MARKER_REPLY)
            .with_stale_status()
            .with_typed(b"\x03")
    };

    let mut tty = late();
    let (fence, _) = fence_exit(&mut term, ExitFence::CursorReply, Some(&mut tty));
    assert_eq!(
        fence,
        ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW),
        "a late reply could end the fence early, so the exit drops Ctrl+C for the window instead"
    );
    assert_eq!(tty.queries, 0, "no probe once a reply went unread");

    let mut tty = late();
    tty.cursor = MAIN_SCREEN_CURSOR;
    let (placed, _) = anchor_inline_viewport(&mut term, 1, Some(&mut tty));
    placed.expect("copy viewport");
    assert_eq!(tty.queries, 0, "no probe once a reply went unread");
    assert_eq!(term.backend().queries, 0, "no crossterm cursor query");
    let start = print_start(&mut term, 3);
    assert!(
        start.1 >= MAIN_SCREEN_CURSOR.1,
        "print starts at {start:?}, above the real cursor"
    );

    let mut tty = late();
    assert_eq!(read_cursor_position(&mut term, Some(&mut tty)), None);
    assert_eq!(tty.queries, 0, "no probe once a reply went unread");
}

#[test]
fn an_exit_whose_parked_reader_has_no_tty_to_probe_opens_the_drop_window() {
    let mut term = landing_terminal(&[]);
    let (fence, input) = fence_exit(
        &mut term,
        ExitFence::CursorReply,
        None::<&mut ScriptedTerminal>,
    );
    assert_eq!(fence, ExitFence::DropWindow(PARK_FAILED_FENCE_WINDOW));
    assert!(input.is_empty());
}

#[cfg(unix)]
#[test]
fn with_no_tty_to_probe_the_viewport_anchors_on_the_bottom_row_without_asking() {
    let mut term = landing_terminal(&[LATE_MARKER_REPLY]);
    let (placed, _) = anchor_inline_viewport(&mut term, 1, None::<&mut ScriptedTerminal>);
    placed.expect("copy viewport");
    assert_eq!(term.backend().queries, 0, "no crossterm cursor query");
    assert!(
        term.cursor_queries_forbidden(),
        "nothing was read, so no later query either"
    );
    let start = print_start(&mut term, 3);
    assert!(
        start.1 >= MAIN_SCREEN_CURSOR.1,
        "print starts at {start:?}, above the real cursor"
    );
}

#[test]
fn a_paste_with_a_long_pause_inside_during_the_leftover_read_is_kept_whole() {
    let mut term = gave_up_then(
        ScriptedTerminal::new()
            .with_typed(b"\x1b[200~ab")
            .with_gap(300)
            .with_typed(b"cd\x1b[201~"),
    );
    let probe = probe_cursor(&mut term);
    assert_eq!(probe.input, vec![Event::Paste("abcd".into())]);
    assert!(
        term.queued.is_empty(),
        "the paste's end was read: {:?}",
        term.queued
    );
}

#[test]
fn the_entry_probe_takes_its_position_from_a_reply_read_among_the_leftovers() {
    let mut term = gave_up_then(ScriptedTerminal::new());
    term.cursor = MAIN_SCREEN_CURSOR;
    let probe = probe_cursor_position(&mut term);
    assert_eq!(probe.result, Err(ProbeMiss::TooManyStale));
    assert!(
        !probe.left_reply_unread(),
        "its own reply came among the leftovers"
    );
    assert_eq!(probe.position, Some(MAIN_SCREEN_CURSOR));
}

#[cfg(unix)]
#[test]
fn entering_copy_mode_clears_the_last_exit_drop_window() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = fullscreen_app();
    app.copy_exit_fence = Some(std::time::Instant::now() + PARK_FAILED_FENCE_WINDOW);
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    let prev_mode = crate::app::current_screen_mode();
    let prev_kitty = crate::terminal::pushed_kitty_flags();
    let prev_capture = crate::app::MOUSE_CAPTURE_ENABLED.load(Ordering::Acquire);
    crate::app::set_current_screen_mode(ScreenMode::Fullscreen);
    let _ = with_captured_stderr(|| {
        with_parking_reader(|paused, parked| {
            let _ = enter(&mut app, &mut terminal, paused, parked, None);
        });
    });
    crate::app::set_current_screen_mode(prev_mode);
    crate::terminal::set_pushed_kitty_flags(prev_kitty);
    crate::app::MOUSE_CAPTURE_ENABLED.store(prev_capture, Ordering::Release);
    xai_crash_handler::terminal::set_main_screen_active(false);
    assert_eq!(
        app.copy_exit_fence, None,
        "a Ctrl+C typed to leave the new copy view is not dropped by the last exit's window"
    );
}

// R-scm-o2: retry coverage must not disappear with the oracle change above. A test has no tty, so the exit probes a
// scripted one (EXIT_PROBE_TTY) and the test reads back what the probe did.

struct SharedScripted(std::rc::Rc<std::cell::RefCell<ScriptedTerminal>>);

impl CursorProbeIo for SharedScripted {
    fn write(&mut self, bytes: &[u8], deadline: std::time::Instant) -> bool {
        self.0.borrow_mut().write(bytes, deadline)
    }

    fn read_byte(&mut self, deadline: std::time::Instant) -> Option<u8> {
        self.0.borrow_mut().read_byte(deadline)
    }
}

#[test]
fn a_park_that_succeeds_on_the_retry_runs_the_probe_and_opens_no_drop_window() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = terminal_globals();
    let scripted = std::rc::Rc::new(std::cell::RefCell::new(
        ScriptedTerminal::new().with_stale_reply((0, 7)),
    ));
    EXIT_PROBE_TTY.replace(Some(Box::new(SharedScripted(scripted.clone()))));
    let input_paused = AtomicBool::new(false);
    let park_requests = crate::app::event_loop::park_request_counter::register(&input_paused);
    let reader_parked = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let app = std::thread::scope(|scope| {
        scope.spawn(|| parks_on_second_request(&input_paused, &reader_parked, &stop));
        let (app, _) = exit_copy_mode_with(&input_paused, &reader_parked, Vec::new());
        stop.store(true, Ordering::Release);
        app
    });
    EXIT_PROBE_TTY.replace(None);
    let recorded = park_requests.count();
    restore_terminal_globals(prev);
    let scripted = scripted.borrow();
    assert_eq!(
        scripted.queries, 1,
        "the retried park succeeded, so the exit probe ran"
    );
    assert_eq!(
        scripted.last_query_reply_fresh,
        Some(true),
        "the fence ended on the probe's own reply"
    );
    assert_eq!(
        app.copy_exit_fence, None,
        "a fence that ended on its own reply needs no drop window"
    );
    assert!(!input_paused.load(Ordering::Acquire), "input resumed");
    assert_eq!(
        recorded, 2,
        "the first park failed and the retry ran: exactly two park requests"
    );
}

// harness-lead's delta review of 748353594: an entry that aborts leaves the user in fullscreen, so the last exit's drop
// window must still drop a late Ctrl+C from the earlier copy view.

/// Exit copy mode with nobody parking the reader, which opens the drop window.
fn exited_with_drop_window() -> AppView {
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let (app, _) = exit_copy_mode_with(&input_paused, &reader_parked, Vec::new());
    assert!(
        app.copy_exit_fence.is_some(),
        "the exit opened its drop window"
    );
    app
}

fn assert_late_ctrl_c_still_dropped(app: &mut AppView, path: &str) {
    assert!(
        apply_exit_fence(app, vec![ctrl_c()]).is_empty(),
        "{path}: a late Ctrl+C from the earlier copy view is still dropped"
    );
}

#[cfg(unix)]
#[test]
fn an_entry_whose_viewport_switch_fails_keeps_the_last_exit_drop_window() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = terminal_globals();
    let mut app = exited_with_drop_window();
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    FAIL_ENTRY_VIEWPORT.set(true);
    let mut result = Ok(());
    let _ = with_captured_stderr(|| {
        with_parking_reader(|paused, parked| {
            result = enter(&mut app, &mut terminal, paused, parked, None);
        });
    });
    FAIL_ENTRY_VIEWPORT.set(false);
    restore_terminal_globals(prev);
    assert!(result.is_err(), "the entry aborted");
    assert!(
        app.copy_mode.is_none(),
        "back in fullscreen, not in copy mode"
    );
    assert_late_ctrl_c_still_dropped(&mut app, "viewport switch failed");
}

#[cfg(unix)]
#[test]
fn an_entry_whose_reader_does_not_park_keeps_the_last_exit_drop_window() {
    let _serial = GLOBAL_TERMINAL_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = terminal_globals();
    let mut app = exited_with_drop_window();
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    let input_paused = AtomicBool::new(false);
    let reader_parked = AtomicBool::new(false);
    let mut result = Ok(());
    let _ = with_captured_stderr(|| {
        result = enter(&mut app, &mut terminal, &input_paused, &reader_parked, None);
    });
    restore_terminal_globals(prev);
    assert!(
        result.is_err(),
        "the entry aborted: the reader never parked"
    );
    assert!(app.copy_mode.is_none(), "still in fullscreen");
    assert_late_ctrl_c_still_dropped(&mut app, "reader did not park");
}

// harness-lead's review of b9f71f6d: a later flag at a reused address must not inherit an earlier flag's park count.

#[test]
fn a_park_count_is_not_inherited_by_a_later_flag_at_the_same_address() {
    use crate::app::event_loop::park_request_counter;
    // One stack slot holds the earlier flag, then, after it is dropped, the later flag: a reused address for certain.
    let mut slot = std::mem::MaybeUninit::<AtomicBool>::uninit();
    let earlier = slot.write(AtomicBool::new(false));
    let address = std::ptr::from_ref(&*earlier) as usize;
    {
        let registration = park_request_counter::register(earlier);
        park_request_counter::record(earlier);
        park_request_counter::record(earlier);
        assert_eq!(registration.count(), 2);
    }
    // SAFETY: the earlier flag is no longer used; dropping it ends its lifetime before the slot is written again.
    unsafe { std::ptr::drop_in_place(earlier) };

    let input_paused = slot.write(AtomicBool::new(false));
    assert_eq!(
        std::ptr::from_ref(&*input_paused) as usize,
        address,
        "the later flag is at the earlier flag's address"
    );
    assert_eq!(
        park_request_counter::count(input_paused),
        0,
        "an unregistered flag has no count"
    );
    park_request_counter::record(input_paused);
    assert_eq!(
        park_request_counter::count(input_paused),
        0,
        "requests on an unregistered flag are not counted"
    );
    let registration = park_request_counter::register(input_paused);
    assert_eq!(
        registration.count(),
        0,
        "a new registration starts from zero"
    );
    park_request_counter::record(input_paused);
    assert_eq!(registration.count(), 1);
    drop(registration);
    // SAFETY: as above; the slot is not read after this.
    unsafe { std::ptr::drop_in_place(input_paused) };
}
