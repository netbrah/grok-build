// The decoding below follows crossterm 0.28.1's unix input parser (src/event/sys/unix/parse.rs), whose license is:
//
// MIT License
//
// Copyright (c) 2019 Timon
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Input bytes the exit fence reads straight from the tty, turned into the events crossterm would have produced.
//!
//! The fence parks crossterm's reader and reads the tty itself, because crossterm hides cursor-position replies from
//! its event stream. Every byte it reads before its own reply was typed by the user and must still be handled, so this
//! decodes the subset of crossterm's unix parser (crossterm 0.28 `event/sys/unix/parse.rs`) that a terminal sends while a
//! person types: UTF-8 text, C0 controls, Alt+key, SS3 and CSI cursor/function keys (with xterm modifiers), CSI-u
//! (kitty) keys with event types and kitty keypad keys, SGR mouse, focus and bracketed paste. Cursor-position replies
//! come out as [`Token::Cursor`] and status reports as [`Token::Status`]. A complete sequence outside that subset is
//! dropped; one left unfinished comes back as Esc and its characters, as crossterm reads a lone ESC.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};

/// A CSI sequence longer than this is not one a terminal sends for a key; it is dropped.
const MAX_SEQUENCE: usize = 64;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// What one complete input sequence decoded to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    /// A cursor-position report, as crossterm reports it: (column, row), 0-based.
    Cursor((u16, u16)),
    /// A device status report, `CSI 0 n`: the reply to `CSI 5 n`.
    Status,
    Event(Event),
}

/// Feed bytes one at a time; a token comes out each time a sequence completes.
#[derive(Debug, Default)]
pub(crate) struct InputParser {
    pending: Vec<u8>,
    /// Inside a bracketed paste: the text so far.
    paste: Option<Vec<u8>>,
}

enum Step {
    /// Need more bytes.
    More,
    /// The first `n` bytes form one sequence, decoded to `Some` token or dropped.
    Done(usize, Option<Token>),
    /// The first `n` bytes open a bracketed paste.
    PasteStart(usize),
}

impl InputParser {
    pub(crate) fn push(&mut self, byte: u8) -> Vec<Token> {
        let mut out = Vec::new();
        if let Some(paste) = self.paste.as_mut() {
            paste.push(byte);
            if paste.ends_with(PASTE_END) {
                let mut text = self.paste.take().unwrap_or_default();
                text.truncate(text.len() - PASTE_END.len());
                out.push(Token::Event(Event::Paste(
                    String::from_utf8_lossy(&text).into_owned(),
                )));
            }
            return out;
        }
        self.pending.push(byte);
        loop {
            match step(&self.pending) {
                Step::More => break,
                Step::Done(n, token) => {
                    self.pending.drain(..n);
                    out.extend(token);
                }
                Step::PasteStart(n) => {
                    // Paste text never starts a sequence; feed the rest through the paste path.
                    let rest: Vec<u8> = self.pending.drain(..).skip(n).collect();
                    self.paste = Some(Vec::new());
                    for byte in rest {
                        out.extend(self.push(byte));
                    }
                    break;
                }
            }
            if self.pending.is_empty() {
                break;
            }
        }
        out
    }

