//! Unit tests for [`super`]: the tty bytes the exit fence reads decode to the events crossterm would produce.

use super::*;

fn decode(bytes: &[u8]) -> Vec<Token> {
    let mut parser = InputParser::default();
    let mut out: Vec<Token> = bytes.iter().flat_map(|&b| parser.push(b)).collect();
    out.extend(parser.finish());
    out
}

fn k(code: KeyCode, modifiers: KeyModifiers) -> Token {
    Token::Event(Event::Key(KeyEvent::new(code, modifiers)))
}

#[test]
fn a_cursor_reply_decodes_to_column_and_row_from_zero() {
    assert_eq!(decode(b"\x1b[5;80R"), vec![Token::Cursor((79, 4))]);
}

#[test]
fn text_and_control_bytes_decode_like_crossterm() {
    assert_eq!(
        decode("aZ\u{e9}\r\t\x7f\x03\n\x00\x1f".as_bytes()),
        vec![
            k(KeyCode::Char('a'), KeyModifiers::NONE),
            k(KeyCode::Char('Z'), KeyModifiers::SHIFT),
            k(KeyCode::Char('\u{e9}'), KeyModifiers::NONE),
            k(KeyCode::Enter, KeyModifiers::NONE),
            k(KeyCode::Tab, KeyModifiers::NONE),
            k(KeyCode::Backspace, KeyModifiers::NONE),
            k(KeyCode::Char('c'), KeyModifiers::CONTROL),
            k(KeyCode::Char('j'), KeyModifiers::CONTROL),
            k(KeyCode::Char(' '), KeyModifiers::CONTROL),
            k(KeyCode::Char('7'), KeyModifiers::CONTROL),
        ]
    );
}

#[test]
fn escape_alt_and_cursor_keys_decode_like_crossterm() {
    assert_eq!(
        decode(b"\x1bx\x1b[A\x1bOD\x1b[1;5C\x1b[3~\x1b[5;2~\x1b[Z\x1bOP\x1b"),
        vec![
            k(KeyCode::Char('x'), KeyModifiers::ALT),
            k(KeyCode::Up, KeyModifiers::NONE),
            k(KeyCode::Left, KeyModifiers::NONE),
            k(KeyCode::Right, KeyModifiers::CONTROL),
            k(KeyCode::Delete, KeyModifiers::NONE),
            k(KeyCode::PageUp, KeyModifiers::SHIFT),
            k(KeyCode::BackTab, KeyModifiers::SHIFT),
            k(KeyCode::F(1), KeyModifiers::NONE),
            k(KeyCode::Esc, KeyModifiers::NONE),
        ]
    );
}

#[test]
fn kitty_keys_keep_their_modifiers_and_event_type() {
    let mut release = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    release.kind = KeyEventKind::Release;
    assert_eq!(
        // 57376 is F13: kitty's keypad keys decode (round 7), its other functional keys still do not.
        decode(b"\x1b[99;5u\x1b[99;5:3u\x1b[27u\x1b[57376u"),
        vec![
            k(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Token::Event(Event::Key(release)),
            k(KeyCode::Esc, KeyModifiers::NONE),
        ],
        "a private-use functional key is dropped"
    );
}

#[test]
fn mouse_focus_and_paste_decode_like_crossterm() {
    assert_eq!(
        decode(b"\x1b[<0;10;5M\x1b[I\x1b[200~hi \x1b[6n there\x1b[201~q"),
        vec![
            Token::Event(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 9,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })),
            Token::Event(Event::FocusGained),
            Token::Event(Event::Paste("hi \x1b[6n there".into())),
            k(KeyCode::Char('q'), KeyModifiers::NONE),
        ],
        "paste text is never read as sequences"
    );
}

#[test]
fn an_unknown_sequence_is_dropped_without_eating_what_follows() {
    assert_eq!(
        decode(b"\x1b[?62;4c\x1b[12;3xy"),
        vec![k(KeyCode::Char('y'), KeyModifiers::NONE)]
    );
}

