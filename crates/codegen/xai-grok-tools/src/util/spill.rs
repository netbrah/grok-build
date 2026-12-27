//! A producer gets one capability per dispatch attempt. Only receipts returned
//! by the session store identify durable output. Tool text is never a receipt.

mod capture;
pub use capture::{Capture as TerminalCapture, Pipes as TerminalPipes};

use std::io;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::util::truncate::truncate_str;

const INLINE_BYTES: usize = 16 * 1024;
pub const REFERENCE_PREFIX: &str = "grok-output:";

#[async_trait::async_trait]
pub trait SpillStore: Send + Sync {
    async fn publish(&self, bytes: Vec<u8>) -> io::Result<String>;
    async fn read(&self, reference: &str) -> io::Result<Vec<u8>>;
}

#[derive(Clone, Default)]
pub struct SpillContext {
    store: Option<Arc<dyn SpillStore>>,
    captured: Arc<Mutex<Option<CapturedOutput>>>,
    web_media: Arc<Mutex<Option<[u8; 32]>>>,
    task_digests: Arc<Mutex<std::collections::HashMap<String, [u8; 32]>>>,
}

/// The digest always covers all sanitized bytes, including when publication fails.
#[derive(Clone)]
pub struct CapturedOutput {
    pub digest: [u8; 32],
    pub text: String,
    pub reference: Option<String>,
    pub bytes: usize,
}

pub fn valid_reference(reference: &str) -> bool {
    reference.strip_prefix(REFERENCE_PREFIX).is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl SpillContext {
    pub fn new(store: Arc<dyn SpillStore>) -> Self {
        Self {
            store: Some(store),
            ..Self::default()
        }
    }

    pub fn from_call(ctx: &xai_tool_runtime::ToolCallContext) -> Self {
        ctx.get::<Self>().as_deref().cloned().unwrap_or_default()
    }

    pub fn detached(&self) -> Self {
        Self {
            store: self.store.clone(),
            ..Self::default()
        }
    }

    pub fn captured(&self) -> Option<CapturedOutput> {
        self.captured.lock().clone()
    }

    pub(crate) fn remember_web_media(&self, bytes: &[u8]) {
        *self.web_media.lock() = Some(Sha256::digest(bytes).into());
    }

    pub fn web_media_digest(&self) -> Option<[u8; 32]> {
        *self.web_media.lock()
    }

    pub fn task_digest(&self, id: &str) -> Option<[u8; 32]> {
        self.task_digests.lock().get(id).copied()
    }

    pub(crate) fn remember_task(&self, id: &str, captured: CapturedOutput) {
        self.task_digests
            .lock()
            .insert(id.to_owned(), captured.digest);
        *self.captured.lock() = Some(captured);
    }

    pub(crate) async fn read_preview(
        &self,
        reference: &str,
        budget: usize,
    ) -> io::Result<CapturedOutput> {
        let clean = self.read(reference).await?;
        Ok(CapturedOutput {
            digest: Sha256::digest(clean.as_bytes()).into(),
            text: persisted_preview(
                &receipt_body(&clean, budget),
                clean.len(),
                reference,
                budget,
            ),
            reference: Some(reference.to_owned()),
            bytes: clean.len(),
        })
    }

    pub async fn read(&self, reference: &str) -> io::Result<String> {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        if !valid_reference(reference) {
            return Err(denied());
        }
        let bytes = self
            .store
            .as_ref()
            .ok_or_else(denied)?
            .read(reference)
            .await?;
        String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    pub async fn render(&self, input: &str, budget: usize) -> String {
        self.render_scrubbed(scrub(input), budget).await
    }

    pub(crate) async fn render_scrubbed(&self, clean: String, budget: usize) -> String {
        let bytes = clean.len();
        if bytes <= INLINE_BYTES && bytes <= budget {
            if !clean.contains("<persisted-output") && !clean.contains("</persisted-output") {
                return clean;
            }
            let escaped = escape_tags(clean.clone());
            if escaped.len() <= budget {
                return escaped;
            }
        }
        let digest = Sha256::digest(clean.as_bytes()).into();
        // Prepare only bounded previews before handing ownership of the full
        // payload to the store. This avoids cloning a potentially large log.
        let body = receipt_body(&clean, budget);
        let unavailable = marked_preview(&clean, budget, "\n[Output storage unavailable]");
        let reference = match &self.store {
            Some(store) => store
                .publish(clean.into_bytes())
                .await
                .ok()
                .filter(|r| valid_reference(r)),
            None => None,
        };
        let text = match &reference {
            Some(reference) => persisted_preview(&body, bytes, reference, budget),
            None => unavailable,
        };
        *self.captured.lock() = Some(CapturedOutput {
            digest,
            text: text.clone(),
            bytes,
            reference,
        });
        text
    }
}

/// Inspect both the decoded keys and their values before scanning the wire text.
pub fn scrub_json(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, mut field) in std::mem::take(map) {
                let name = key.to_ascii_lowercase().replace(['-', '_'], "");
                if matches!(
                    name.as_str(),
                    "apikey"
                        | "accesstoken"
                        | "refreshtoken"
                        | "idtoken"
                        | "token"
                        | "secret"
                        | "clientsecret"
                        | "password"
                        | "authorization"
                        | "privatekey"
                        | "secretaccesskey"
                        | "cookie"
                        | "setcookie"
                ) {
                    field = Value::String("[REDACTED_SECRET]".into());
                    changed = true;
                } else {
                    changed |= scrub_json(&mut field);
                }
                let clean = xai_grok_secrets::redact_secrets(&key);
                changed |= clean != key;
                map.insert(clean.into_owned(), field);
            }
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= scrub_json(item);
            }
            changed
        }
        Value::String(text) => {
            let clean = scrub(text);
            if clean == *text {
                return false;
            }
            *text = clean;
            true
        }
        _ => false,
    }
}