    /// Nothing is half-read: no partial sequence and no open paste.
    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.paste.is_none()
    }

    /// Inside a bracketed paste whose end marker has not come yet.
    pub(crate) fn in_paste(&self) -> bool {
        self.paste.is_some()
    }

    /// No more bytes are coming: an unfinished paste is still pasted, and a sequence left unfinished is the Esc key
    /// followed by its other bytes as typed characters (crossterm reads an ESC with nothing after it as Esc). An
    /// unfinished UTF-8 character is dropped.
    pub(crate) fn finish(&mut self) -> Vec<Token> {
        let mut out = Vec::new();
        if let Some(text) = self.paste.take() {
            out.push(Token::Event(Event::Paste(
                String::from_utf8_lossy(&text).into_owned(),
            )));
        }
        let pending = std::mem::take(&mut self.pending);
        if let Some((&0x1b, rest)) = pending.split_first() {
            out.push(key(KeyCode::Esc, KeyModifiers::NONE));
            let mut tail = InputParser::default();
            for &byte in rest {
                out.extend(tail.push(byte));
            }
            out.extend(tail.finish());
        }
        out
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Token {
    Token::Event(Event::Key(KeyEvent::new(code, modifiers)))
}

fn step(buf: &[u8]) -> Step {
    let Some(&first) = buf.first() else {
        return Step::More;
    };
    match first {
        0x1b => escape(buf),
        _ => match single(buf) {
            Some((n, token)) => Step::Done(n, token),
            None => Step::More,
        },
    }
}

/// One byte that is not ESC, or a UTF-8 character. `None`: an unfinished UTF-8 character.
fn single(buf: &[u8]) -> Option<(usize, Option<Token>)> {
    let token = match *buf.first()? {
        b'\r' => key(KeyCode::Enter, KeyModifiers::NONE),
        b'\t' => key(KeyCode::Tab, KeyModifiers::NONE),
        0x7f => key(KeyCode::Backspace, KeyModifiers::NONE),
        // Raw mode: \n is Ctrl+J, as crossterm reads it.
        c @ 0x01..=0x1a => key(
            KeyCode::Char((c - 0x01 + b'a') as char),
            KeyModifiers::CONTROL,
        ),
        c @ 0x1c..=0x1f => key(
            KeyCode::Char((c - 0x1c + b'4') as char),
            KeyModifiers::CONTROL,
        ),
        0x00 => key(KeyCode::Char(' '), KeyModifiers::CONTROL),
        lead => {
            let len = match lead {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Some((1, None)),
            };
            let bytes = buf.get(..len)?;
            let Some(c) = std::str::from_utf8(bytes)
                .ok()
                .and_then(|s| s.chars().next())
            else {
                return Some((1, None));
            };
            let modifiers = if c.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            return Some((len, Some(key(KeyCode::Char(c), modifiers))));
        }
    };
    Some((1, Some(token)))
}

fn escape(buf: &[u8]) -> Step {
    let Some(&second) = buf.get(1) else {
        return Step::More;
    };
    match second {
        b'[' => csi(buf),
        b'O' => match buf.get(2) {
            None => Step::More,
            Some(&final_byte) => Step::Done(3, ss3(final_byte)),
        },
        // ESC ESC: the first is the Esc key.
        0x1b => Step::Done(1, Some(key(KeyCode::Esc, KeyModifiers::NONE))),
        _ => match single(buf.get(1..).unwrap_or_default()) {
            None => Step::More,
            Some((n, token)) => Step::Done(
                n + 1,
                token.map(|token| match token {
                    Token::Event(Event::Key(mut k)) => {
                        k.modifiers |= KeyModifiers::ALT;
                        Token::Event(Event::Key(k))
                    }
                    other => other,
                }),
            ),
        },
    }
}

fn ss3(final_byte: u8) -> Option<Token> {
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        f @ b'P'..=b'S' => KeyCode::F(1 + f - b'P'),
        _ => return None,
    };
    Some(key(code, KeyModifiers::NONE))
}

fn csi(buf: &[u8]) -> Step {
    // ESC [ then parameter bytes 0x30-0x3F, intermediates 0x20-0x2F, one final byte 0x40-0x7E.
    let Some(end) = buf
        .get(2..)
        .unwrap_or_default()
        .iter()
        .position(|b| (0x40..=0x7e).contains(b))
    else {
        if buf.len() > MAX_SEQUENCE {
            return Step::Done(buf.len(), None);
        }
        return Step::More;
    };
    let len = 2 + end + 1;
    let seq = buf.get(..len).unwrap_or_default();
    if seq == PASTE_START {
        return Step::PasteStart(len);
    }
    Step::Done(len, csi_token(seq))
}

/// `modifiers[:kind]` as xterm and kitty encode them (1 + bitmask).
fn modifiers_and_kind(field: Option<&str>) -> (KeyModifiers, KeyEventKind) {
    let mut parts = field.unwrap_or("1").split(':');
    let mask = parts
        .next()
        .and_then(|m| m.parse::<u8>().ok())
        .unwrap_or(1)
        .saturating_sub(1);
    let mut modifiers = KeyModifiers::NONE;
    for (bit, modifier) in [
        (1, KeyModifiers::SHIFT),
        (2, KeyModifiers::ALT),
        (4, KeyModifiers::CONTROL),
        (8, KeyModifiers::SUPER),
        (16, KeyModifiers::HYPER),
        (32, KeyModifiers::META),
    ] {
        if mask & bit != 0 {
            modifiers |= modifier;
        }
    }
    let kind = match parts.next().and_then(|k| k.parse::<u8>().ok()) {
        Some(2) => KeyEventKind::Repeat,
        Some(3) => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    };
    (modifiers, kind)
}

fn key_with(code: KeyCode, modifiers_and_kind: (KeyModifiers, KeyEventKind)) -> Token {
    key_in_state(code, modifiers_and_kind, KeyEventState::NONE)
}

