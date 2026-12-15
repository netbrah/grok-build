//! Explicit state machine for the terminal modes the pager owns, and how every way out restores them.
//!
//! The real teardown lives in `terminal_restore.rs`; quit, the panic hook and the signal path all run
//! `emit_terminal_teardown_sequences`, which writes the mouse and bracketed-paste resets unconditionally (never keyed on whether
//! capture happened to be on). This module states that contract as a pure transition function so it can be model-checked, and
//! the tests tie it to the real reset byte constants.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Screen {
    Fullscreen,
    Inline,
    Minimal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub(crate) struct ModeState {
    pub(crate) raw: bool,
    pub(crate) alt_screen: bool,
    pub(crate) mouse: bool,
    pub(crate) paste: bool,
    pub(crate) focus: bool,
}

impl ModeState {
    /// The user's shell owns the terminal again.
    pub(crate) fn restored(self) -> bool {
        self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModeEvent {
    /// `capture` is the startup decision (policy); a minimal screen never captures.
    Startup { screen: Screen, capture: bool },
    ToggleCapture,
    SwitchToMinimal,
    /// `capture` must be the startup policy decision, not an unconditional `true`.
    SwitchToFullscreen { capture: bool },
    Quit,
    Panic,
    SigHup,
}

pub(crate) fn step(state: ModeState, event: ModeEvent) -> ModeState {
    match event {
        ModeEvent::Startup { screen, capture } => ModeState {
            raw: true,
            alt_screen: screen == Screen::Fullscreen,
            mouse: screen != Screen::Minimal && capture,
            paste: true,
            focus: true,
        },
        ModeEvent::ToggleCapture => ModeState {
            mouse: !state.mouse,
            ..state
        },
        ModeEvent::SwitchToMinimal => ModeState {
            alt_screen: false,
            mouse: false,
            ..state
        },
        ModeEvent::SwitchToFullscreen { capture } => ModeState {
            alt_screen: true,
            mouse: capture,
            ..state
        },
        // One shared teardown: every way out writes the same resets, whatever the current flags say
        ModeEvent::Quit | ModeEvent::Panic | ModeEvent::SigHup => ModeState::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ModeEvent::*;

    const SCREENS: [Screen; 3] = [Screen::Fullscreen, Screen::Inline, Screen::Minimal];
    const TERMINATORS: [ModeEvent; 3] = [Quit, Panic, SigHup];

    fn run(events: &[ModeEvent]) -> ModeState {
        events.iter().fold(ModeState::default(), |s, e| step(s, *e))
    }

    #[test]
    fn startup_modes_follow_screen_and_capture_decision() {
        let s = run(&[Startup { screen: Screen::Fullscreen, capture: true }]);
        assert_eq!(s, ModeState { raw: true, alt_screen: true, mouse: true, paste: true, focus: true });
        let s = run(&[Startup { screen: Screen::Fullscreen, capture: false }]);
        assert!(s.alt_screen && !s.mouse && s.raw && s.paste, "capture released: alt screen stays, mouse off: {s:?}");
        let s = run(&[Startup { screen: Screen::Inline, capture: true }]);
        assert!(!s.alt_screen && s.mouse, "inline captures but has no alt screen: {s:?}");
        let s = run(&[Startup { screen: Screen::Minimal, capture: true }]);
        assert!(!s.alt_screen && !s.mouse, "minimal never captures: {s:?}");
    }

    #[test]
    fn toggle_and_mode_switches_move_mouse_and_alt_screen() {
        let start = Startup { screen: Screen::Fullscreen, capture: false };
        assert!(run(&[start, ToggleCapture]).mouse);
        assert!(!run(&[start, ToggleCapture, ToggleCapture]).mouse);
        let s = run(&[start, SwitchToMinimal]);
        assert!(!s.alt_screen && !s.mouse);
        // Returning to fullscreen honours the startup decision rather than forcing capture on
        assert!(!run(&[start, SwitchToMinimal, SwitchToFullscreen { capture: false }]).mouse);
        assert!(run(&[start, SwitchToMinimal, SwitchToFullscreen { capture: true }]).mouse);
    }

    #[test]
    fn every_exit_restores_every_mode_from_every_reachable_state() {
        let mids = [ToggleCapture, SwitchToMinimal, SwitchToFullscreen { capture: false }, SwitchToFullscreen { capture: true }];
        for screen in SCREENS {
            for capture in [false, true] {
                let start = Startup { screen, capture };
                // all mid-session sequences of length 0..=3
                let mut seqs: Vec<Vec<ModeEvent>> = vec![vec![]];
                for _ in 0..3 {
                    let more: Vec<Vec<ModeEvent>> = seqs
                        .iter()
                        .flat_map(|s| mids.iter().map(move |m| { let mut n = s.clone(); n.push(*m); n }))
                        .collect();
                    seqs.extend(more);
                }
                for seq in seqs {
                    for end in TERMINATORS {
                        let mut events = vec![start];
                        events.extend(seq.iter().copied());
                        events.push(end);
                        let s = run(&events);
                        assert!(s.restored(), "{events:?} left {s:?}");
                        // a second exit path racing the first (panic during quit, SIGHUP during panic) stays restored
                        for second in TERMINATORS {
                            assert!(step(s, second).restored(), "{events:?} then {second:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn real_teardown_resets_are_unconditional_not_keyed_on_capture() {
        // The model's contract: exits restore mouse and paste even when capture was never on. These are the bytes
        // `disable_mouse_paste_raw` writes on every exit path, and the crash-handler's full restore.
        let reset = xai_crash_handler::terminal::MOUSE_PASTE_RESET;
        for needle in ["?1000l", "?1002l", "?1003l", "?1015l", "?1006l", "?2004l"] {
            assert!(String::from_utf8_lossy(reset).contains(needle), "MOUSE_PASTE_RESET lacks {needle}");
        }
        let full = xai_crash_handler::terminal::RESTORE_SEQ;
        for needle in ["?1000l", "?1006l", "?2004l", "?1004l", "?1049l", "?25h"] {
            assert!(String::from_utf8_lossy(full).contains(needle), "RESTORE_SEQ lacks {needle}");
        }
    }
}
