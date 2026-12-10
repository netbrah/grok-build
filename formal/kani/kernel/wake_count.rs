//! Pure kernel of ruling A (kp-wedge): the wake-abort recount of `num_messages`.
//!
//! No I/O, no serde, no clock: `restore_wake_fields` reads `updates.jsonl` under the sidecar
//! lock and hands the text here. A kani sidecar crate includes this file by path.

/// Non-empty lines of an `updates.jsonl` body. A blank or whitespace-only line is not a record.
///
/// Same result as `text.lines().filter(|line| !line.trim().is_empty()).count()`; written as one
/// pass over `chars()` because CBMC cannot unwind `lines()`/`trim()` (memchr, reverse char decode).
pub(super) fn count_nonempty_lines(text: &str) -> usize {
    let mut records = 0;
    let mut has_content = false;
    for c in text.chars() {
        if c == '\n' {
            records += has_content as usize;
            has_content = false;
        } else if !c.is_whitespace() {
            has_content = true;
        }
    }
    records + has_content as usize
}

/// `num_messages` after a wake abort: the record count when `updates.jsonl` was readable,
/// the prior summary value only when it was not.
pub(super) fn recount_num_messages(updates: Option<&str>, before: usize) -> usize {
    match updates {
        Some(text) => count_nonempty_lines(text),
        None => before,
    }
}
