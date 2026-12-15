//! Startup policy for terminal mouse capture, as one pure decision.
//!
//! Capture steals click-drag from the terminal, so native selection (and Cmd+C in Terminal.app/iTerm2, which never reaches a
//! remote app) stops working. Over SSH the in-app copy path rides on OSC 52, which Terminal.app ignores and iTerm2 blocks by
//! default. [decide_capture] therefore releases the mouse over SSH unless delivery is verified; `ui.mouse_capture` / `GROK_MOUSE_CAPTURE`
//! force it either way. Every input is a parameter: there is no I/O here, so the decision table can be checked exhaustively.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::terminal::TerminalName;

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
    /// `auto` released the mouse: SSH, no `grok wrap` sink, brand not known to deliver OSC 52.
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
    pub(crate) is_ssh: bool,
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
/// unchanged); otherwise an explicit policy wins, and `auto` releases the mouse only over SSH when OSC 52 delivery is unverified
/// (no `grok wrap` sink and a brand not known to apply OSC 52).
pub(crate) fn decide_capture(
    env: &CaptureEnv<'_>,
    brand: TerminalName,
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
            if env.is_ssh && !osc52_sink && !brand.supports_osc52_clipboard() {
                CaptureDecision::OffUnverifiedSsh
            } else {
                CaptureDecision::On
            }
        }
    }
}

/// Set at startup when the policy (not the user) turned capture off, so mode switches and the toggle default agree with it.
static CAPTURE_OFF_BY_POLICY: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_off_by_policy(off: bool) {
    CAPTURE_OFF_BY_POLICY.store(off, Ordering::Release);
}

