//! Pure (I/O-free) patch application logic.
//!
//! Ported from `codex-rs/apply-patch/src/lib.rs`, but refactored so that
//! **no function in this module touches the filesystem**. Every function
//! accepts `&str` content directly, making the logic trivially testable.

use std::path::Path;

use super::errors::ApplyPatchError;
use super::parser::UpdateFileChunk;
use super::seek_sequence::seek_sequence;

/// Given the original file content as a `&str` and the list of update chunks, compute and return
/// the new file contents as a `String`. This is the main entry point for the apply logic. It does
/// NOT read from or write to the filesystem.
pub fn derive_new_contents(
    original_content: &str,
    path: &Path,
    chunks: &[UpdateFileChunk],
) -> Result<String, ApplyPatchError> {
    let crlf = original_content.contains("\r\n")
        && original_content.matches('\n').count() == original_content.matches("\r\n").count();
    let separator = if crlf { "\r\n" } else { "\n" };
    let original_lines: Vec<String> = original_content
        .split_terminator(separator)
        .map(String::from)
        .collect();
    let replacements = compute_replacements(&original_lines, path, chunks)?;
    let new_lines = apply_replacements(original_lines, &replacements);
    let mut contents = new_lines.join(separator);
    if !new_lines.is_empty() && (original_content.is_empty() || original_content.ends_with('\n')) {
        contents.push_str(separator);
    }
    Ok(contents)
}

/// Compute a list of replacements needed to transform `original_lines` into the
/// new lines, given the patch `chunks`. Each replacement is returned as
/// `(start_index, old_len, new_lines)`.
pub fn compute_replacements(
    original_lines: &[String],
    path: &Path,
    chunks: &[UpdateFileChunk],
) -> Result<Vec<(usize, usize, Vec<String>)>, ApplyPatchError> {
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut line_index: usize = 0;

    for chunk in chunks {
        // If a chunk has a `change_context`, use seek_sequence to find it,
        // then adjust our `line_index` to continue from there.
        for ctx_line in &chunk.contexts {
            if let Some(idx) = seek_sequence(
                original_lines,
                std::slice::from_ref(ctx_line),
                line_index,
                false,
            ) {
                line_index = idx + 1;
            } else {
                return Err(ApplyPatchError::ComputeReplacements(format!(
                    "Failed to find context '{}' in {}",
                    ctx_line,
                    path.display()
                )));
            }
        }

        if chunk.old_lines.is_empty() {
            let position = if chunk.contexts.is_empty() || chunk.is_end_of_file {
                original_lines.len()
            } else {
                line_index
            };
            replacements.push((position, 0, chunk.new_lines.clone()));
            continue;
        }
        let pattern = &chunk.old_lines;
        if let Some(start_idx) =
            seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file)
                .filter(|&idx| idx >= line_index)
        {
            let mut new_lines = chunk.new_lines.clone();
            for &(old, new) in &chunk.unchanged {
                let (Some(dst), Some(src)) = (
                    new_lines.get_mut(new),
                    original_lines.get(start_idx.saturating_add(old)),
                ) else {
                    return Err(ApplyPatchError::ComputeReplacements(
                        "Invalid context range".into(),
                    ));
                };
                dst.clone_from(src);
            }
            replacements.push((start_idx, pattern.len(), new_lines));
            line_index = start_idx + pattern.len();
        } else {
            return Err(ApplyPatchError::ComputeReplacements(format!(
                "Failed to find expected lines in {}:\n{}",
                path.display(),
                chunk.old_lines.join("\n"),
            )));
        }
    }

    replacements.sort_by_key(|(lhs_idx, _, _)| *lhs_idx);

    Ok(replacements)
}

/// Apply the `(start_index, old_len, new_lines)` replacements to `original_lines`, returning the
/// modified file contents as a vector of lines. Replacements are applied in **reverse order** so
/// that earlier replacements don't shift the positions of later ones.
pub fn apply_replacements(
    mut lines: Vec<String>,
    replacements: &[(usize, usize, Vec<String>)],
) -> Vec<String> {
    for (start_idx, old_len, new_segment) in replacements.iter().rev() {
        let start_idx = *start_idx;
        let old_len = *old_len;

        lines.splice(start_idx..start_idx + old_len, new_segment.iter().cloned());
    }

    lines
}