#[test]
fn a_sequence_split_across_reads_waits_for_its_end() {
    let mut parser = InputParser::default();
    assert!(parser.push(0x1b).is_empty());
    assert!(parser.push(b'[').is_empty());
    assert!(!parser.is_idle());
    assert!(parser.push(b'2').is_empty());
    assert_eq!(parser.push(b'R'), vec![]);
    assert!(parser.is_idle(), "a malformed reply is dropped");
}

#[test]
fn a_bracketed_paste_keeps_every_byte_even_unknown_sequences() {
    let body = "\x1b[?62c\x1b[12;3x\x1b]0;t\x07\x1b\x1bO\x00\x03\x1b[5;80R\x1b[200~z\r\n\t\x7f";
    let mut input = b"\x1b[200~".to_vec();
    input.extend_from_slice(body.as_bytes());
    input.extend_from_slice(b"\x1b[201~");
    assert_eq!(
        decode(&input),
        vec![Token::Event(Event::Paste(body.into()))]
    );
}

#[test]
fn an_escape_at_the_end_of_one_read_joins_the_rest_in_the_next() {
    let mut parser = InputParser::default();
    assert!(parser.push(0x1b).is_empty(), "a trailing ESC waits");
    let mut out = Vec::new();
    for &b in b"[1;5C" {
        out.extend(parser.push(b));
    }
    assert_eq!(out, vec![k(KeyCode::Right, KeyModifiers::CONTROL)]);
    assert!(parser.finish().is_empty());
}

// Round 7: keys crossterm 0.28.1 decodes that the fence dropped.

fn keypad(code: KeyCode, modifiers: KeyModifiers, state: KeyEventState) -> Token {
    Token::Event(Event::Key(KeyEvent::new_with_kind_and_state(
        code,
        modifiers,
        KeyEventKind::Press,
        state,
    )))
}

#[test]
fn kitty_keypad_keys_decode_like_crossterm() {
    assert_eq!(
        decode(b"\x1b[57400u\x1b[57414;129u\x1b[57417;5u\x1b[57427u"),
        vec![
            keypad(
                KeyCode::Char('1'),
                KeyModifiers::NONE,
                KeyEventState::KEYPAD
            ),
            keypad(
                KeyCode::Enter,
                KeyModifiers::NONE,
                KeyEventState::KEYPAD | KeyEventState::NUM_LOCK
            ),
            keypad(KeyCode::Left, KeyModifiers::CONTROL, KeyEventState::KEYPAD),
            keypad(
                KeyCode::KeypadBegin,
                KeyModifiers::NONE,
                KeyEventState::KEYPAD
            ),
        ]
    );
}

#[test]
fn lock_modifiers_become_key_state_like_crossterm() {
    assert_eq!(
        decode(b"\x1b[97;65u\x1b[3;129~"),
        vec![
            keypad(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                KeyEventState::CAPS_LOCK
            ),
            keypad(KeyCode::Delete, KeyModifiers::NONE, KeyEventState::NUM_LOCK),
        ]
    );
}

#[test]
fn a_sequence_left_unfinished_comes_back_as_esc_then_its_characters() {
    assert_eq!(
        decode(b"\x1b[1;"),
        vec![
            k(KeyCode::Esc, KeyModifiers::NONE),
            k(KeyCode::Char('['), KeyModifiers::NONE),
            k(KeyCode::Char('1'), KeyModifiers::NONE),
            k(KeyCode::Char(';'), KeyModifiers::NONE),
        ]
    );
    assert_eq!(
        decode(b"\x1bO"),
        vec![
            k(KeyCode::Esc, KeyModifiers::NONE),
            k(KeyCode::Char('O'), KeyModifiers::SHIFT),
        ]
    );
}

#[test]
fn a_status_report_decodes_to_status_and_a_lookalike_inside_a_paste_is_text() {
    assert_eq!(decode(b"\x1b[0n"), vec![Token::Status]);
    assert_eq!(
        decode(b"\x1b[200~\x1b[0n\x1b[201~"),
        vec![Token::Event(Event::Paste("\x1b[0n".into()))]
    );
    // Other status-shaped replies are not this one.
    assert_eq!(decode(b"\x1b[3n\x1b[?0n"), vec![]);
}
