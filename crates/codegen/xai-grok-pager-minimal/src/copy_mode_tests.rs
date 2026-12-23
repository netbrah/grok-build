//! Unit tests for [`super`], copy mode's read-only transcript print.

use super::*;
use ratatui::style::Color;
use xai_grok_pager::scrollback::block::RenderBlock;
use xai_grok_pager::scrollback::entry::ScrollbackEntry;

fn plain(row: &SemanticRow) -> String {
    let mut out = String::new();
    let mut chars = row.0.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn rows_for(sb: &ScrollbackState, banner: &str) -> Vec<SemanticRow> {
    let theme = Theme::current();
    copy_transcript_rows(
        sb,
        &AppearanceConfig::default(),
        &theme,
        Path::new("/test/session"),
        80,
        banner,
    )
}

#[test]
fn prints_every_entry_between_a_separator_and_the_banner_without_clearing() {
    let mut sb = ScrollbackState::new();
    sb.push(ScrollbackEntry::new(RenderBlock::stub(
        "alpha finished",
        Color::Blue,
    )));
    // Still streaming: never committed, so the minimal reprint would skip it. Copy mode prints it.
    sb.push(ScrollbackEntry::running(RenderBlock::stub(
        "beta streaming",
        Color::Blue,
    )));
    let rows = rows_for(&sb, "BANNER LINE");
    let text: Vec<String> = rows.iter().map(plain).collect();
    assert!(text.len() >= 4, "{text:?}");
    assert!(
        text.first().is_some_and(|r| r.starts_with('\u{2500}')),
        "separator first: {text:?}"
    );
    assert_eq!(text.last().map(String::as_str), Some("BANNER LINE"));
    let joined = text.join("\n");
    assert!(joined.contains("alpha finished"), "{joined}");
    assert!(joined.contains("beta streaming"), "{joined}");
    assert!(
        rows.iter()
            .all(|r| !r.0.contains("\x1b[3J") && !r.0.contains("\x1b[2J")),
        "copy mode never clears the screen or scrollback"
    );
}

#[test]
fn caps_at_the_reprint_budget_with_an_earlier_blocks_line() {
    let mut sb = ScrollbackState::new();
    let total = 4500;
    for i in 0..total {
        sb.push(ScrollbackEntry::new(RenderBlock::stub(
            format!("line {i}"),
            Color::Blue,
        )));
    }
    let rows = rows_for(&sb, "B");
    let text: Vec<String> = rows.iter().map(plain).collect();
    // separator + note + budgeted blocks + banner
    assert!(
        rows.len() <= usize::from(crate::reprint::REPRINT_MAX_ROWS) + 3,
        "{} rows",
        rows.len()
    );
    let note = text.get(1).cloned().unwrap_or_default();
    assert!(
        note.starts_with('\u{2026}') && note.ends_with(" earlier blocks \u{00b7} /transcript"),
        "second row is the earlier-blocks note: {note:?}"
    );
    let skipped: usize = note
        .trim_start_matches('\u{2026}')
        .trim()
        .trim_end_matches(" earlier blocks \u{00b7} /transcript")
        .parse()
        .expect("count");
    assert!(skipped > 0 && skipped < total, "{skipped}");
    let joined = text.join("\n");
    assert!(
        joined.contains(&format!("line {}", total - 1)),
        "newest block kept"
    );
    assert!(!joined.contains("line 0\n"), "oldest block dropped");
}

#[test]
fn leaves_the_live_entries_render_state_untouched() {
    let mut sb = ScrollbackState::new();
    sb.push(ScrollbackEntry::new(RenderBlock::stub(
        "gamma",
        Color::Blue,
    )));
    let before = sb.get(0).map(|e| e.display_mode());
    let _ = rows_for(&sb, "B");
    assert_eq!(sb.get(0).map(|e| e.display_mode()), before);
    assert!(!xai_grok_pager::minimal_api::is_committed(
        &sb,
        sb.get(0).expect("entry")
    ));
}
