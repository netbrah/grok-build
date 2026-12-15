//! Startup policy for terminal mouse capture, as one pure decision.
//!
//! Capture steals click-drag from the terminal, so native selection (and Cmd+C in Terminal.app/iTerm2, which never reaches a
//! remote app) stops working. Over SSH the in-app copy path rides on OSC 52, which Terminal.app ignores and iTerm2 blocks by
//! default, and no env marker proves a terminal's clipboard setting. [decide_capture] therefore releases the mouse over SSH
//! unless a `grok wrap` sink verifies delivery, or a multiplexer owns the mouse; `ui.mouse_capture` / `GROK_MOUSE_CAPTURE` force it
//! either way. It has no brand input and is evaluated once, before the first frame: a later XTVERSION reply never re-decides it.
//! Every input is a parameter, so the decision table can be checked exhaustively (it is the table formal models, input for input).

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// Env override: `auto` | `on` | `off` (also `[ui] mouse_capture` in config; env wins).
pub(crate) const MOUSE_CAPTURE_ENV: &str = "GROK_MOUSE_CAPTURE";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub(crate) enum MouseCapturePolicy {
    #[default]
    Auto,
    On,
    Off,
}

/// Why capture is on or off at startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureDecision {
    /// Capture on: today's behaviour for any non-minimal screen.
    On,
    /// Minimal screen: never captured (today's behaviour, including the JetBrains/Windows auto-minimal path).
    OffMinimalScreen,
    /// `auto` released the mouse: SSH, no `grok wrap` sink, no multiplexer.
    OffUnverifiedSsh,
    /// The user forced it off (`off`).
    OffForced,
}

impl CaptureDecision {
    pub(crate) fn capture(self) -> bool {
        matches!(self, Self::On)
    }

    /// The policy, not the screen mode, turned capture off: the toggle must exist and mode switches must honour it.
    pub(crate) fn released_by_policy(self) -> bool {
        matches!(self, Self::OffUnverifiedSsh | Self::OffForced)
    }
}

/// Facts read from the process environment and screen mode, passed in so the decision is pure.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CaptureEnv<'a> {
    /// Raw `GROK_MOUSE_CAPTURE` value, if set.
    pub(crate) grok_mouse_capture: Option<&'a str>,
    /// Any of SSH_CONNECTION / SSH_TTY / SSH_CLIENT is set.
    pub(crate) is_ssh: bool,
    /// A multiplexer (tmux, screen, Zellij, ...) is detected from the environment. A multiplexer still carries the SSH_* vars of the
    /// shell that started it, so this is also what keeps a locally attached tmux/screen on today's decision.
    pub(crate) multiplexer: bool,
    /// The screen mode is `Minimal` (explicit, relaunched, or auto for the JetBrains/Windows mouse leak).
    pub(crate) screen_minimal: bool,
}

