//! Copy mode's transcript print: the active agent's whole history, read-only, into native scrollback.
//!
//! Unlike [`crate::reprint`] this never clears (no `Clear(Purge)`, so the user's own scrollback survives) and
//! never filters on the commit frontier: from fullscreen nothing is committed. Entries are cloned before rendering so
//! minimal's appearance never lands in the fullscreen render cache. A repeated entry prints a fresh copy under a
//! separator rule; duplicates are accepted.

use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;

use xai_grok_pager::app::PagerTerminal;
use xai_grok_pager::app::app_view::{ActiveView, AppView};
use xai_grok_pager::appearance::AppearanceConfig;
use xai_grok_pager::scrollback::state::ScrollbackState;
use xai_grok_pager::theme::Theme;

use crate::commit::{
    COMMITTED_TICK, MINIMAL_BLOCK_GAP, committed_appearance, committed_rows,
    minimal_commit_display_mode, minimal_renderer,
};
use crate::full_view::SemanticRow;
use crate::reprint::REPRINT_MAX_ROWS;

/// Print the separator, the newest blocks within [`crate::reprint::REPRINT_MAX_ROWS`], and `banner`.
pub fn print_copy_transcript(
    app: &AppView,
    terminal: &mut PagerTerminal,
    banner: &str,
) -> std::io::Result<()> {
    let width = terminal.viewport_area().width.max(1);
    let theme = Theme::current();
    let empty = ScrollbackState::new();
    let (sb, cwd) = match &app.active_view {
        ActiveView::Agent(id) => match app.agents.get(id) {
            Some(agent) => (&agent.scrollback, agent.session.cwd.as_path()),
            None => (&empty, Path::new(".")),
        },
        _ => (&empty, Path::new(".")),
    };
    let rows = copy_transcript_rows(sb, &app.appearance, &theme, cwd, width, banner);
    for chunk in rows.chunks(usize::from(u16::MAX)) {
        terminal.insert_before_rows(chunk)?;
    }
    Ok(())
}

/// The rows [`print_copy_transcript`] inserts, oldest first.
pub(crate) fn copy_transcript_rows(
    sb: &ScrollbackState,
    base: &AppearanceConfig,
    theme: &Theme,
    cwd: &Path,
    width: u16,
    banner: &str,
) -> Vec<SemanticRow> {
    let appearance = committed_appearance(base);
    let max_rows = appearance.minimal_max_commit_rows;
    let footer_style = theme.dim();
    let gap = usize::from(MINIMAL_BLOCK_GAP);

    // Newest first within the budget; clones keep minimal's appearance out of the live entries' render caches.
    let mut picked: Vec<Vec<SemanticRow>> = Vec::new();
    let mut budget = usize::from(REPRINT_MAX_ROWS);
    let mut first = sb.len();
    for i in (0..sb.len()).rev() {
        let Some(entry) = sb.get(i) else { continue };
        let mut entry = entry.clone();
        entry.invalidate_cache();
        let cap = if entry.display_mode() == minimal_commit_display_mode(&entry.block, &appearance)
        {
            max_rows
        } else {
            0
        };
        let renderer = minimal_renderer(&entry, theme, appearance.clone(), cwd, COMMITTED_TICK);
        let rows = committed_rows(&renderer, width, cap, footer_style);
        if rows.is_empty() {
            first = i;
            continue;
        }
        let cost = rows.len() + gap;
        if cost > budget {
            break;
        }
        budget -= cost;
        first = i;
        picked.push(rows);
    }

    let mut out = vec![text_row(
        &"\u{2500}".repeat(usize::from(width)),
        footer_style,
        width,
    )];
    if first > 0 {
        out.push(text_row(
            &format!("\u{2026} {first} earlier blocks \u{00b7} /transcript"),
            footer_style,
            width,
        ));
    }
    for rows in picked.into_iter().rev() {
        out.extend(rows);
        out.extend(std::iter::repeat_with(SemanticRow::default).take(gap));
    }
    out.push(text_row(banner, Style::default(), width));
    out
}

/// One styled text row (or a rule), as a semantic row.
fn text_row(text: &str, style: Style, width: u16) -> SemanticRow {
    let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
    buf.set_span(0, 0, &Span::styled(text.to_owned(), style), width);
    crate::full_view::buffer_to_semantic_rows(&buf, &[false])
        .into_iter()
        .next()
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "copy_mode_tests.rs"]
mod tests;