fn key_in_state(
    code: KeyCode,
    (modifiers, kind): (KeyModifiers, KeyEventKind),
    state: KeyEventState,
) -> Token {
    Token::Event(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

/// Caps Lock and Num Lock from the modifier field, as crossterm 0.28.1 reads them for CSI u and CSI ~ keys
/// (`parse_modifiers_to_state`).
fn lock_state(field: Option<&str>) -> KeyEventState {
    let mask = field
        .and_then(|f| f.split(':').next())
        .and_then(|m| m.parse::<u8>().ok())
        .unwrap_or(1)
        .saturating_sub(1);
    let mut state = KeyEventState::NONE;
    if mask & 64 != 0 {
        state |= KeyEventState::CAPS_LOCK;
    }
    if mask & 128 != 0 {
        state |= KeyEventState::NUM_LOCK;
    }
    state
}

/// Kitty's keypad keys, as crossterm 0.28.1 maps them (`translate_functional_key_code`, state `KEYPAD`).
fn kitty_keypad(codepoint: u32) -> Option<KeyCode> {
    let code = match codepoint {
        57399..=57408 => KeyCode::Char(char::from_digit(codepoint - 57399, 10)?),
        57409 => KeyCode::Char('.'),
        57410 => KeyCode::Char('/'),
        57411 => KeyCode::Char('*'),
        57412 => KeyCode::Char('-'),
        57413 => KeyCode::Char('+'),
        57414 => KeyCode::Enter,
        57415 => KeyCode::Char('='),
        57416 => KeyCode::Char(','),
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        57427 => KeyCode::KeypadBegin,
        _ => return None,
    };
    Some(code)
}

fn csi_token(seq: &[u8]) -> Option<Token> {
    let final_byte = *seq.last()?;
    let body = std::str::from_utf8(seq.get(2..seq.len().saturating_sub(1))?).ok()?;
    if let Some(sgr) = body.strip_prefix('<') {
        return sgr_mouse(sgr, final_byte);
    }
    if body.starts_with(['?', '>', '=']) {
        return None;
    }
    let mut fields = body.split(';');
    let first = fields.next().unwrap_or("");
    let second = fields.next();
    match final_byte {
        b'R' => {
            let row = first.parse::<u16>().ok()?.checked_sub(1)?;
            let col = second?.parse::<u16>().ok()?.checked_sub(1)?;
            Some(Token::Cursor((col, row)))
        }
        b'n' if body == "0" => Some(Token::Status),
        b'I' if body.is_empty() => Some(Token::Event(Event::FocusGained)),
        b'O' if body.is_empty() => Some(Token::Event(Event::FocusLost)),
        b'Z' => Some(Token::Event(Event::Key(KeyEvent::new_with_kind(
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
            KeyEventKind::Press,
        )))),
        b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'P' | b'Q' | b'S' => {
            let code = match final_byte {
                b'A' => KeyCode::Up,
                b'B' => KeyCode::Down,
                b'C' => KeyCode::Right,
                b'D' => KeyCode::Left,
                b'H' => KeyCode::Home,
                b'F' => KeyCode::End,
                b'P' => KeyCode::F(1),
                b'Q' => KeyCode::F(2),
                _ => KeyCode::F(4),
            };
            Some(key_with(code, modifiers_and_kind(second)))
        }
        b'~' => {
            let code = match first.parse::<u8>().ok()? {
                1 | 7 => KeyCode::Home,
                2 => KeyCode::Insert,
                3 => KeyCode::Delete,
                4 | 8 => KeyCode::End,
                5 => KeyCode::PageUp,
                6 => KeyCode::PageDown,
                n @ 11..=15 => KeyCode::F(n - 10),
                n @ 17..=21 => KeyCode::F(n - 11),
                n @ 23..=26 => KeyCode::F(n - 12),
                n @ 28..=29 => KeyCode::F(n - 15),
                n @ 31..=34 => KeyCode::F(n - 17),
                _ => return None,
            };
            Some(key_in_state(
                code,
                modifiers_and_kind(second),
                lock_state(second),
            ))
        }
        b'u' => {
            let codepoint = first.split(':').next()?.parse::<u32>().ok()?;
            if let Some(code) = kitty_keypad(codepoint) {
                return Some(key_in_state(
                    code,
                    modifiers_and_kind(second),
                    lock_state(second) | KeyEventState::KEYPAD,
                ));
            }
            let code = match codepoint {
                9 => KeyCode::Tab,
                13 => KeyCode::Enter,
                27 => KeyCode::Esc,
                127 => KeyCode::Backspace,
                // Kitty's other functional keys (F13 and up, media, lone modifiers) live in the private-use area and
                // are not decoded.
                0xe000..=0xf8ff => return None,
                c => KeyCode::Char(char::from_u32(c)?),
            };
            Some(key_in_state(
                code,
                modifiers_and_kind(second),
                lock_state(second),
            ))
        }
        _ => None,
    }
}

/// `ESC [ < b ; x ; y M|m`: only that it is a mouse report matters here (the fence drops mouse reports).
fn sgr_mouse(body: &str, final_byte: u8) -> Option<Token> {
    let mut fields = body.split(';');
    let button = fields.next()?.parse::<u16>().ok()?;
    let column = fields.next()?.parse::<u16>().ok()?.checked_sub(1)?;
    let row = fields.next()?.parse::<u16>().ok()?.checked_sub(1)?;
    let kind = match (button & 0b0100_0011, button & 0b0010_0000 != 0, final_byte) {
        (64, _, _) => MouseEventKind::ScrollUp,
        (65, _, _) => MouseEventKind::ScrollDown,
        (_, true, _) => MouseEventKind::Moved,
        (b, false, b'M') => MouseEventKind::Down(mouse_button(b)),
        (b, false, _) => MouseEventKind::Up(mouse_button(b)),
    };
    Some(Token::Event(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })))
}

fn mouse_button(bits: u16) -> MouseButton {
    match bits & 0b11 {
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => MouseButton::Left,
    }
}

#[cfg(test)]
#[path = "copy_mode_input_tests.rs"]
mod tests;