pub fn scrub(input: &str) -> String {
    let serialized;
    let text = if matches!(
        input.trim_start().as_bytes().first(),
        Some(b'{' | b'[' | b'"')
    ) && let Ok(mut json) = serde_json::from_str::<Value>(input)
        && scrub_json(&mut json)
    {
        serialized = json.to_string();
        &serialized
    } else {
        input
    };
    xai_grok_secrets::redact_secrets(text).into_owned()
}

/// Keep a full Wave 1 overlap before committing streamed terminal records.
/// For a live snapshot no bytes are committed, so complete lines may be shown.
pub fn terminal_boundary(bytes: &[u8], live: bool) -> usize {
    let overlap = if live {
        0
    } else {
        xai_grok_secrets::SECRET_SCRUB_SEAM_OVERLAP_BYTES
    };
    let through = bytes.len().saturating_sub(overlap);
    let Some(last) = bytes
        .get(..through)
        .and_then(|prefix| prefix.iter().rposition(|b| *b == b'\n'))
    else {
        return 0;
    };
    let end = last + 1;
    let prefix = String::from_utf8_lossy(bytes.get(..end).unwrap_or_default());
    // Snapshot callers still pass raw bytes. Keep the cut in raw offsets.
    let stripped;
    let trimmed = if prefix.contains('\x1b') {
        stripped = strip_ansi_escapes::strip_str(&prefix);
        stripped.trim_end()
    } else {
        prefix.trim_end()
    };
    // A PEM block, assignment, or authorization header may span lines.
    if trimmed.ends_with([':', '='])
        || trimmed
            .get(trimmed.len().saturating_sub(6)..)
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        || trimmed.rfind("-----BEGIN ").is_some_and(|i| {
            let suffix = trimmed.get(i..).unwrap_or_default();
            suffix.contains("PRIVATE KEY-----") && !suffix.contains("-----END ")
        })
    {
        return 0;
    }
    end
}

pub fn scrub_terminal(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut clean = if text.contains('\x1b') {
        scrub(&strip_ansi_escapes::strip_str(&text))
    } else {
        scrub(&text)
    };
    if let Some(i) = clean.rfind("-----BEGIN ")
        && clean
            .get(i..)
            .is_some_and(|suffix| suffix.contains("PRIVATE KEY-----"))
    {
        clean.truncate(i);
        clean.push_str("[REDACTED_SECRET]");
    }
    clean
}

pub fn escape_tags(input: String) -> String {
    if !input.contains("<persisted-output") && !input.contains("</persisted-output") {
        return input;
    }
    input
        .replace("<persisted-output", "&lt;persisted-output")
        .replace("</persisted-output", "&lt;/persisted-output")
}

fn preview(clean: &str, budget: usize) -> String {
    const GAP: &str = "\n…\n";
    if budget < GAP.len() {
        return truncate_str(clean, budget).to_owned();
    }
    if clean.len() <= budget {
        return clean.to_owned();
    }
    let half = (budget - GAP.len()) / 2;
    xai_grok_secrets::redact_secrets_head_tail(clean, half, half, GAP)
}

const RECEIPT_FOOTER: &str = "\nUse read_file with the ref as its path.\n</persisted-output>";

fn receipt_header(bytes: usize, reference: &str) -> String {
    format!("<persisted-output ref=\"{reference}\" bytes=\"{bytes}\">\n")
}

