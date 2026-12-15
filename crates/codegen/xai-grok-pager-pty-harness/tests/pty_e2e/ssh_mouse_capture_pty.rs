// Per-test-case module for the `pty_e2e_clipboard` integration test crate.
//! Mouse capture over SSH: the startup default, the force-on setting, local byte-identity, mode restore on every exit, Ctrl+C.
#[allow(unused_imports)]
use super::common::*;

const EXIT_TIMEOUT: Duration = Duration::from_secs(15);
const DRAIN: Duration = Duration::from_secs(2);

/// Environment that makes the pager believe it runs over SSH from a terminal it cannot identify (Terminal.app and
/// iTerm2 both look like this on a RHEL host: TERM_PROGRAM/LC_TERMINAL do not cross).
fn ssh_unknown_env() -> Vec<EnvOp<'static>> {
    let mut ops = local_env();
    ops.push(EnvOp::set("SSH_CONNECTION", "scripted-test 1 127.0.0.1 2"));
    ops
}

/// A plain local terminal: no SSH markers, no brand markers, no wrap sink.
fn local_env() -> Vec<EnvOp<'static>> {
    let mut ops: Vec<EnvOp<'static>> = [
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "LC_TERMINAL",
        "ITERM_SESSION_ID",
        "TERM_SESSION_ID",
        "GROK_MOUSE_CAPTURE",
        "GROK_OSC52_SINK",
        "LC_GROK_OSC52_SINK",
    ]
    .into_iter()
    .map(EnvOp::remove)
    .collect();
    ops.push(EnvOp::set("TERM", "xterm-256color"));
    ops
}

fn spawn_at_welcome(content: &ContentController, env: &[EnvOp<'_>]) -> PtyHarness {
    let binary = pager_binary().expect("resolve pager binary");
    let mut harness = PtyHarness::spawn_with_content_env_ops_in_dir(
        &binary,
        DEFAULT_ROWS,
        DEFAULT_COLS,
        content,
        &[],
        env,
        Some(content.home()),
    )
    .expect("spawn pager");
    harness
        .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
        .expect("welcome");
    harness.update(Duration::from_millis(300));
    harness
}

fn assert_all_restored(harness: &PtyHarness, why: &str) {
    let modes = harness.terminal_modes();
    assert!(!modes.alt_screen, "{why}: alt screen left on");
    assert!(!modes.mouse_reporting, "{why}: mouse reporting left on");
    assert!(!modes.bracketed_paste, "{why}: bracketed paste left on");
    assert!(!modes.focus_in_out, "{why}: focus reporting left on");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn ssh_default_releases_the_mouse_and_ctrl_c_restores_modes() {
    let content = ContentController::start().await.expect("start content");
    let mut harness = spawn_at_welcome(&content, &ssh_unknown_env());
    let modes = harness.terminal_modes();
    assert!(modes.alt_screen, "fullscreen stays on over SSH");
    assert!(
        !modes.mouse_reporting,
        "over unverified SSH the terminal must keep native click-drag selection"
    );
    quit_with_double_ctrl_c(&mut harness);
    harness.wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN).expect("exit");
    assert_all_restored(&harness, "quit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn local_default_still_captures_the_mouse() {
    // Criterion (d): off SSH the startup modes are what they were before the policy existed.
    let content = ContentController::start().await.expect("start content");
    let mut harness = spawn_at_welcome(&content, &local_env());
    let modes = harness.terminal_modes();
    assert!(modes.alt_screen && modes.mouse_reporting, "local keeps capture: {modes:?}");
    quit_with_double_ctrl_c(&mut harness);
    harness.wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN).expect("exit");
    assert_all_restored(&harness, "local quit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn env_forces_capture_on_over_ssh_and_sighup_restores_modes() {
    // Criterion (f) via GROK_MOUSE_CAPTURE, and (e) for SIGHUP.
    let content = ContentController::start().await.expect("start content");
    let mut env = ssh_unknown_env();
    env.push(EnvOp::set("GROK_MOUSE_CAPTURE", "on"));
    let mut harness = spawn_at_welcome(&content, &env);
    assert!(harness.terminal_modes().mouse_reporting, "GROK_MOUSE_CAPTURE=on must capture over SSH");
    harness.send_signal(libc::SIGHUP).expect("SIGHUP");
    harness.wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN).expect("exit after SIGHUP");
    assert_all_restored(&harness, "SIGHUP");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn config_forces_capture_on_over_ssh() {
    // Criterion (f) via [ui] mouse_capture = "on"
    let content = ContentController::start().await.expect("start content");
    seed_ui_config(&content, "mouse_capture = \"on\"");
    let mut harness = spawn_at_welcome(&content, &ssh_unknown_env());
    assert!(harness.terminal_modes().mouse_reporting, "[ui] mouse_capture = on must capture over SSH");
    quit_with_double_ctrl_c(&mut harness);
    harness.wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN).expect("exit");
    assert_all_restored(&harness, "forced-on quit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn ssh_default_sighup_restores_modes_even_with_capture_off() {
    let content = ContentController::start().await.expect("start content");
    let mut harness = spawn_at_welcome(&content, &ssh_unknown_env());
    harness.send_signal(libc::SIGHUP).expect("SIGHUP");
    harness.wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN).expect("exit after SIGHUP");
    assert_all_restored(&harness, "SIGHUP with capture off");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn ctrl_c_semantics_are_identical_local_ssh_and_forced_on() {
    // Criterion (c): first Ctrl+C arms the quit confirmation and leaves the pager running; the second exits. Same in every topology.
    let mut forced = ssh_unknown_env();
    forced.push(EnvOp::set("GROK_MOUSE_CAPTURE", "on"));
    for (label, env) in [("local", local_env()), ("ssh", ssh_unknown_env()), ("ssh forced on", forced)] {
        let content = ContentController::start().await.expect("start content");
        let mut harness = spawn_at_welcome(&content, &env);
        harness.inject_keys(keys::CTRL_C).expect("ctrl-c arm");
        harness.update(Duration::from_millis(400));
        assert!(harness.is_running().expect("poll"), "{label}: first Ctrl+C must only arm the confirmation");
        harness.inject_keys(keys::CTRL_C).expect("ctrl-c confirm");
        harness
            .wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN)
            .unwrap_or_else(|e| panic!("{label}: second Ctrl+C must exit: {e:#}"));
    }
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored"]
async fn ssh_inside_a_multiplexer_keeps_the_todays_capture() {
    // A multiplexer owns the mouse and carries the SSH_* vars of the shell that started it (a local tmux/screen too): auto must not release it
    let content = ContentController::start().await.expect("start content");
    let mut env = ssh_unknown_env();
    env.push(EnvOp::set("TMUX", "/tmp/tmux-1000/default,4242,0"));
    let mut harness = spawn_at_welcome(&content, &env);
    let modes = harness.terminal_modes();
    assert!(modes.alt_screen, "fullscreen stays on");
    assert!(modes.mouse_reporting, "SSH vars inside a multiplexer must keep today's mouse capture");
    quit_with_double_ctrl_c(&mut harness);
    harness.wait_for_exit_and_drain(EXIT_TIMEOUT, DRAIN).expect("exit");
    assert_all_restored(&harness, "quit");
}
