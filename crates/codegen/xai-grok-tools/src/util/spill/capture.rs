//! Each pipe owns its undecoded suffix. Only scrubbed data reaches a log,
//! progress notification, rolling buffer or the final immutable payload.

use crate::util::spill::{SpillContext, incomplete_preview, scrub_terminal, terminal_boundary};
use xai_grok_secrets::SECRET_SCRUB_SEAM_OVERLAP_BYTES;

/// The Vec-based store needs a bounded allocation. Leave room above the
/// transient log's 64 MiB retention cap and fail visibly on incomplete input.
const MAX_CAPTURE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Default)]
pub struct Pipes {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub incomplete: bool,
}

struct TerminalText<'a>(&'a mut Vec<u8>);

impl vte::Perform for TerminalText<'_> {
    fn print(&mut self, ch: char) {
        self.0
            .extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\n' | b'\r' | b'\t') {
            self.0.push(byte);
        }
    }
}

#[derive(Default)]
pub struct Capture {
    pending: Pipes,
    parsers: [vte::Parser; 2],
    // Monitors may emit complete scrubbed events immediately while their
    // original records remain pending in the overlap for the durable output.
    visible: [usize; 2],
    discard: bool,
    clean: String,
    pub(crate) spill: Option<SpillContext>,
    pub preview: Option<String>,
    pub incomplete: bool,
}

impl Capture {
    pub fn new(spill: Option<SpillContext>) -> Self {
        Self {
            spill,
            ..Self::default()
        }
    }

    pub(crate) fn detach(&mut self) {
        self.spill = self.spill.as_ref().map(SpillContext::detached);
    }

    pub fn push(&mut self, pipes: Pipes, finish: bool, monitor: bool) -> String {
        self.incomplete |= pipes.incomplete;
        if self.discard {
            return String::new();
        }
        let mut out = String::new();
        for (((pending, next), visible), parser) in [
            (&mut self.pending.stdout, pipes.stdout),
            (&mut self.pending.stderr, pipes.stderr),
        ]
        .into_iter()
        .zip(&mut self.visible)
        .zip(&mut self.parsers)
        {
            if next.is_empty() && !finish {
                continue;
            }
            // A command can print an arbitrarily long unfinished record. Never
            // start sampling later in the record after losing its prefix.
            if pending.len().saturating_add(next.len()) > MAX_CAPTURE_BYTES
                || (!pending.is_empty() && pending.try_reserve(next.len()).is_err())
            {
                self.incomplete = true;
                self.discard = true;
                self.clean = String::new();
                return out;
            }
            let previous = pending.len();
            // Keep split control sequences and UTF-8 local to each pipe.
            parser.advance(&mut TerminalText(pending), &next);
            let from = previous.saturating_sub(SECRET_SCRUB_SEAM_OVERLAP_BYTES);
            let through = pending
                .len()
                .saturating_sub(SECRET_SCRUB_SEAM_OVERLAP_BYTES);
            let end = if finish && !self.incomplete {
                pending.len()
            } else if finish {
                terminal_boundary(pending, true)
            } else if pending
                .get(from..through)
                .is_some_and(|s| s.contains(&b'\n'))
            {
                terminal_boundary(pending, false)
            } else {
                0
            };
            let committed = scrub_terminal(pending.get(..end).unwrap_or_default());
            if self.spill.is_some() && !self.incomplete {
                if self.clean.len().saturating_add(committed.len()) <= MAX_CAPTURE_BYTES
                    && self.clean.try_reserve(committed.len()).is_ok()
                {
                    self.clean.push_str(&committed);
                } else {
                    self.clean = String::new();
                    self.incomplete = true;
                }
            }
            if monitor {
                let shown = if finish {
                    end
                } else {
                    terminal_boundary(pending, true).max(end)
                };
                if let Some(fresh) = pending.get(*visible..shown) {
                    out.push_str(&scrub_terminal(fresh));
                }
                *visible = shown.max(*visible).saturating_sub(end);
            } else {
                out.push_str(&committed);
            }
            if finish {
                *pending = Vec::new();
            } else if end > 0 {
                *pending = pending.split_off(end);
            }
        }
        self.discard = finish;
        out
    }

    /// Only complete, already sanitized records may appear in a live preview.
    /// Until finalization the bytes remain in the overlap for the next scan.
    pub fn live_preview(&self) -> String {
        if self.discard {
            return String::new();
        }
        let mut out = String::new();
        for (bytes, shown) in [&self.pending.stdout, &self.pending.stderr]
            .into_iter()
            .zip(self.visible)
        {
            if bytes.len() <= 2 * SECRET_SCRUB_SEAM_OVERLAP_BYTES {
                let end = terminal_boundary(bytes, true);
                out.push_str(&scrub_terminal(bytes.get(shown..end).unwrap_or_default()));
            }
        }
        out
    }

