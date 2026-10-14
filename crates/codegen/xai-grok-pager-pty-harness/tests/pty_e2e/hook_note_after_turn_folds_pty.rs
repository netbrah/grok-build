use super::common::*;

const HEADER: &str = "HOOK_NOTE_FINISHED";
const BODY: &str = "HOOK_NOTE_BODY";
const TAIL: &str = "HOOK_NOTE_DETAIL_TAIL";
const ANSWER: &str = "HOOK_NOTE_ANSWER";

fn double_click_header(harness: &mut PtyHarness) {
    let screen = harness.screen_contents();
    let (row, col) = locate_screen_text(&screen, HEADER)
        .unwrap_or_else(|| panic!("missing note header:\n{screen}"));
    let clicks = format!(
        "{}{}{}{}",
        sgr_mouse(0, row, col, 'M'),
        sgr_mouse(0, row, col, 'm'),
        sgr_mouse(0, row, col, 'M'),
        sgr_mouse(0, row, col, 'm'),
    );
    harness
        .inject_keys(clicks.as_bytes())
        .expect("double-click note header");
    harness.update(Duration::from_millis(300));
}

/// A real Stop hook displays a folded note after the answer; folding never feeds the note to inference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run pty_e2e_scroll_selection with --ignored"]
async fn hook_note_after_turn_folds_pty() {
    let content = ContentController::start().await.expect("start content");
    let note = format!("{HEADER}\n| {BODY}: {}{TAIL} |", "detail ".repeat(80));
    let output = content.home().join("note output.json");
    std::fs::write(&output, json!({ "systemMessage": note }).to_string())
        .expect("seed hook output");
    let quoted_path = output.to_string_lossy().replace('\'', "'\\''");
    seed_hook_spec(
        &content,
        "folded-stop-note.json",
        &json!({
            "hooks": { "Stop": [{ "hooks": [{
                "type": "command", "command": format!("cat -- '{quoted_path}'"), "timeout": 5
            }] }] }
        }),
    );
    content.set_response(ANSWER);
    let binary = pager_binary().expect("resolve pager binary");
    let mut harness = PtyHarness::spawn_with_content_in_dir(
        &binary,
        DEFAULT_ROWS,
        DEFAULT_COLS,
        &content,
        &["--trust"],
        Some(content.home()),
    )
    .expect("spawn pager");
    harness
        .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
        .expect("welcome");
    harness
        .inject_keys(format!("{PROMPT}\r").as_bytes())
        .expect("submit prompt");
    harness
        .wait_for_text(HEADER, Duration::from_secs(45))
        .expect("Stop hook note");
    harness
        .wait_for_text("Worked for", Duration::from_secs(15))
        .expect("turn completed");
    let screen = harness.screen_contents();
    let (answer_row, _) = locate_screen_text(&screen, ANSWER).expect("answer visible");
    let (note_row, _) = locate_screen_text(&screen, HEADER).expect("note visible");
    assert!(
        note_row > answer_row,
        "note must follow the answer:\n{screen}"
    );
    assert!(
        !screen.contains(BODY),
        "note body must start collapsed:\n{screen}"
    );
    assert!(
        screen
            .lines()
            .any(|line| line.contains(HEADER) && line.contains('▸')),
        "collapsed note must show its disclosure arrow:\n{screen}"
    );

    harness.inject_keys(b"\t").expect("focus scrollback");
    double_click_header(&mut harness);
    harness
        .wait_for_text(TAIL, Duration::from_secs(10))
        .expect("full note beyond 256 chars");
    let screen = harness.screen_contents();
    assert!(screen.contains(BODY), "expanded body:\n{screen}");
    assert!(
        screen
            .lines()
            .any(|line| line.contains(HEADER) && line.contains('▾')),
        "expanded disclosure arrow:\n{screen}"
    );
    double_click_header(&mut harness);
    let screen = harness.screen_contents();
    assert!(screen.contains(HEADER));
    assert!(
        !screen.contains(BODY) && !screen.contains(TAIL),
        "note must collapse again:\n{screen}"
    );

    harness.inject_keys(b"\t").expect("return to prompt");
    content.set_response("HOOK_NOTE_SECOND_ANSWER");
    harness.inject_keys(b"next\r").expect("second turn");
    harness
        .wait_for_text("HOOK_NOTE_SECOND_ANSWER", Duration::from_secs(45))
        .expect("second answer");
    let requests = content.request_bodies();
    assert!(requests.len() >= 2, "both turns must reach inference");
    for request in requests {
        let wire = request.to_string();
        assert!(
            !wire.contains(HEADER) && !wire.contains(BODY) && !wire.contains(TAIL),
            "display-only note entered a model request"
        );
    }
    assert!(!harness.contains_text("panicked"));
    harness.quit().expect("clean quit");
}
