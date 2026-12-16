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