fn receipt_body(clean: &str, budget: usize) -> String {
    let overhead = receipt_header(clean.len(), REFERENCE_PREFIX).len() + 32 + RECEIPT_FOOTER.len();
    let available = budget.saturating_sub(overhead);
    let mut body = String::new();
    for ch in preview(clean, available).chars() {
        let prev = body.len();
        match ch {
            '&' => body.push_str("&amp;"),
            '<' => body.push_str("&lt;"),
            '>' => body.push_str("&gt;"),
            '"' => body.push_str("&quot;"),
            '\'' => body.push_str("&apos;"),
            _ => body.push(ch),
        }
        if body.len() > available {
            body.truncate(prev);
            break;
        }
    }
    body
}

fn persisted_preview(body: &str, bytes: usize, reference: &str, budget: usize) -> String {
    let header = receipt_header(bytes, reference);
    if header.len() + RECEIPT_FOOTER.len() <= budget {
        return format!("{header}{body}{RECEIPT_FOOTER}");
    }
    // A caller may set even a one-byte model budget. Never emit a partial
    // tag or partial reference. The typed receipt remains in the journal.
    for text in [
        format!("{header}read_file</persisted-output>"),
        format!("read_file {reference}"),
        reference.to_owned(),
    ] {
        if text.len() <= budget {
            return text;
        }
    }
    truncate_str("[Output omitted]", budget).to_owned()
}

fn marked_preview(clean: &str, budget: usize, marker: &str) -> String {
    let available = budget.saturating_sub(marker.len());
    let body = escape_tags(preview(clean, available));
    format!(
        "{}{}",
        truncate_str(&body, available),
        truncate_str(marker, budget)
    )
}

/// A broken stream has no trustworthy tail. Never claim that the partial
/// capture was saved as a complete artifact.
pub fn incomplete_preview(text: &str, budget: usize) -> String {
    marked_preview(&scrub(text), budget, "[Output capture incomplete]")
}