    pub async fn finish(&mut self, budget: usize, ring: &str) {
        if self.preview.is_some() {
            return;
        }
        if self.incomplete {
            self.preview = Some(incomplete_preview(ring, budget));
        } else if let Some(spill) = &self.spill {
            self.preview = Some(
                spill
                    .render_scrubbed(std::mem::take(&mut self.clean), budget)
                    .await,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::spill::tests::{REFERENCE, Store};
    use std::sync::Arc;

    #[tokio::test]
    async fn spill_keeps_stream_overlap_and_separates_pipes_until_scrubbed() {
        let spill = SpillContext::new(Arc::new(Store::default()));
        let mut capture = Capture::new(Some(spill.clone()));
        let mut logged = String::new();
        let token = "v".repeat(70);
        let text = format!("hello\nBearer {token}\n🦀\n{}", "after\n".repeat(2500));
        for chunk in text.as_bytes().chunks(7) {
            logged.push_str(&capture.push(
                Pipes {
                    stdout: chunk.to_vec(),
                    ..Pipes::default()
                },
                false,
                false,
            ));
            assert!(!capture.live_preview().contains("vvvv"));
        }
        logged.push_str(&capture.push(Pipes::default(), true, false));
        capture.finish(400, "").await;
        assert_eq!(
            logged,
            format!(
                "hello\nBearer [REDACTED_SECRET]\n🦀\n{}",
                "after\n".repeat(2500)
            )
        );
        assert_eq!(spill.read(REFERENCE).await.unwrap(), logged);
        assert!(capture.preview.unwrap().contains(REFERENCE));
    }

    #[tokio::test]
    async fn spill_monitor_lines_emit_once_and_retain_the_durable_overlap() {
        let spill = SpillContext::new(Arc::new(Store::default()));
        let mut capture = Capture::new(Some(spill.clone()));
        let mut logged = String::new();
        for chunk in [
            "first\n",
            "Bearer aa",
            &format!("{}\n", "a".repeat(50)),
            &"event\n".repeat(1000),
        ] {
            logged.push_str(&capture.push(
                Pipes {
                    stdout: chunk.as_bytes().to_vec(),
                    ..Pipes::default()
                },
                false,
                true,
            ));
            assert!(logged.starts_with("first\n"));
            assert!(!logged.contains("aa"));
        }
        logged.push_str(&capture.push(Pipes::default(), true, true));
        capture.finish(500, "").await;
        assert_eq!(
            logged,
            format!(
                "first\nBearer [REDACTED_SECRET]\n{}",
                "event\n".repeat(1000)
            )
        );
        assert_eq!(spill.read(REFERENCE).await.unwrap(), logged);
    }

    #[tokio::test]
    async fn spill_holds_colored_multiline_credentials_across_pipe_chunks() {
        let input = format!(
            "safe\n-----BE\x1b[32mGIN PRIVATE KEY-----\x1b[0m\n{}-----END PRIVATE KEY-----\napi_key:\x1b[0m\nfixtureCredential123\n{}",
            "inert-body\n".repeat(600),
            "after\n".repeat(3000)
        );
        for chunk in [1, 7, 4096, 5000] {
            let spill = SpillContext::new(Arc::new(Store::default()));
            let mut capture = Capture::new(Some(spill.clone()));
            let mut logged = String::new();
            for bytes in input.as_bytes().chunks(chunk) {
                logged.push_str(&capture.push(
                    Pipes {
                        stdout: bytes.to_vec(),
                        ..Pipes::default()
                    },
                    false,
                    true,
                ));
            }
            logged.push_str(&capture.push(Pipes::default(), true, true));
            capture.finish(500, "").await;
            for text in [
                logged,
                spill.read(REFERENCE).await.unwrap(),
                capture.preview.unwrap(),
            ] {
                assert!(text.contains("safe"));
                assert!(!text.contains("inert-body"));
                assert!(!text.contains("fixtureCredential"));
            }
        }
        assert_eq!(
            terminal_boundary(b"Authorization: Bearer\x1b[0m\n", true),
            0
        );
    }

    #[tokio::test]
    async fn spill_incomplete_stream_never_publishes_or_returns_unknown_tail() {
        let spill = SpillContext::new(Arc::new(Store::default()));
        let mut capture = Capture::new(Some(spill.clone()));
        let logged = capture.push(
            Pipes {
                stdout: b"done\nBearer part".to_vec(),
                incomplete: true,
                ..Pipes::default()
            },
            true,
            false,
        );
        capture.finish(256, &logged).await;
        let preview = capture.preview.unwrap();
        assert!(preview.contains("capture incomplete"));
        assert!(!preview.contains("part"));
        assert!(spill.read(REFERENCE).await.is_err());
    }
}
