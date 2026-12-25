//! The session supplies authority. Producers only see the current attempt.

use super::{PersistenceMsg, SessionActor, ToolRunResult, ToolsToolOutput};
use crate::session::compaction_config::StopTicket;
use crate::session::persistence::store_actor;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io, sync::Arc};
use xai_grok_tools::types::output::ReadFileOutput;
use xai_grok_tools::util::base64_images::ExtractedImage;
use xai_grok_tools::util::spill::{SpillContext, SpillStore, scrub};
use xai_tool_runtime::ToolError;
use xai_tool_types::TaskOutputOutput;

struct SessionSpill {
    tx: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
    ticket: StopTicket,
}

#[async_trait::async_trait]
impl SpillStore for SessionSpill {
    async fn publish(&self, bytes: Vec<u8>) -> io::Result<String> {
        store_actor::publish_spill(&self.tx, bytes, self.ticket.clone()).await
    }

    async fn read(&self, reference: &str) -> io::Result<Vec<u8>> {
        store_actor::read_spill(&self.tx, reference).await
    }
}

impl SessionActor {
    pub(crate) fn spill_store(&self) -> Arc<dyn SpillStore> {
        Arc::new(SessionSpill {
            tx: self.notifications.persistence_tx.clone(),
            ticket: self.compaction.cancel.ticket(),
        })
    }
}

/// Sanitize the structured output before telemetry, post-tool hooks or ACP.
/// The model text can contain extra reminders, so sanitize that copy as well.
pub(super) fn protect(result: &mut Result<ToolRunResult, ToolError>) {
    match result {
        Ok(run) => {
            if !scrub_typed(&mut run.output) {
                *result = Err(ToolError::custom(
                    "output_error",
                    "Tool result could not be sanitized",
                ));
                return;
            }
            run.prompt_text = scrub(&run.prompt_text);
        }
        Err(err) => {
            err.detail = scrub(&err.detail);
            if let Some(details) = &mut err.details {
                scrub_json(details);
            }
        }
    }
}

pub(super) fn scrub_json(value: &mut Value) -> bool {
    let mut changed = false;
    xai_grok_secrets::walk_json_strings(value, &mut |text| {
        let clean = scrub(text);
        if clean != *text {
            *text = clean;
            changed = true;
        }
    });
    changed
}

fn scrub_typed(output: &mut ToolsToolOutput) -> bool {
    // Opaque image bytes must survive exactly. They are drained separately
    // for the vision follow-up before the hook and ACP channels run.
    match output {
        ToolsToolOutput::ReadFile(ReadFileOutput::ImageContent(image)) => {
            image.mime_type = scrub(&image.mime_type);
            image.uri = image.uri.as_deref().map(scrub);
            if let Some(meta) = image.meta.as_mut() {
                scrub_json(meta);
            }
            if let Some(annotations) = image.annotations.as_mut() {
                scrub_json(annotations);
            }
            return true;
        }
        ToolsToolOutput::ReadFile(ReadFileOutput::PdfPageImages(pdf)) => {
            for page in &mut pdf.pages {
                page.mime_type = scrub(&page.mime_type);
            }
            return true;
        }
        _ => {}
    }
    if let ToolsToolOutput::GrepSearch(grep) = output {
        grep.stdout = scrub(&String::from_utf8_lossy(&grep.stdout)).into_bytes();
        grep.stderr = scrub(&String::from_utf8_lossy(&grep.stderr)).into_bytes();
        for file in &mut grep.file_matches {
            file.path = scrub(&file.path);
            for line in &mut file.matches {
                line.content = scrub(&line.content);
            }
        }
        return true;
    }
    if let ToolsToolOutput::Bash(bash) = output {
        bash.command = scrub(&bash.command);
        bash.description = bash.description.as_deref().map(scrub);
        bash.output_for_prompt = scrub(&bash.output_for_prompt);
        bash.output = scrub(&String::from_utf8_lossy(&bash.output)).into_bytes();
        bash.output_delta = bash
            .output_delta
            .as_ref()
            .map(|bytes| scrub(&String::from_utf8_lossy(bytes)).into_bytes());
        bash.current_dir = scrub(&bash.current_dir);
        bash.output_file = scrub(&bash.output_file);
        bash.signal = bash.signal.as_deref().map(scrub);
        return true;
    }
    let mut images = super::drain_tool_layer_extracted_images(output);
    let Ok(mut value) = serde_json::to_value(&*output) else {
        return false;
    };
    if scrub_json(&mut value) {
        let Ok(clean) = serde_json::from_value(value) else {
            return false;
        };
        *output = clean;
    }
    if !images.is_empty() {
        for image in &mut images {
            image.mime_type = scrub(&image.mime_type);
        }
        match output {
            ToolsToolOutput::MCP(mcp) => mcp.extracted_images = images,
            ToolsToolOutput::ReadFile(ReadFileOutput::FileContent(file)) => {
                file.extracted_images = images
            }
            _ => return false,
        }
    }
    true
}