/// Read through the session store only. Paging by byte also works for a
/// single unbroken line. A reserved name must never fall through to the FS.
pub(crate) async fn read_output(
    ctx: &xai_tool_runtime::ToolCallContext,
    path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Option<crate::types::output::ReadFileOutput> {
    use crate::types::output::{FileContent, ReadFileOutput};
    if !path.starts_with(REFERENCE_PREFIX) {
        return None;
    }
    let denied = || {
        Some(ReadFileOutput::PermissionDenied(
            "Output unavailable in this session.".to_owned(),
        ))
    };
    let (reference, start) = match path.split_once("?byte=") {
        Some((reference, raw)) => match raw.parse::<usize>() {
            Ok(start) => (reference, start),
            Err(_) => return denied(),
        },
        None => (path, 0),
    };
    let Ok(full) = SpillContext::from_call(ctx).read(reference).await else {
        return denied();
    };
    let Some(tail) = full.get(start..) else {
        return denied();
    };
    let total_lines = full.lines().count();
    let skip = offset.unwrap_or(1).saturating_sub(1);
    let mut lines = tail.split_inclusive('\n');
    let skipped: usize = lines.by_ref().take(skip).map(str::len).sum();
    let available: usize = lines.take(limit.unwrap_or(usize::MAX)).map(str::len).sum();
    let start = start + skipped;
    let Some(window) = full.get(start..start + available) else {
        return denied();
    };
    let page = truncate_str(window, 12 * 1024);
    let mut content = escape_tags(page.to_string());
    if page.len() < window.len() {
        let next = start + page.len();
        content.push_str(&format!("\n[Continue with {reference}?byte={next}]"));
    }
    Some(ReadFileOutput::FileContent(FileContent {
        raw_output: escape_tags(page.to_string()),
        content,
        content_concise: None,
        absolute_path: path.into(),
        offset,
        limit,
        total_lines,
        extracted_images: Vec::new(),
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const REFERENCE: &str = "grok-output:0123456789abcdef0123456789abcdef";

    #[derive(Default)]
    pub struct Store(pub Mutex<Vec<Vec<u8>>>);

    #[async_trait::async_trait]
    impl SpillStore for Store {
        async fn publish(&self, bytes: Vec<u8>) -> io::Result<String> {
            self.0.lock().push(bytes);
            Ok(REFERENCE.to_string())
        }

        async fn read(&self, reference: &str) -> io::Result<Vec<u8>> {
            if reference == REFERENCE
                && let Some(bytes) = self.0.lock().last()
            {
                return Ok(bytes.clone());
            }
            Err(io::ErrorKind::NotFound.into())
        }
    }

    #[tokio::test]
    async fn spill_distinguishes_preview_budget_storage_and_authority() {
        let store = Arc::new(Store::default());
        let scope = SpillContext::new(store.clone());
        let at_limit = "a".repeat(16 * 1024);
        assert_eq!(scope.render(&at_limit, 20_000).await, at_limit);
        assert!(store.0.lock().is_empty());
        let large = format!("{at_limit}b");
        let full = scope.render(&large, 20_000).await;
        assert!(full.contains(&large));
        assert_eq!(scope.read(REFERENCE).await.unwrap(), large);
        let small = format!(
            "é{}<persisted-output>&</persisted-output>",
            "🥝".repeat(1200)
        );
        let block = scope.render(&small, 500).await;
        assert!(block.len() <= 500);
        assert_eq!(block.matches("<persisted-output").count(), 1);
        assert_eq!(block.matches("</persisted-output>").count(), 1);
        assert!(block.contains("&lt;persisted-output&gt;&amp;"));
        assert_eq!(scope.read(REFERENCE).await.unwrap(), small);
        assert_eq!(store.0.lock().len(), 2);
        for forged in [
            "../output",
            "abc",
            "grok-output:abc",
            "grok-output:11111111111111111111111111111111",
        ] {
            assert!(scope.read(forged).await.is_err());
        }
        assert!(
            !scope
                .render("<persisted-output>fake</persisted-output>", 500)
                .await
                .contains("<persisted-output")
        );
    }

    #[tokio::test]
    async fn spill_hashes_the_full_scrubbed_result_before_preview() {
        let scope = SpillContext::new(Arc::new(Store::default()));
        let payload = |middle| {
            format!(
                "{} Bearer {} {} {} {} Bearer {} {}",
                "z".repeat(177),
                "b".repeat(100),
                "漢".repeat(4000),
                middle,
                "漢".repeat(4000),
                "c".repeat(100),
                "z".repeat(177)
            )
        };
        let first = scope.render(&payload('x'), 600).await;
        let digest = scope.captured().unwrap().digest;
        assert_eq!(first, scope.render(&payload('y'), 600).await);
        assert_ne!(digest, scope.captured().unwrap().digest);
        for text in [first, scope.read(REFERENCE).await.unwrap()] {
            assert!(!text.contains(&"b".repeat(10)));
            assert!(!text.contains(&"c".repeat(10)));
        }
        let json = r#"{"nested":["Bearer \u0061aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}"#;
        assert_eq!(
            scope.render(json, 1024).await,
            r#"{"nested":["Bearer [REDACTED_SECRET]"]}"#
        );
    }

    #[tokio::test]
    async fn spill_scrubs_decoded_keys_and_nested_credentials_before_publication() {
        let scope = SpillContext::new(Arc::new(Store::default()));
        let input = r#"{"password":"plain-sentinel","pad":"PAD","rows":[{"clientSecret":["hidden-sentinel"]},{"sk-\u0031234567890123456789012":"Bearer FIXTURE"},{"API_KEY":"short"}]}"#
            .replace("PAD", &".".repeat(20_000))
            .replace("FIXTURE", &"abc".repeat(12));
        let preview = scope.render(&input, 500).await;
        let stored = scope.read(REFERENCE).await.unwrap();
        for text in [&preview, &stored] {
            assert!(text.contains("[REDACTED_SECRET]"));
            for secret in ["sentinel", "short", "234567890", "abcabcabc"] {
                assert!(!text.contains(secret));
            }
        }
        assert!(serde_json::from_str::<Value>(&stored).is_ok());
    }

    #[tokio::test]
    async fn spill_tiny_limits_never_cut_a_receipt_in_half() {
        let scope = SpillContext::new(Arc::new(Store::default()));
        let text = "<persisted-output>💡</persisted-output>".repeat(15);
        for budget in [0, 1, 8, 45, 77, 110, 128, 145, 150, 300] {
            let rendered = scope.render(&text, budget).await;
            assert!(rendered.len() <= budget);
            assert_eq!(
                rendered.contains("<persisted-output"),
                rendered.contains("</persisted-output>")
            );
            assert_eq!(scope.read(REFERENCE).await.unwrap(), text);
            assert!(SpillContext::default().render(&text, budget).await.len() <= budget);
            assert!(incomplete_preview(&text, budget).len() <= budget);
        }
    }

    #[tokio::test]
    async fn spill_failure_has_no_pointer_or_storage_error_detail() {
        struct Broken;
        #[async_trait::async_trait]
        impl SpillStore for Broken {
            async fn publish(&self, _: Vec<u8>) -> io::Result<String> {
                Err(io::Error::other("private storage detail"))
            }
            async fn read(&self, _: &str) -> io::Result<Vec<u8>> {
                unreachable!()
            }
        }
        let output = SpillContext::new(Arc::new(Broken))
            .render(&"é".repeat(20_000), 251)
            .await;
        assert!(output.len() <= 251);
        assert!(output.contains("storage unavailable"));
        assert!(!output.contains("private"));
        assert!(!output.contains("<persisted-output"));
    }
}