pub(crate) fn off_by_policy() -> bool {
    CAPTURE_OFF_BY_POLICY.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CaptureDecision::*;
    use TerminalName::*;

    struct Row {
        name: &'static str,
        env_var: Option<&'static str>,
        config: Option<&'static str>,
        is_ssh: bool,
        minimal: bool,
        brand: TerminalName,
        sink: bool,
        expect: CaptureDecision,
    }

    const fn row(
        name: &'static str,
        env_var: Option<&'static str>,
        config: Option<&'static str>,
        is_ssh: bool,
        minimal: bool,
        brand: TerminalName,
        sink: bool,
        expect: CaptureDecision,
    ) -> Row {
        Row { name, env_var, config, is_ssh, minimal, brand, sink, expect }
    }

    /// Every input row of the decision table. Rows are the contract formal models; keep them in sync.
    #[rustfmt::skip]
    fn table() -> Vec<Row> {
        vec![
            // --- local / non-SSH, policy unset: exactly today's decision (capture iff the screen is not minimal)
            row("local fullscreen unknown",        None, None, false, false, Unknown,       false, On),
            row("local fullscreen apple terminal", None, None, false, false, AppleTerminal, false, On),
            row("local fullscreen iterm2",         None, None, false, false, Iterm2,        false, On),
            row("local fullscreen ghostty",        None, None, false, false, Ghostty,       false, On),
            row("local fullscreen sink",           None, None, false, false, Unknown,       true,  On),
            row("local minimal unknown",           None, None, false, true,  Unknown,       false, OffMinimalScreen),
            row("local minimal jetbrains",         None, None, false, true,  JetBrains,     false, OffMinimalScreen),
            row("local minimal iterm2",            None, None, false, true,  Iterm2,        false, OffMinimalScreen),
            // --- SSH, auto: released unless OSC 52 delivery is verified
            row("ssh unknown",                     None, None, true,  false, Unknown,       false, OffUnverifiedSsh),
            row("ssh apple terminal",              None, None, true,  false, AppleTerminal, false, OffUnverifiedSsh),
            row("ssh vte",                         None, None, true,  false, Vte,           false, OffUnverifiedSsh),
            row("ssh iterm2 (clipboard access is opt-in)", None, None, true, false, Iterm2,   false, OffUnverifiedSsh),
            row("ssh ghostty",                     None, None, true,  false, Ghostty,       false, On),
            row("ssh kitty",                       None, None, true,  false, Kitty,         false, On),
            row("ssh wezterm",                     None, None, true,  false, WezTerm,       false, On),
            row("ssh unknown with wrap sink",      None, None, true,  false, Unknown,       true,  On),
            row("ssh apple terminal with sink",    None, None, true,  false, AppleTerminal, true,  On),
            row("ssh minimal unknown",             None, None, true,  true,  Unknown,       false, OffMinimalScreen),
            row("ssh minimal jetbrains",           None, None, true,  true,  JetBrains,     false, OffMinimalScreen),
            // --- explicit config
            row("config on, ssh unknown (f)",      None, Some("on"),   true,  false, Unknown, false, On),
            row("config on, ssh apple terminal",   None, Some("on"),   true,  false, AppleTerminal, false, On),
            row("config off, local",               None, Some("off"),  false, false, Ghostty, false, OffForced),
            row("config off, ssh iterm2",          None, Some("off"),  true,  false, Iterm2,  false, OffForced),
            row("config auto, ssh unknown",        None, Some("auto"), true,  false, Unknown, false, OffUnverifiedSsh),
            row("config on, minimal stays off",    None, Some("on"),   false, true,  Unknown, false, OffMinimalScreen),
            row("config on, jetbrains minimal",    None, Some("on"),   false, true,  JetBrains, false, OffMinimalScreen),
            // --- env override beats config
            row("env on beats config off (f)",     Some("on"),  Some("off"), true,  false, Unknown, false, On),
            row("env off beats config on",         Some("off"), Some("on"),  false, false, Unknown, false, OffForced),
            row("env auto beats config on",        Some("auto"), Some("on"), true,  false, Unknown, false, OffUnverifiedSsh),
            row("env on, ssh unknown, no config",  Some("on"),  None,        true,  false, Unknown, false, On),
            row("env is case-insensitive",         Some("ON"),  None,        true,  false, Unknown, false, On),
            row("env true alias",                  Some("true"), None,       true,  false, Unknown, false, On),
            row("env false alias",                 Some("false"), None,      false, false, Unknown, false, OffForced),
            // --- garbage falls through to the next layer, never guessed
            row("bad env falls to config on",      Some("sideways"), Some("on"),  true, false, Unknown, false, On),
            row("bad env, bad config -> auto ssh", Some("sideways"), Some("zzz"), true, false, Unknown, false, OffUnverifiedSsh),
            row("bad env, bad config -> auto local", Some("sideways"), Some("zzz"), false, false, Unknown, false, On),
            row("empty env falls through",         Some(""), Some("off"), false, false, Unknown, false, OffForced),
        ]
    }

    #[test]
    fn decision_table_matches_every_row() {
        for r in table() {
            let env = CaptureEnv {
                grok_mouse_capture: r.env_var,
                is_ssh: r.is_ssh,
                screen_minimal: r.minimal,
            };
            assert_eq!(decide_capture(&env, r.brand, r.config, r.sink), r.expect, "row: {}", r.name);
        }
    }

    #[test]
    fn non_ssh_unset_policy_is_exactly_todays_decision_for_every_brand() {
        // Criterion (d): off SSH, with no policy set, capture iff the screen is not minimal, whatever the brand or sink.
        let brands = [
            Unknown, AppleTerminal, Ghostty, Iterm2, WarpTerminal, VsCode, Cursor, Windsurf, Zed, WezTerm, Kitty,
            Alacritty, Rio, Foot, JetBrains, GrokDesktop, Vte, Terminator,
        ];
        for brand in brands {
            for minimal in [false, true] {
                for sink in [false, true] {
                    let env = CaptureEnv { grok_mouse_capture: None, is_ssh: false, screen_minimal: minimal };
                    let d = decide_capture(&env, brand, None, sink);
                    assert_eq!(d.capture(), !minimal, "{brand:?} minimal={minimal} sink={sink}");
                    assert!(!d.released_by_policy(), "{brand:?}: policy must not claim a local release");
                }
            }
        }
    }

    #[test]
    fn minimal_screen_is_never_captured_whatever_the_policy() {
        for env_var in [None, Some("on"), Some("off"), Some("auto")] {
            for ssh in [false, true] {
                let env = CaptureEnv { grok_mouse_capture: env_var, is_ssh: ssh, screen_minimal: true };
                assert_eq!(decide_capture(&env, Unknown, Some("on"), true), OffMinimalScreen);
            }
        }
    }

    #[test]
    fn force_on_always_captures_a_non_minimal_screen() {
        // Criterion (f)
        for brand in [Unknown, AppleTerminal, Iterm2, Vte] {
            for sink in [false, true] {
                for ssh in [false, true] {
                    let env = CaptureEnv { grok_mouse_capture: Some("on"), is_ssh: ssh, screen_minimal: false };
                    assert_eq!(decide_capture(&env, brand, Some("off"), sink), On);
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
}