// ─── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::implementations::codex::apply_patch::parser::{Hunk, parse_patch};

    /// Helper to construct a patch string with the given body.
    fn wrap_patch(body: &str) -> String {
        format!("*** Begin Patch\n{body}\n*** End Patch")
    }

    #[test]
    fn test_update_file_modifies_content() {
        let original = "foo\nbar\n";
        let path = PathBuf::from("update.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n@@\n foo\n-bar\n+baz",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let result = derive_new_contents(original, &path, chunks).unwrap();
        assert_eq!(result, "foo\nbaz\n");
    }

    #[test]
    fn test_multiple_chunks_in_single_file() {
        let original = "foo\nbar\nbaz\nqux\n";
        let path = PathBuf::from("multi.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n@@\n foo\n-bar\n+BAR\n@@\n baz\n-qux\n+QUX",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let result = derive_new_contents(original, &path, chunks).unwrap();
        assert_eq!(result, "foo\nBAR\nbaz\nQUX\n");
    }

    #[test]
    fn test_interleaved_changes() {
        let original = "a\nb\nc\nd\ne\nf\n";
        let path = PathBuf::from("interleaved.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n\
             @@\n a\n-b\n+B\n\
             @@\n c\n d\n-e\n+E\n\
             @@\n f\n+g\n*** End of File",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let result = derive_new_contents(original, &path, chunks).unwrap();
        assert_eq!(result, "a\nB\nc\nd\nE\nf\ng\n");
    }

    #[test]
    fn test_unicode_dash_matching() {
        // Original line contains EN DASH (\u{2013}) and NON-BREAKING HYPHEN (\u{2011}).
        let original = "import asyncio  # local import \u{2013} avoids top\u{2011}level dep\n";
        let path = PathBuf::from("unicode.py");
        // Patch uses plain ASCII dash / hyphen.
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n\
             @@\n\
             -import asyncio  # local import - avoids top-level dep\n\
             +import asyncio  # HELLO",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let result = derive_new_contents(original, &path, chunks).unwrap();
        assert_eq!(result, "import asyncio  # HELLO\n");
    }

    #[test]
    fn test_pure_addition_then_removal() {
        let original = "line1\nline2\nline3\n";
        let path = PathBuf::from("panic.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n\
             @@\n+after-context\n+second-line\n\
             @@\n line1\n-line2\n-line3\n+line2-replacement",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let result = derive_new_contents(original, &path, chunks).unwrap();
        assert_eq!(
            result,
            "line1\nline2-replacement\nafter-context\nsecond-line\n"
        );
    }

    #[test]
    fn test_context_not_found_returns_error() {
        let original = "foo\nbar\n";
        let path = PathBuf::from("missing.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n@@ nonexistent_context\n-bar\n+baz",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let err = derive_new_contents(original, &path, chunks).unwrap_err();
        match err {
            ApplyPatchError::ComputeReplacements(msg) => {
                assert!(msg.contains("Failed to find context"));
            }
            other => panic!("expected ComputeReplacements, got: {other:?}"),
        }
    }

    #[test]
    fn test_old_lines_not_found_returns_error() {
        let original = "foo\nbar\n";
        let path = PathBuf::from("mismatch.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n@@\n-nonexistent\n+replacement",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let err = derive_new_contents(original, &path, chunks).unwrap_err();
        match err {
            ApplyPatchError::ComputeReplacements(msg) => {
                assert!(msg.contains("Failed to find expected lines"));
            }
            other => panic!("expected ComputeReplacements, got: {other:?}"),
        }
    }

    #[test]
    fn test_end_of_file_marker_handling() {
        let original = "foo\nbar\nbaz\n";
        let path = PathBuf::from("eof.txt");
        let patch = wrap_patch(&format!(
            "*** Update File: {}\n@@\n+quux\n*** End of File",
            path.display()
        ));
        let parsed = parse_patch(&patch).unwrap();
        let chunks = match parsed.hunks.first() {
            Some(Hunk::UpdateFile { chunks, .. }) => chunks,
            _ => panic!("expected UpdateFile"),
        };
        let result = derive_new_contents(original, &path, chunks).unwrap();
        assert_eq!(result, "foo\nbar\nbaz\nquux\n");
    }

    #[test]
    fn patch_preserves_line_endings_context_bytes_and_blank_lines() {
        let parsed =
            parse_patch(&wrap_patch("*** Update File: a\n@@\n keep\n-old\n+new ")).unwrap();
        let Some(Hunk::UpdateFile { chunks, path, .. }) = parsed.hunks.first() else {
            panic!()
        };
        for (before, after) in [
            ("  keep  \nold", "  keep  \nnew "),
            ("keep\nold\n", "keep\nnew \n"),
            ("keep\nold\n\n", "keep\nnew \n\n"),
            ("keep\r\nold\r\n", "keep\r\nnew \r\n"),
        ] {
            assert_eq!(derive_new_contents(before, path, chunks).unwrap(), after);
        }
    }

    #[test]
    fn patch_eof_must_not_overlap_an_earlier_replacement() {
        let parsed = parse_patch(&wrap_patch(
            "*** Update File: a\n@@\n-end\n+new\n@@\n-end\n+another\n*** End of File",
        ))
        .unwrap();
        let Some(Hunk::UpdateFile { chunks, path, .. }) = parsed.hunks.first() else {
            panic!()
        };
        assert!(derive_new_contents("end\n", path, chunks).is_err());
    }
}
