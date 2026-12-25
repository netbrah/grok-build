//! Reconstructs a client-side terminal's log file from its `terminal/output` snapshots.
//! The truncation `read_file` path and the monitor file tail read that file.
//!
//! TODO: this is a fallback until clients push exact output via an `x.ai/terminal/output_delta` notification.

use std::path::PathBuf;
use xai_grok_tools::util::spill::{incomplete_preview, scrub_terminal, terminal_boundary};

/// A client may return a tail with the credential prefix already discarded.
/// Only trust an untruncated snapshot, and withhold its unfinished record.
pub(super) fn scrub_snapshot(current: &str, truncated: bool, finished: bool) -> String {
    if truncated {
        return incomplete_preview("", 128);
    }
    let bytes = current.as_bytes();
    let end = if finished {
        bytes.len()
    } else {
        terminal_boundary(bytes, true)
    };
    scrub_terminal(bytes.get(..end).unwrap_or_default())
}

pub(crate) struct OutputRecorder {
    path: PathBuf,
    last: String,
    /// Must span the whole client buffer, or a rolled buffer's overlap is missed and the snapshot is re-appended each poll.
    overlap_window: usize,
    incomplete: bool,
    pending: String,
    file: Option<tokio::fs::File>,
    overlap_s: Vec<u8>,
    overlap_pi: Vec<u32>,
}

impl OutputRecorder {
    pub(crate) fn new(path: PathBuf, output_byte_limit: usize) -> Self {
        Self {
            path,
            last: String::new(),
            overlap_window: output_byte_limit,
            incomplete: false,
            pending: String::new(),
            file: None,
            overlap_s: Vec::new(),
            overlap_pi: Vec::new(),
        }
    }

    pub(crate) fn mirrored(&self) -> String {
        scrub_snapshot(&self.last, self.incomplete, false)
    }

    pub(crate) async fn initialize(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if let Err(e) = tokio::fs::File::create(&self.path).await {
            tracing::debug!(path = %self.path.display(), error = %e, "output recorder: failed to create log file");
        }
    }

