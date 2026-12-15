//! Explicit state machine for the terminal modes the pager owns, and how every way out restores them.
//!
//! The real teardown lives in `terminal_restore.rs`; quit, the panic hook and the signal path all run
//! `emit_terminal_teardown_sequences`, which writes the mouse and bracketed-paste resets unconditionally (never keyed on whether
//! capture happened to be on). This module states that contract as a pure transition function so it can be model-checked, and
//! the tests tie it to the real reset byte constants. It also states rule R1: an explicit user toggle is never overridden by a
//! mode switch or the minimal-to-inline fallback, and the startup policy applies only until the user has toggled.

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
    /// The startup policy for a non-minimal screen (decided once; never re-decided).
    pub(crate) policy_capture: bool,
    /// The user's last explicit toggle.
    pub(crate) user: Option<bool>,
}

impl ModeState {
    /// The user's shell owns the terminal again: every terminal mode is back to its default.
    pub(crate) fn restored(self) -> bool {
        !(self.raw || self.alt_screen || self.mouse || self.paste || self.focus)
    }

    /// Capture when a non-minimal screen is (re)entered: the user's toggle if any, else the startup policy.
    fn capture_on_entering(self) -> bool {
        crate::app::mouse_capture::capture_on_entering(self.user, !self.policy_capture)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModeEvent {
    /// `policy_capture` is what the startup decision gives a non-minimal screen; a minimal screen never captures.
    Startup { screen: Screen, policy_capture: bool },
    ToggleCapture,
    SwitchToMinimal,
    /// `/fullscreen`.
    SwitchToFullscreen,
    /// The minimal-to-inline init fallback (the inline viewport probe failed while starting minimal).
    FallbackToInline,
    Quit,
    Panic,
    SigHup,
}

pub(crate) fn step(state: ModeState, event: ModeEvent) -> ModeState {
    match event {
        ModeEvent::Startup { screen, policy_capture } => ModeState {
            raw: true,
            alt_screen: screen == Screen::Fullscreen,
            mouse: screen != Screen::Minimal && policy_capture,
            paste: true,
            focus: true,
            policy_capture,
            user: None,
        },
        ModeEvent::ToggleCapture => ModeState {
            mouse: !state.mouse,
            user: Some(!state.mouse),
            ..state
        },
        ModeEvent::SwitchToMinimal => ModeState {
            alt_screen: false,
            mouse: false,
            ..state
        },
        ModeEvent::SwitchToFullscreen => ModeState {
            alt_screen: true,
            mouse: state.capture_on_entering(),
            ..state
        },
        ModeEvent::FallbackToInline => ModeState {
            alt_screen: false,
            mouse: state.capture_on_entering(),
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

    fn start(screen: Screen, policy_capture: bool) -> ModeEvent {
        Startup { screen, policy_capture }
    }

    #[test]
    fn startup_modes_follow_screen_and_capture_decision() {
        let s = run(&[start(Screen::Fullscreen, true)]);
        assert!(s.raw && s.alt_screen && s.mouse && s.paste && s.focus);
        let s = run(&[start(Screen::Fullscreen, false)]);
        assert!(s.alt_screen && !s.mouse && s.raw && s.paste, "capture released: alt screen stays, mouse off: {s:?}");
        let s = run(&[start(Screen::Inline, true)]);
        assert!(!s.alt_screen && s.mouse, "inline captures but has no alt screen: {s:?}");
        let s = run(&[start(Screen::Minimal, true)]);
        assert!(!s.alt_screen && !s.mouse, "minimal never captures: {s:?}");
    }

    #[test]
    fn mode_switches_follow_the_policy_until_the_user_toggles() {
        // R2: with no toggle, /fullscreen and the fallback give the startup policy back, in both directions
        for policy in [false, true] {
            let s = run(&[start(Screen::Minimal, policy), SwitchToFullscreen]);
            assert_eq!(s.mouse, policy, "/fullscreen with policy {policy}");
            assert!(s.alt_screen);
            let s = run(&[start(Screen::Minimal, policy), FallbackToInline]);
            assert_eq!(s.mouse, policy, "minimal-to-inline fallback with policy {policy}");
        }
    }

    #[test]
    fn an_explicit_toggle_beats_every_mode_switch() {
        // R1, both directions: the user turned capture on against an off policy, or off against an on policy
        for policy in [false, true] {
            for toggled_on in [true, false] {
                // Toggle flips the current state; reach the wanted one from a fullscreen start
                let mut events = vec![start(Screen::Fullscreen, policy)];
                if policy != toggled_on {
                    events.push(ToggleCapture);
                } else {
                    events.push(ToggleCapture);
                    events.push(ToggleCapture);
                }
                let toggled = run(&events);
                assert_eq!(toggled.user, Some(toggled_on));
                for switch in [SwitchToFullscreen, FallbackToInline] {
                    let mut e = events.clone();
                    e.extend([SwitchToMinimal, switch]);
                    assert_eq!(run(&e).mouse, toggled_on, "policy {policy}, toggled {toggled_on}, then {switch:?}");
                }
            }
        }
    }

    #[test]
    fn toggle_moves_mouse_and_minimal_drops_it() {
        let s = start(Screen::Fullscreen, false);
        assert!(run(&[s, ToggleCapture]).mouse);
        assert!(!run(&[s, ToggleCapture, ToggleCapture]).mouse);
        let m = run(&[s, SwitchToMinimal]);
        assert!(!m.alt_screen && !m.mouse);
    }

    #[test]
    fn every_exit_restores_every_mode_from_every_reachable_state() {
        let mids = [ToggleCapture, SwitchToMinimal, SwitchToFullscreen, FallbackToInline];
        for screen in SCREENS {
            for policy in [false, true] {
                let begin = start(screen, policy);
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
                        let mut events = vec![begin];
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
