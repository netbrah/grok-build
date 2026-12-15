//! Paste-back OAuth sign-in for an MCP server on the `/mcps` tab.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::actions::McpAuthTriggerOutcome;
    use xai_grok_shell::extensions::mcp::McpAuthUrlNotification;

    const URL: &str = "https://mcp.example.com/authorize?response_type=code&client_id=c1&redirect_uri=http%3A%2F%2F127.0.0.1%3A41234%2Fcallback&state=s1&code_challenge=x";
    const GOOD: &str = "http://127.0.0.1:41234/callback?code=SECRETCODE&state=SECRETSTATE";

    fn form() -> McpAuthPasteState {
        McpAuthPasteState::from_notification(&McpAuthUrlNotification {
            session_id: "s".into(),
            server_name: "docs".into(),
            authorize_url: URL.into(),
            callback_port: 41234,
            deadline_unix_ms: 1_000_000,
        })
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn url_ready_opens_awaiting_paste_with_countdown() {
        let f = form();
        assert_eq!(f.phase, McpAuthPastePhase::AwaitingPaste);
        assert_eq!(f.remaining_secs(1_000_000 - 581_000), 581);
        assert_eq!(f.pending_label(1_000_000 - 581_000), "authenticating... 9:41 left");
        let (status, tone) = f.status_line(1_000_000 - 61_000);
        assert!(status.contains("1:01"), "{status}");
        assert_eq!(tone, StatusTone::Muted);
    }

    #[test]
    fn bad_paste_stays_open_and_never_echoes_the_input() {
        let mut f = form();
        assert!(f.apply_paste("http://127.0.0.1:9999/callback?code=SECRETCODE&state=SECRETSTATE"));
        assert_eq!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Changed);
        assert_eq!(f.phase, McpAuthPastePhase::AwaitingPaste);
        let err = f.error.clone().expect("bad paste error");
        assert!(err.contains("41234"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
        assert!(!f.has_input(), "a rejected paste is cleared");
        assert!(f.apply_paste("not a url"));
        assert_eq!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Changed);
        assert!(f.error.is_some());
        assert!(f.apply_paste("http://127.0.0.1:41234/callback?state=SECRETSTATE"));
        assert_eq!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Changed);
        assert!(f.error.as_deref().unwrap().contains("no authorization code"));
    }

    #[test]
    fn good_paste_submits_then_success_shows_the_key() {
        let mut f = form();
        // Split across wrapped lines, as a terminal selection often delivers it.
        assert!(f.apply_paste("http://127.0.0.1:41234/callback?code=SECRET\nCODE&state=SECRETSTATE\n"));
        let preview = f.input_preview().unwrap();
        assert!(preview.starts_with("http://127.0.0.1:41234/callback"), "{preview}");
        assert!(!preview.contains("SECRET"), "{preview}");
        assert!(!format!("{f:?}").contains("SECRET"));
        assert!(!format!("{:?}", PastedRedirectUrl(GOOD.into())).contains("SECRET"));
        let out = f.handle_key(&key(KeyCode::Enter));
        assert_eq!(
            out,
            McpAuthPasteOutcome::Submit {
                server_name: "docs".into(),
                redirect_url: PastedRedirectUrl(GOOD.into()),
            }
        );
        assert_eq!(f.phase, McpAuthPastePhase::Submitting);
        assert!(!f.has_input());
        // Typing while submitting is ignored.
        assert_eq!(f.handle_key(&key(KeyCode::Char('a'))), McpAuthPasteOutcome::Unchanged);
        f.apply_submit_result(Ok(()));
        assert_eq!(f.phase, McpAuthPastePhase::Connecting);
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Authenticated {
            key: Some("docs:https://mcp.example.com/mcp".into()),
        }));
        assert_eq!(
            f.phase,
            McpAuthPastePhase::Succeeded { key: Some("docs:https://mcp.example.com/mcp".into()) }
        );
        let (status, tone) = f.status_line(0);
        assert!(status.contains("docs:https://mcp.example.com/mcp"), "{status}");
        assert_eq!(tone, StatusTone::Success);
        assert_eq!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Hide);
    }

    #[test]
    fn shell_rejection_of_a_paste_keeps_the_form_open() {
        let mut f = form();
        f.apply_paste(GOOD);
        assert!(matches!(f.handle_key(&key(KeyCode::Enter)), McpAuthPasteOutcome::Submit { .. }));
        f.apply_submit_result(Err((
            McpAuthSubmitErrorKind::UnknownAttempt,
            "That address belongs to a different sign-in attempt.".into(),
        )));
        assert_eq!(f.phase, McpAuthPastePhase::AwaitingPaste);
        assert!(f.error.is_some());
        assert!(f.apply_paste(GOOD), "the form takes another paste");
    }

    #[test]
    fn already_completed_moves_on_and_denied_fails() {
        let mut f = form();
        f.phase = McpAuthPastePhase::Submitting;
        f.apply_submit_result(Err((McpAuthSubmitErrorKind::AlreadyCompleted, "done".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Connecting);
        let mut f = form();
        f.phase = McpAuthPastePhase::Submitting;
        f.apply_submit_result(Err((McpAuthSubmitErrorKind::Denied, "access_denied".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Failed("access_denied".into()));
    }

    #[test]
    fn expiry_by_deadline_by_shell_and_by_trigger_says_press_i_again() {
        let mut f = form();
        assert!(f.tick(999_000));
        assert!(!f.tick(999_100), "same second, no redraw");
        assert!(f.tick(1_000_000));
        assert_eq!(f.phase, McpAuthPastePhase::Expired);
        assert!(f.status_line(1_000_000).0.contains("Press i"));
        assert!(!f.apply_paste(GOOD), "an expired form takes no paste");

        let mut f = form();
        f.phase = McpAuthPastePhase::Submitting;
        f.apply_submit_result(Err((McpAuthSubmitErrorKind::Expired, "expired".into())));
        assert_eq!(f.phase, McpAuthPastePhase::Expired);

        let mut f = form();
        f.apply_trigger_result(&Ok(McpAuthTriggerOutcome::Expired));
        assert_eq!(f.phase, McpAuthPastePhase::Expired);
        assert_eq!(f.status_line(0).0, EXPIRED_MESSAGE);
    }

    #[test]
    fn copy_and_hide_keys_work_in_every_phase() {
        let mut f = form();
        assert_eq!(f.handle_key(&ctrl('y')), McpAuthPasteOutcome::Copy);
        f.note_copy(ClipboardDelivery::Unverified);
        assert!(f.copy_notice.as_deref().unwrap().contains("OSC 52"));
        f.phase = McpAuthPastePhase::Expired;
        assert_eq!(f.handle_key(&ctrl('y')), McpAuthPasteOutcome::Copy);
        assert_eq!(f.handle_key(&key(KeyCode::Esc)), McpAuthPasteOutcome::Hide);
    }

    /// Every footer key in [`MCP_AUTH_PASTE_KEYS`] has a handler arm.
    #[test]
    fn auth_paste_keys_match_handler() {
        for (k, label) in MCP_AUTH_PASTE_KEYS {
            let mut f = form();
            f.apply_paste(GOOD);
            let ev = match *k {
                MCP_AUTH_SUBMIT_KEY => key(KeyCode::Enter),
                MCP_AUTH_COPY_KEY => ctrl('y'),
                MCP_AUTH_HIDE_KEY => key(KeyCode::Esc),
                other => panic!("footer key {other} ({label}) has no test mapping"),
            };
            let out = f.handle_key(&ev);
            assert!(
                !matches!(out, McpAuthPasteOutcome::Unchanged | McpAuthPasteOutcome::Changed),
                "footer key {k} ({label}) is not handled: {out:?}"
            );
        }
    }

    #[test]
    fn url_wraps_into_undecorated_rows_that_rejoin() {
        let rows = wrap_url(URL, 30);
        assert!(rows.iter().all(|r| r.chars().count() <= 30));
        assert_eq!(rows.concat(), URL);
    }

    #[test]
    fn render_shows_url_rows_and_hides_the_paste() {
        let theme = Theme::default();
        let mut f = form();
        f.apply_paste(GOOD);
        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        render_mcp_auth_paste(&mut buf, area, &f, &theme, 0);
        let text: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("docs · Sign in"));
        assert!(text.replace(['\n', ' '], "").contains(&URL.replace(' ', "")));
        assert!(!text.contains("SECRET"), "{text}");
    }
}