    /// Append what `current` adds beyond the previous snapshot, realigning on the largest overlap once the buffer rolls.
    /// On write error `last` is left unadvanced so the next poll retries, and the error is returned.
    pub(crate) async fn append(
        &mut self,
        current: &str,
        truncated: bool,
        finished: bool,
    ) -> std::io::Result<()> {
        // An empty snapshot must not clear the baseline, or the next cumulative one gets re-appended in full
        if truncated {
            self.incomplete = true;
        }
        if self.incomplete || (!finished && (current.is_empty() || current == self.last)) {
            return Ok(());
        }
        let current = if current.is_empty() {
            self.last.as_str()
        } else {
            current
        };
        let new_suffix = match current.strip_prefix(self.last.as_str()) {
            Some(suffix) => suffix,
            None => {
                let overlap = largest_overlap(
                    &self.last,
                    current,
                    self.overlap_window,
                    &mut self.overlap_s,
                    &mut self.overlap_pi,
                );
                if overlap == 0 && !self.last.is_empty() {
                    self.incomplete = true;
                    tracing::warn!(
                        path = %self.path.display(),
                        "output recorder: no overlap between consecutive output snapshots; discarding unverified tail"
                    );
                    return Ok(());
                }
                current.get(overlap..).unwrap_or("")
            }
        };
        let mut pending = self.pending.clone();
        pending.push_str(new_suffix);
        let end = if finished {
            pending.len()
        } else {
            terminal_boundary(pending.as_bytes(), false)
        };
        if end > 0 {
            let clean = scrub_terminal(pending.as_bytes().get(..end).unwrap_or_default());
            use tokio::io::AsyncWriteExt;
            if self.file.is_none() {
                self.file = Some(
                    tokio::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&self.path)
                        .await?,
                );
            }
            let write = {
                let file = self.file.as_mut().expect("handle opened above");
                match file.write_all(clean.as_bytes()).await {
                    Ok(()) => file.flush().await,
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = write {
                self.file = None;
                return Err(e);
            }
        }
        self.pending = pending.split_off(end);
        self.last = current.to_owned();
        Ok(())
    }
}

/// Largest suffix of `last` (within its last `window` bytes) that is a prefix of `current`, via a linear KMP over `current ++ tail`.
/// Best-effort: repetitive output can over-match and drop a segment.
fn largest_overlap(
    last: &str,
    current: &str,
    window: usize,
    s: &mut Vec<u8>,
    pi: &mut Vec<u32>,
) -> usize {
    let cur = current.as_bytes();
    let last_bytes = last.as_bytes();
    if cur.is_empty() || last_bytes.is_empty() {
        return 0;
    }
    let tail = last_bytes
        .len()
        .checked_sub(window)
        .and_then(|start| last_bytes.get(start..))
        .unwrap_or(last_bytes);

    s.clear();
    s.extend_from_slice(cur);
    s.extend_from_slice(tail);
    pi.clear();
    pi.resize(s.len(), 0);
    let mut k: u32 = 0;
    for i in 1..s.len() {
        let Some(&si) = s.get(i) else { break };
        while k > 0 && s.get(k as usize).is_some_and(|&sk| si != sk) {
            let Some(&prev) = k.checked_sub(1).and_then(|j| pi.get(j as usize)) else {
                k = 0;
                break;
            };
            k = prev;
        }
        if s.get(k as usize).is_some_and(|&sk| si == sk) {
            k += 1;
        }
        if let Some(slot) = pi.get_mut(i) {
            *slot = k;
        }
    }

    let cap = cur.len().min(tail.len());
    let mut overlap = s
        .len()
        .checked_sub(1)
        .and_then(|i| pi.get(i).copied())
        .unwrap_or(0) as usize;
    while overlap > cap {
        let Some(&prev) = overlap.checked_sub(1).and_then(|j| pi.get(j)) else {
            break;
        };
        overlap = prev as usize;
    }
    while overlap > 0 && !current.is_char_boundary(overlap) {
        overlap -= 1;
    }
    overlap
}

pub(crate) struct LogTail {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

pub(crate) async fn read_log_tail(path: &std::path::Path, limit: usize) -> Option<LogTail> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.seek(std::io::SeekFrom::End(0)).await.ok()?;
    let back = len.min(limit as u64);
    let truncated = back < len;
    file.seek(std::io::SeekFrom::End(-i64::try_from(back).ok()?))
        .await
        .ok()?;
    let mut buf = Vec::with_capacity(back as usize);
    file.take(back).read_to_end(&mut buf).await.ok()?;
    let head = buf
        .iter()
        .position(|&b| b & 0xC0 != 0x80)
        .unwrap_or(buf.len());
    let rest = buf.get(head..)?;
    let text = match std::str::from_utf8(rest) {
        Ok(s) => s,
        Err(e) => {
            let valid = rest.get(..e.valid_up_to())?;
            std::str::from_utf8(valid).expect("valid_up_to() yields a valid UTF-8 prefix")
        }
    };
    if text.is_empty() {
        return None;
    }
    Some(LogTail {
        text: text.to_owned(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ov(last: &str, current: &str, window: usize) -> usize {
        let mut s = Vec::new();
        let mut pi = Vec::new();
        largest_overlap(last, current, window, &mut s, &mut pi)
    }

    #[test]
    fn largest_overlap_finds_rolling_tail_alignment() {
        assert_eq!(ov("line1\nline2\n", "ne2\nline3\n", 8192), "ne2\n".len());
        assert_eq!(ov("aaaa", "bbbb", 8192), 0);
        assert_eq!(ov("abc", "abc", 8192), 3);
        assert_eq!(ov("xxabcdef", "abcdefyy", 3), 0);
        assert_eq!(ov("", "abc", 8192), 0);
        assert_eq!(ov("abc", "", 8192), 0);
        assert_eq!(ov("xé", "é!", 8192), "é".len());
        assert_eq!(ov("abababab", "ababXY", 8192), 4);
        assert_eq!(ov("xxabcxx", "abc", 8192), 0);
    }

    #[tokio::test]
    async fn recorder_appends_cumulative_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("task.log");
        let mut recorder = OutputRecorder::new(path.clone(), 1024 * 1024);
        recorder.initialize().await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

        recorder.append("line1\n", false, false).await.unwrap();
        recorder
            .append("line1\nline2\n", false, false)
            .await
            .unwrap();
        recorder
            .append("line1\nline2\n", false, false)
            .await
            .unwrap();
        recorder
            .append("line1\nline2\nline3\n", false, true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "line1\nline2\nline3\n"
        );
    }

    #[tokio::test]
    async fn recorder_retries_the_suffix_after_a_failed_write() {
        let dir = tempfile::tempdir().unwrap();

        let mut recorder = OutputRecorder::new(dir.path().to_path_buf(), 1024 * 1024);
        assert!(recorder.append("line1\n", false, true).await.is_err());
        assert_eq!(recorder.last, "");

        let path = dir.path().join("task.log");
        recorder.path = path.clone();
        recorder
            .append("line1\nline2\n", false, true)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "line1\nline2\n");
    }

    #[tokio::test]
    async fn recorder_reconstructs_stream_across_repeated_rolls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.log");
        let limit = 8usize;
        let mut recorder = OutputRecorder::new(path.clone(), limit);
        recorder.initialize().await;

        let full = "abcdefghijklmnopqrstuvwxyz";
        for end in 1..=full.len() {
            let start = end.saturating_sub(limit);
            let Some(chunk) = full.get(start..end) else {
                panic!("chunk {start}..{end} out of {full:?}");
            };
            recorder
                .append(chunk, false, end == full.len())
                .await
                .unwrap();
        }

        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    }

