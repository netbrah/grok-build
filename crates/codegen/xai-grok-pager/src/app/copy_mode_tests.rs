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
    let cmd = "Copy mode: drag to select, \u{2318}C to copy. Any key to go back.";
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
    let result = enter(&mut app, &mut terminal, &input_paused, &reader_parked);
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
    // The channel-backed test terminal has no tty, so the inline viewport's cursor query fails.
    let (mut terminal, _frames) = crate::test_util::test_terminal();
    let prev_mode = crate::app::current_screen_mode();
    let prev_kitty = crate::terminal::pushed_kitty_flags();
    let prev_capture = crate::app::MOUSE_CAPTURE_ENABLED.swap(true, Ordering::AcqRel);
    crate::app::set_current_screen_mode(ScreenMode::Fullscreen);
    crate::terminal::set_pushed_kitty_flags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    let mut result = Ok(());
    let out = with_captured_stderr(|| {
        with_parking_reader(|paused, parked| {
            result = enter(&mut app, &mut terminal, paused, parked);
        });
    });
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