impl MouseCapturePolicy {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "on" | "true" => Some(Self::On),
            "off" | "false" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Env beats config; an unparseable or empty value is ignored (falls to the next layer) rather than guessed at.
pub(crate) fn resolve_policy(env: Option<&str>, config: Option<&str>) -> MouseCapturePolicy {
    env.and_then(MouseCapturePolicy::parse)
        .or_else(|| config.and_then(MouseCapturePolicy::parse))
        .unwrap_or_default()
}

/// The whole startup decision. A minimal screen is never captured (today's behaviour, so the JetBrains/Windows auto-minimal path is
/// unchanged); otherwise an explicit policy wins, and `auto` releases the mouse only over SSH with no `grok wrap` sink and no multiplexer.
pub(crate) fn decide_capture(
    env: &CaptureEnv<'_>,
    config: Option<&str>,
    osc52_sink: bool,
) -> CaptureDecision {
    if env.screen_minimal {
        return CaptureDecision::OffMinimalScreen;
    }
    match resolve_policy(env.grok_mouse_capture, config) {
        MouseCapturePolicy::On => CaptureDecision::On,
        MouseCapturePolicy::Off => CaptureDecision::OffForced,
        MouseCapturePolicy::Auto => {
            if env.is_ssh && !osc52_sink && !env.multiplexer {
                CaptureDecision::OffUnverifiedSsh
            } else {
                CaptureDecision::On
            }
        }
    }
}

/// Whether the terminal context found a multiplexer. Fed to [decide_capture] from the environment only (TMUX, ZELLIJ or
/// ZELLIJ_SESSION_NAME, STY, HERDR_ENV, ...); an XTVERSION reply never reaches it, so the decision is made once at startup.
pub(crate) fn multiplexer_present(kind: crate::terminal::MultiplexerKind, term: Option<&str>) -> bool {
    kind != crate::terminal::MultiplexerKind::Undetected || term.is_some_and(term_names_multiplexer)
}

/// ssh forwards TERM but not TMUX, ZELLIJ or STY, so a tmux or screen TERM is the only trace of a local multiplexer when
/// grok runs on the far side of an ssh from inside one. tmux sets tmux or tmux-256color (the default since 3.3) and screen sets
/// screen, screen-256color or screen.xterm-256color. Zellij never sets TERM, so there is no Zellij case here.
fn term_names_multiplexer(term: &str) -> bool {
    term.starts_with("tmux") || term.starts_with("screen")
}

/// Whether capture is on when a non-minimal screen is entered mid-session (/fullscreen, the minimal-to-inline fallback):
/// the user's own toggle if they made one, else the startup policy. Never an unconditional `true`.
pub(crate) fn capture_on_entering(user_choice: Option<bool>, off_by_policy: bool) -> bool {
    user_choice.unwrap_or(!off_by_policy)
}

/// Set at startup when the policy (not the user) turned capture off, so mode switches and the toggle default agree with it.
static CAPTURE_OFF_BY_POLICY: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_off_by_policy(off: bool) {
    CAPTURE_OFF_BY_POLICY.store(off, Ordering::Release);
}

pub(crate) fn off_by_policy() -> bool {
    CAPTURE_OFF_BY_POLICY.load(Ordering::Acquire)
}

const NO_CHOICE: u8 = 0;
const CHOSE_ON: u8 = 1;
const CHOSE_OFF: u8 = 2;

/// The user's last explicit toggle, if any. It outlives mode switches and beats the policy.
static USER_CAPTURE_CHOICE: AtomicU8 = AtomicU8::new(NO_CHOICE);

pub(crate) fn record_user_choice(on: bool) {
    USER_CAPTURE_CHOICE.store(if on { CHOSE_ON } else { CHOSE_OFF }, Ordering::Release);
}

pub(crate) fn user_choice() -> Option<bool> {
    match USER_CAPTURE_CHOICE.load(Ordering::Acquire) {
        CHOSE_ON => Some(true),
        CHOSE_OFF => Some(false),
        _ => None,
    }
}

/// [capture_on_entering] with the live statics.
pub(crate) fn capture_when_entering_screen() -> bool {
    capture_on_entering(user_choice(), off_by_policy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use CaptureDecision::*;

    struct Row {
        name: &'static str,
        env_var: Option<&'static str>,
        config: Option<&'static str>,
        ssh: bool,
        mux: bool,
        minimal: bool,
        sink: bool,
        expect: CaptureDecision,
    }

    #[allow(clippy::too_many_arguments)]
    const fn row(
        name: &'static str,
        env_var: Option<&'static str>,
        config: Option<&'static str>,
        ssh: bool,
        mux: bool,
        minimal: bool,
        sink: bool,
        expect: CaptureDecision,
    ) -> Row {
        Row { name, env_var, config, ssh, mux, minimal, sink, expect }
    }

    /// Every named row of the decision table. Rows are the contract formal models; keep them in sync.
    #[rustfmt::skip]
    fn table() -> Vec<Row> {
        vec![
            // --- not SSH, policy unset: exactly today's decision (capture iff the screen is not minimal)
            row("local fullscreen",                None, None, false, false, false, false, On),
            row("local fullscreen with sink",      None, None, false, false, false, true,  On),
            row("local minimal",                   None, None, false, false, true,  false, OffMinimalScreen),
            row("local in tmux",                   None, None, false, true,  false, false, On),
            // --- SSH, auto: released unless a wrap sink or a multiplexer is present. No brand input exists.
            row("ssh plain",                       None, None, true,  false, false, false, OffUnverifiedSsh),
            row("ssh with wrap sink",              None, None, true,  false, false, true,  On),
            row("ssh in tmux/screen (mux owns the mouse)", None, None, true, true, false, false, On),
            row("local tmux with stale SSH vars (Dloc)",   None, None, true, true, false, false, On),
            row("ssh in mux with sink",            None, None, true,  true,  false, true,  On),
            row("ssh minimal",                     None, None, true,  false, true,  false, OffMinimalScreen),
            row("ssh minimal in mux",              None, None, true,  true,  true,  false, OffMinimalScreen),
            // --- explicit config
            row("config on, ssh plain (f)",        None, Some("on"),   true,  false, false, false, On),
            row("config on, ssh in mux",           None, Some("on"),   true,  true,  false, false, On),
            row("config off, local",               None, Some("off"),  false, false, false, false, OffForced),
            row("config off, ssh in mux",          None, Some("off"),  true,  true,  false, false, OffForced),
            row("config auto, ssh plain",          None, Some("auto"), true,  false, false, false, OffUnverifiedSsh),
            row("config auto, ssh in mux",         None, Some("auto"), true,  true,  false, false, On),
            row("config on, minimal stays off",    None, Some("on"),   false, false, true,  false, OffMinimalScreen),
            // --- env override beats config
            row("env on beats config off (f)",     Some("on"),  Some("off"), true,  false, false, false, On),
            row("env off beats config on",         Some("off"), Some("on"),  false, false, false, false, OffForced),
            row("env auto beats config on",        Some("auto"), Some("on"), true,  false, false, false, OffUnverifiedSsh),
            row("env is case-insensitive",         Some("ON"),  None,        true,  false, false, false, On),
            row("env true alias",                  Some("true"), None,       true,  false, false, false, On),
            row("env false alias",                 Some("false"), None,      false, false, false, false, OffForced),
            // --- garbage falls through to the next layer, never guessed
            row("bad env falls to config on",      Some("sideways"), Some("on"),  true, false, false, false, On),
            row("bad env, bad config -> auto ssh", Some("sideways"), Some("zzz"), true, false, false, false, OffUnverifiedSsh),
            row("bad env, bad config -> auto local", Some("sideways"), Some("zzz"), false, false, false, false, On),
            row("empty env falls through",         Some(""), Some("off"), false, false, false, false, OffForced),
        ]
    }

    #[test]
    fn decision_table_matches_every_row() {
        for r in table() {
            let env = CaptureEnv {
                grok_mouse_capture: r.env_var,
                is_ssh: r.ssh,
                multiplexer: r.mux,
                screen_minimal: r.minimal,
            };
            assert_eq!(decide_capture(&env, r.config, r.sink), r.expect, "row: {}", r.name);
        }
    }

    /// The independent statement of the rule, over the full cross product of inputs.
    fn oracle(env_var: Option<&str>, config: Option<&str>, ssh: bool, mux: bool, minimal: bool, sink: bool) -> CaptureDecision {
        if minimal {
            return OffMinimalScreen;
        }
        let parse = |v: Option<&str>| match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on" | "true") => Some(On),
            Some("off" | "false") => Some(OffForced),
            Some("auto") => Some(OffUnverifiedSsh),
            _ => None,
        };
        match parse(env_var).or_else(|| parse(config)) {
            Some(OffUnverifiedSsh) | None => {
                if ssh && !sink && !mux { OffUnverifiedSsh } else { On }
            }
            Some(decided) => decided,
        }
    }

    #[test]
    fn decision_matches_the_rule_over_the_full_input_cross_product() {
        let settings = [None, Some("auto"), Some("on"), Some("off"), Some("sideways")];
        for env_var in settings {
            for config in settings {
                for bits in 0u8..16 {
                    let (ssh, mux, minimal, sink) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
                    let env = CaptureEnv { grok_mouse_capture: env_var, is_ssh: ssh, multiplexer: mux, screen_minimal: minimal };
                    assert_eq!(
                        decide_capture(&env, config, sink),
                        oracle(env_var, config, ssh, mux, minimal, sink),
                        "env={env_var:?} config={config:?} ssh={ssh} mux={mux} minimal={minimal} sink={sink}"
                    );
                }
            }
        }
    }

    #[test]
    fn not_ssh_unset_policy_is_exactly_todays_decision() {
        // Criterion (d): with no SSH vars and no policy set, capture iff the screen is not minimal, whatever else is present.
        for minimal in [false, true] {
            for sink in [false, true] {
                for mux in [false, true] {
                    let env = CaptureEnv { grok_mouse_capture: None, is_ssh: false, multiplexer: mux, screen_minimal: minimal };
                    let d = decide_capture(&env, None, sink);
                    assert_eq!(d.capture(), !minimal);
                    assert!(!d.released_by_policy(), "policy must not claim a local release");
                }
            }
        }
    }

    #[test]
    fn force_on_always_captures_a_non_minimal_screen() {
        // Criterion (f)
        for sink in [false, true] {
            for ssh in [false, true] {
                for mux in [false, true] {
                    let env = CaptureEnv { grok_mouse_capture: Some("on"), is_ssh: ssh, multiplexer: mux, screen_minimal: false };
                    assert_eq!(decide_capture(&env, Some("off"), sink), On);
                }
            }
        }
    }

    #[test]
    fn policy_precedence_env_then_config_then_auto() {
        use MouseCapturePolicy::*;
        assert_eq!(resolve_policy(None, None), Auto);
        assert_eq!(resolve_policy(None, Some("off")), Off);
        assert_eq!(resolve_policy(Some("on"), Some("off")), On);
        assert_eq!(resolve_policy(Some("OFF"), None), Off);
        assert_eq!(resolve_policy(Some(" on "), None), On);
        assert_eq!(resolve_policy(Some("sideways"), Some("on")), On);
        assert_eq!(resolve_policy(Some("sideways"), Some("also-bad")), Auto);
        assert_eq!(resolve_policy(Some(""), None), Auto);
    }

    #[test]
    fn user_choice_always_wins_when_a_screen_is_entered() {
        // R1: /fullscreen and the minimal-to-inline fallback never override the user's toggle, in either direction
        for off_by_policy in [false, true] {
            assert!(capture_on_entering(Some(true), off_by_policy));
            assert!(!capture_on_entering(Some(false), off_by_policy));
            // no toggle yet: the startup policy
            assert_eq!(capture_on_entering(None, off_by_policy), !off_by_policy);
        }
    }

    #[test]
    fn zellij_environment_counts_as_a_multiplexer_so_ssh_keeps_capture() {
        use std::collections::HashMap;
        let env_of = |vars: &[(&str, &str)]| -> HashMap<String, String> {
            vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        let decide = |vars: &[(&str, &str)]| {
            let kind = crate::terminal::detect_multiplexer_from_env(&env_of(vars));
            decide_capture(
                &CaptureEnv {
                    grok_mouse_capture: None,
                    is_ssh: true,
                    multiplexer: multiplexer_present(kind, None),
                    screen_minimal: false,
                },
                None,
                false,
            )
        };
        assert_eq!(decide(&[("ZELLIJ", "0")]), On, "ZELLIJ");
        assert_eq!(decide(&[("ZELLIJ_SESSION_NAME", "s")]), On, "ZELLIJ_SESSION_NAME");
        assert_eq!(decide(&[("ZELLIJ", "0"), ("ZELLIJ_SESSION_NAME", "s")]), On, "both");
        assert_eq!(decide(&[("TMUX", "/tmp/x,1,0")]), On, "tmux, for contrast");
        assert_eq!(decide(&[]), OffUnverifiedSsh, "no multiplexer over SSH releases capture");
        assert_eq!(decide(&[("ZELLIJ_VERSION", "0.46.1")]), OffUnverifiedSsh, "the version var alone is not a marker");
    }

    #[test]
    fn forwarded_tmux_or_screen_term_counts_as_a_multiplexer_so_ssh_keeps_capture() {
        use crate::terminal::MultiplexerKind::Undetected;
        let decide = |term: Option<&str>| {
            decide_capture(
                &CaptureEnv {
                    grok_mouse_capture: None,
                    is_ssh: true,
                    multiplexer: multiplexer_present(Undetected, term),
                    screen_minimal: false,
                },
                None,
                false,
            )
        };
        for term in ["tmux-256color", "tmux", "screen", "screen-256color", "screen.xterm-256color"] {
            assert_eq!(decide(Some(term)), On, "TERM={term}: ssh from inside a local tmux or screen keeps capture");
        }
        for term in ["xterm-256color", "xterm-ghostty", "alacritty", "xterm-kitty", "dumb", ""] {
            assert_eq!(decide(Some(term)), OffUnverifiedSsh, "TERM={term} is not a multiplexer");
        }
        assert_eq!(decide(None), OffUnverifiedSsh, "no TERM");
    }

    #[test]
    fn term_alone_never_marks_zellij_or_changes_a_detected_multiplexer() {
        use crate::terminal::MultiplexerKind::{Tmux, Undetected, Zellij};
        assert!(multiplexer_present(Zellij, Some("xterm-256color")), "a detected Zellij stays a multiplexer under any TERM");
        assert!(multiplexer_present(Tmux, None));
        assert!(!multiplexer_present(Undetected, Some("xterm-256color")));
    }
}