    #[test]
    fn spill_live_snapshot_withholds_unresolved_records() {
        assert_eq!(scrub_snapshot("first\nBearer qqq", false, false), "first\n");
        assert_eq!(scrub_snapshot("final", false, true), "final");
        assert!(!scrub_snapshot("unverified tail\n", true, true).contains("tail"));
    }

    #[tokio::test]
    async fn spill_recorder_never_commits_split_or_disconnected_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.log");
        let mut recorder = OutputRecorder::new(path.clone(), 8192);
        recorder.initialize().await;
        let first = format!("{}Bearer {}", "🦀\n".repeat(1000), "q".repeat(7));
        recorder.append(&first, false, false).await.unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("qq"));
        assert!(!recorder.mirrored().contains("qq"));
        let full = format!("{first}{}\n", "q".repeat(50));
        recorder.append(&full, false, true).await.unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            log,
            format!("{}Bearer [REDACTED_SECRET]\n", "🦀\n".repeat(1000))
        );
        recorder.append("unknown tail\n", true, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), log);
        assert!(recorder.mirrored().contains("capture incomplete"));
    }

    #[tokio::test]
    async fn recorder_ignores_empty_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.log");
        let mut recorder = OutputRecorder::new(path.clone(), 1024 * 1024);
        recorder.initialize().await;

        recorder
            .append("line1\nline2\n", false, false)
            .await
            .unwrap();
        recorder.append("", false, false).await.unwrap();
        recorder
            .append("line1\nline2\nline3\n", false, true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "line1\nline2\nline3\n"
        );
    }

    #[tokio::test]
    async fn read_log_tail_drops_leading_partial_char() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lead.log");
        // "€ab" is [E2 82 AC 61 62]; a 3-byte limit cuts inside the euro sign.
        tokio::fs::write(&path, "€ab").await.unwrap();
        let tail = read_log_tail(&path, 3).await.unwrap();
        assert_eq!(tail.text, "ab");
        assert!(tail.truncated);
    }

    #[tokio::test]
    async fn read_log_tail_drops_trailing_partial_char() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trail.log");
        // File ends mid-character: "ab" then the first two bytes of the euro sign.
        tokio::fs::write(&path, [b'a', b'b', 0xE2, 0x82])
            .await
            .unwrap();
        let tail = read_log_tail(&path, 1024).await.unwrap();
        assert_eq!(tail.text, "ab");
        assert!(!tail.truncated);
    }
}