fn feed(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

pub(super) fn text_digest(class: &str, text: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    feed(&mut hash, b"tool-result-v1");
    feed(&mut hash, class.as_bytes());
    feed(&mut hash, text.as_bytes());
    hash.finalize().into()
}

/// Only remove generated envelope fields. An arbitrary key in MCP JSON is
/// user content, even when it is called "duration" or "output_file".
pub(super) fn digest(
    output: &ToolsToolOutput,
    spill: &SpillContext,
    media: &[ExtractedImage],
    failed: bool,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    feed(&mut hash, b"tool-result-v1");
    feed(&mut hash, &[u8::from(failed)]);
    let captured = spill.captured();
    let web_media = spill.web_media_digest();
    let task = |result: &xai_tool_types::TaskOutputResult| {
        let content = match spill.task_digest(&result.task_id) {
            Some(digest) => json!(digest),
            None => json!(result.output),
        };
        json!([
            "TaskOutput",
            result.command,
            result.status,
            result.exit_code,
            content
        ])
    };
    let metadata = match output {
        ToolsToolOutput::Bash(bash) => {
            if captured.is_none() {
                feed(&mut hash, &bash.output);
            }
            json!(["Bash", bash.exit_code, bash.signal, bash.timed_out])
        }
        ToolsToolOutput::GrepSearch(grep) => {
            feed(&mut hash, &grep.stdout);
            feed(&mut hash, &grep.stderr);
            json!([
                "GrepSearch",
                grep.exit_code,
                grep.match_count,
                grep.file_matches
            ])
        }
        ToolsToolOutput::BackgroundTaskStarted(bg) => {
            json!(["Background", bg.command, bg.task_type, bg.status])
        }
        ToolsToolOutput::TaskOutput(TaskOutputOutput::Result(result)) => task(result),
        ToolsToolOutput::TaskOutput(TaskOutputOutput::MultiResult(multi)) => {
            json!([
                multi.mode,
                multi.results.iter().map(task).collect::<Vec<_>>()
            ])
        }
        ToolsToolOutput::MCP(mcp) if captured.is_some() => {
            json!(["MCP", mcp.is_timeout, mcp.is_error])
        }
        ToolsToolOutput::WebFetch(xai_grok_tools::types::output::WebFetchOutput::Content(web))
            if captured.is_some() || web_media.is_some() =>
        {
            json!(["WebFetch", web.url, web.status_code, web.content_type])
        }
        ToolsToolOutput::Text(_) if captured.is_some() => json!(["Text"]),
        _ => serde_json::to_value(output)
            .unwrap_or_else(|_| Value::String(output.to_prompt_format())),
    };
    feed(&mut hash, metadata.to_string().as_bytes());
    if !matches!(output, ToolsToolOutput::TaskOutput(_))
        && let Some(captured) = captured
    {
        feed(&mut hash, &captured.digest);
    }
    if let Some(digest) = web_media {
        feed(&mut hash, &digest);
    }
    for image in media {
        feed(&mut hash, image.mime_type.as_bytes());
        feed(&mut hash, image.data.as_bytes());
    }
    hash.finalize().into()
}

pub(super) async fn failure(
    store: Arc<dyn SpillStore>,
    class: &str,
    message: &str,
) -> (String, [u8; 32]) {
    let clean = scrub(message);
    let digest = text_digest(class, &clean);
    let text = SpillContext::new(store)
        .render(&clean, xai_grok_tools::DEFAULT_TOOL_OUTPUT_BYTES)
        .await;
    (text, digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xai_grok_tools::types::output::MCPOutput;

    #[test]
    fn spill_scrubs_structured_errors_before_every_channel() {
        let raw = format!("Bearer {}", "a".repeat(40));
        let mut result = Ok(ToolRunResult {
            output: ToolsToolOutput::MCP(MCPOutput::errored(
                "service".to_owned(),
                "server".to_owned(),
                raw.clone(),
            )),
            prompt_text: raw.clone(),
            effective_tool_name: None,
        });
        protect(&mut result);
        let (body, error) = super::super::external_tool_bodies(&result);
        let run = result.unwrap();
        assert!(run.output.is_error());
        for channel in [
            body.unwrap(),
            error.unwrap(),
            run.prompt_text,
            serde_json::to_string(&run.output).unwrap(),
        ] {
            assert!(channel.contains("[REDACTED_SECRET]"));
            assert!(!channel.contains(&raw));
        }
    }

    #[test]
    fn spill_scrubs_byte_buffers_before_structured_serialization() {
        let raw = format!("Bearer {}", "a".repeat(40));
        let mut grep = ToolsToolOutput::GrepSearch(xai_tool_types::GrepSearchOutput {
            stdout: raw.as_bytes().to_vec(),
            stderr: raw.as_bytes().to_vec(),
            exit_code: 1,
            match_count: 0,
            file_matches: Vec::new(),
        });
        assert!(scrub_typed(&mut grep));
        let ToolsToolOutput::GrepSearch(grep) = grep else {
            unreachable!()
        };
        assert_eq!(grep.stdout, b"Bearer [REDACTED_SECRET]");
        assert_eq!(grep.stderr, grep.stdout);
    }

    #[test]
    fn spill_media_and_error_class_affect_semantic_digest() {
        let output = ToolsToolOutput::Text("same text".into());
        let image = |data: &str| ExtractedImage {
            data: data.to_string(),
            mime_type: "image/png".to_owned(),
        };
        let good = digest(&output, &SpillContext::default(), &[image("AAAA")], false);
        assert_ne!(
            good,
            digest(&output, &SpillContext::default(), &[image("BBBB")], false)
        );
        assert_ne!(
            good,
            digest(&output, &SpillContext::default(), &[image("AAAA")], true)
        );
    }
}
