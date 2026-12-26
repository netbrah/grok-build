//! `ApplyPatchTool` — Tool trait implementation for the codex apply-patch format.
//!
//! Wires the pure-library patch engine (parser + apply) through `AsyncFileSystem`
//! for all I/O and emits `FileWritten` notifications.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::computer::types::AsyncFileSystem;
use crate::notification::types::FileWritten;

use crate::types::output::{ApplyPatchFileResult, ApplyPatchOutput};
use crate::types::requirements::Expr;
#[allow(unused_imports)]
use crate::types::resources::{Cwd, FileSystem, NotificationHandle, SharedResources};
use crate::types::tool::{ToolKind, ToolNamespace};

use super::apply;
use super::parser::{self, Hunk, ParsedPatch};
use crate::types::memory_v2::{preflight_memory_v2_write, validate_memory_v2_read};
use xai_grok_permission_rules::policy::resolve_following_symlinks;

// ─── Description ─────────────────────────────────────────────────────

/// Tool description derived from the codex `apply_patch_tool_instructions.md`.
const DESCRIPTION: &str = r#"Use this tool to edit files.
Your patch language is a stripped‑down, file‑oriented diff format designed to be easy to parse and safe to apply. You can think of it as a high‑level envelope:

*** Begin Patch
[ one or more file sections ]
*** End Patch

Within that envelope, you get a sequence of file operations.
You MUST include a header to specify the action you are taking.
Each operation starts with one of three headers:

*** Add File: <path> - create a new file. Every following line is a + line (the initial contents).
*** Delete File: <path> - remove an existing file. No hunks follow this header.
*** Update File: <path> - patch an existing file in place (optionally with a rename).

May be immediately followed by *** Move to: <new path> if you want to rename the file.
Then one or more “hunks”, each introduced by @@ (optionally followed by a hunk header).
Within a hunk each line starts with:
+ for inserted text,
- for removed text, or
  (a space) for unchanged context.

For instructions on [context_before] and [context_after]:
- By default, show 3 lines of code immediately above and 3 lines immediately below each change. If a change is within 3 lines of a previous change, do NOT duplicate the first change’s [context_after] lines in the second change’s [context_before] lines.
- If 3 lines of context is insufficient to uniquely identify the snippet of code within the file, use the @@ operator to indicate the class or function to which the snippet belongs. For instance, we might have:
@@ class BaseClass
[3 lines of pre-context]
- [old_code]
+ [new_code]
[3 lines of post-context]

- If a code block is repeated so many times in a class or function such that even a single `@@` statement and 3 lines of context cannot uniquely identify the snippet of code, you can use multiple `@@` statements to jump to the right context. For instance:

@@ class BaseClass
@@ 	 def method():
[3 lines of pre-context]
- [old_code]
+ [new_code]
[3 lines of post-context]

Each update block must include a + or - line. Prefix blank lines too.
Use *** End of File only after the final block of an update to anchor it at the end.
Use LF line separators. Supply only the patch, without shell commands or heredoc markers.
Use Add File and Move to only for new paths.

A full patch can combine several operations:

*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-print("Hi")
+print("Hello, world!")
*** Delete File: obsolete.txt
*** End Patch

It is important to remember:

- Every patch MUST start with *** Begin Patch and end with *** End Patch, including delete-only patches
- You must include a header with your intended action (Add/Delete/Update)
- You must prefix new lines with `+` even when creating a new file
"#;

// ─── Input ───────────────────────────────────────────────────────────

pub use xai_grok_sampling_types::patch_parser::ApplyPatchInput;

// ─── Tool ────────────────────────────────────────────────────────────

/// ApplyPatch tool — applies multi-file patches in the codex patch format.
#[derive(Debug, Default)]
pub struct ApplyPatchTool;

/// The approval snapshot stays in the local invocation context. The caller
/// cannot provide a snapshot as part of the model-facing JSON.
#[derive(PartialEq)]
pub struct PatchPlan {
    parsed: Arc<ParsedPatch>,
    root: PathBuf,
    changes: Vec<Change>,
    versions: BTreeMap<PathBuf, Option<FileVersion>>,
}

#[derive(PartialEq)]
struct FileVersion {
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
}

#[derive(PartialEq)]
struct Change {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
    move_to: Option<PathBuf>,
    memory: bool,
}

/// One actual write or deletion. A move creates the destination, then
/// removes the source. Both steps must be previewed and authorized.
#[derive(Clone, Copy)]
pub struct PatchEdit<'a> {
    pub path: &'a Path,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
    memory: bool,
}

impl Change {
    fn edits(&self) -> impl Iterator<Item = PatchEdit<'_>> {
        let destination = self.move_to.as_deref().map(|path| PatchEdit {
            path,
            before: None,
            after: self.after.as_deref(),
            memory: false,
        });
        destination.into_iter().chain(std::iter::once(PatchEdit {
            path: &self.path,
            before: self.before.as_deref(),
            after: if self.move_to.is_some() {
                None
            } else {
                self.after.as_deref()
            },
            memory: self.memory,
        }))
    }

    fn result(&self) -> ApplyPatchFileResult {
        let action = if self.move_to.is_some() {
            "moved"
        } else if self.before.is_none() {
            "added"
        } else if self.after.is_none() {
            "deleted"
        } else {
            "modified"
        };
        ApplyPatchFileResult {
            path: self.path.clone(),
            action: action.into(),
            old_text: self.before.clone(),
            new_text: self.after.clone().unwrap_or_default(),
            move_to: self.move_to.clone(),
        }
    }
}

async fn resolve_target(
    resources: &SharedResources,
    cwd: &Path,
    root: &Path,
    name: &Path,
) -> Result<PathBuf, String> {
    let authored = cwd.join(name);
    let resolved = resolve_following_symlinks(&authored)
        .ok_or_else(|| format!("Cannot resolve patch path {}", authored.display()))?;
    // Preserve the workspace spelling of the root (e.g. platform temp directory aliases).
    let path = match resolved.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => cwd.join(relative),
        _ if validate_memory_v2_read(resources, &resolved).await? => resolved,
        _ => {
            return Err(format!(
                "Patch path escapes the workspace: {}",
                authored.display()
            ));
        }
    };
    if tokio::fs::symlink_metadata(&authored)
        .await
        .is_ok_and(|m| m.is_symlink())
    {
        return Err(format!(
            "Patch target is a symbolic link: {}",
            authored.display()
        ));
    }
    Ok(path)
}

async fn version(path: &Path) -> Result<Option<FileVersion>, String> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Err(format!("Expected a regular file: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot inspect {}: {error}", path.display())),
    };
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    Ok(Some(FileVersion {
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        identity,
    }))
}

pub(crate) struct PatchPolicy(pub Arc<dyn Fn() -> bool + Send + Sync>);

impl PatchPlan {
    pub async fn prepare(
        resources: &SharedResources,
        cwd: &Path,
        parsed: Arc<ParsedPatch>,
        memory_read_only: bool,
    ) -> Result<Self, String> {
        let plan = Self::stage(resources, cwd, parsed).await?;
        if memory_read_only && plan.changes.iter().any(|change| change.memory) {
            return Err("Memory is read-only in this session".into());
        }
        Ok(plan)
    }

    pub fn edits(&self) -> impl Iterator<Item = PatchEdit<'_>> {
        self.changes.iter().flat_map(Change::edits)
    }

    async fn stage(
        resources: &SharedResources,
        cwd: &Path,
        parsed: Arc<ParsedPatch>,
    ) -> Result<Self, String> {
        let fs = resources
            .lock()
            .await
            .require::<FileSystem>()
            .map_err(|e| e.to_string())?
            .0
            .clone();
        let root = resolve_following_symlinks(cwd).ok_or("Cannot resolve workspace root")?;
        let mut changes = Vec::new();
        let mut versions = BTreeMap::new();
        let mut staged: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
        for hunk in &parsed.hunks {
            let name = match hunk {
                Hunk::AddFile { path, .. }
                | Hunk::DeleteFile { path }
                | Hunk::UpdateFile { path, .. } => path,
            };
            let path = resolve_target(resources, cwd, &root, name).await?;
            let (before, after, move_to, memory) = match hunk {
                Hunk::AddFile { contents, .. } => {
                    let memory =
                        preflight_memory_v2_write(resources, &path, contents.as_bytes()).await?;
                    (None, Some(contents.clone()), None, memory)
                }
                Hunk::DeleteFile { .. } => {
                    reject_memory_v2_destructive_path(resources, &path).await?;
                    let old = current(&fs, &staged, &path).await?;
                    (Some(old), None, None, false)
                }
                Hunk::UpdateFile {
                    move_path, chunks, ..
                } => {
                    validate_memory_v2_read(resources, &path).await?;
                    let old = current(&fs, &staged, &path).await?;
                    let new = apply::derive_new_contents(&old, &path, chunks)
                        .map_err(|err| err.to_string())?;
                    let (move_to, memory) = if let Some(dest) = move_path {
                        let dest = resolve_target(resources, cwd, &root, dest).await?;
                        reject_memory_v2_destructive_path(resources, &path).await?;
                        reject_memory_v2_destructive_path(resources, &dest).await?;
                        (Some(dest), false)
                    } else {
                        (
                            None,
                            preflight_memory_v2_write(resources, &path, new.as_bytes()).await?,
                        )
                    };
                    (Some(old), Some(new), move_to, memory)
                }
            };
            let change = Change {
                path,
                before,
                after,
                move_to,
                memory,
            };
            for edit in change.edits() {
                if !versions.contains_key(edit.path) {
                    versions.insert(edit.path.to_owned(), version(edit.path).await?);
                }
                if edit.before.is_none() {
                    let exists = match staged.get(edit.path) {
                        Some(previous) => previous.is_some(),
                        None => fs
                            .file_exists(edit.path)
                            .await
                            .map_err(|err| err.to_string())?,
                    };
                    if exists {
                        return Err(format!(
                            "Destination already exists: {}",
                            edit.path.display()
                        ));
                    }
                    if staged.iter().any(|(name, contents)| {
                        contents.is_some()
                            && (name.starts_with(edit.path) || edit.path.starts_with(name))
                    }) {
                        return Err(format!(
                            "Conflicting patch paths at {}",
                            edit.path.display()
                        ));
                    }
                }
                staged.insert(edit.path.to_owned(), edit.after.map(str::to_owned));
            }
            changes.push(change);
        }
        Ok(Self {
            parsed,
            root,
            changes,
            versions,
        })
    }
}

async fn current(
    fs: &Arc<dyn AsyncFileSystem>,
    staged: &BTreeMap<PathBuf, Option<String>>,
    path: &Path,
) -> Result<String, String> {
    if let Some(contents) = staged.get(path) {
        return contents
            .clone()
            .ok_or_else(|| format!("File was removed: {}", path.display()));
    }
    version(path).await?;
    let bytes = fs
        .read_file(path)
        .await
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    String::from_utf8(bytes).map_err(|_| format!("Expected a UTF-8 text file: {}", path.display()))
}

async fn reject_memory_v2_destructive_path(
    resources: &SharedResources,
    path: &std::path::Path,
) -> Result<(), String> {
    if crate::types::memory_v2::validate_memory_v2_read(resources, path).await? {
        return Err(format!(
            "{} is inside a memory directory; apply_patch cannot delete or move memory files. Use \
             the memory workflow instead: edit topic files in place or manage memories with the \
             memory tools.",
            path.display()
        ));
    }
    Ok(())
}

/// Route a create/replace through memory v2. Returns `true` when the policy
/// already persisted the file (skip the ordinary filesystem write).
async fn write_via_memory_v2(
    resources: &SharedResources,
    path: &std::path::Path,
    contents: &[u8],
) -> Result<bool, String> {
    match crate::types::memory_v2::write_memory_v2_file(resources, path, contents).await? {
        crate::types::memory_v2::MemoryV2Write::Written { .. } => Ok(true),
        crate::types::memory_v2::MemoryV2Write::Outside => Ok(false),
    }
}

async fn apply_edit(
    resources: &SharedResources,
    fs: &Arc<dyn AsyncFileSystem>,
    edit: PatchEdit<'_>,
) -> Result<(), String> {
    if let Some(contents) = edit.after {
        if edit.memory {
            if !write_via_memory_v2(resources, edit.path, contents.as_bytes()).await? {
                return Err("Memory policy changed".into());
            }
        } else {
            fs.write_file(edit.path, contents.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
    } else {
        fs.delete_file(edit.path).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Build the codex-style summary string.
fn build_summary(results: &[ApplyPatchFileResult]) -> String {
    let mut out = String::from("Success. Updated the following files:\n");
    for r in results {
        let prefix = match r.action.as_str() {
            "added" => "A",
            "deleted" => "D",
            "moved" => "M",
            _ => "M", // "modified"
        };
        let _ = writeln!(out, "{prefix} {}", r.path.display());
    }
    out
}

// ─── Tests ───────────────────────────────────────────────────────────

impl crate::types::tool_metadata::ToolMetadata for ApplyPatchTool {
    crate::tool_contract! {
        input_schema: Self,
        llm_input_schema: Versioned,
        side_effects: FileWrite,
        replay_policy: Never,
        turn_scope: Owned,
        concurrency: WriteExclusive,
        surface_policy: Configured,
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::Codex
    }

    fn description_template(&self) -> &str {
        DESCRIPTION
    }

    fn emitted_notifications(&self) -> &'static [&'static str] {
        &["FileWritten"]
    }

    fn requires_expr(&self) -> Expr<crate::types::requirements::ToolRequirement> {
        Expr::True
    }
}

impl xai_tool_runtime::Tool for ApplyPatchTool {
    type Args = ApplyPatchInput;
    type Output = ApplyPatchOutput;

    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new("apply_patch").expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &::xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(
            "apply_patch",
            crate::types::tool_metadata::ToolMetadata::sanitized_description_template(self),
        )
    }

    fn capabilities(&self) -> xai_tool_protocol::ToolCapabilities {
        xai_tool_protocol::ToolCapabilities {
            is_read_only: false,
            tool_scope: Some(xai_tool_protocol::ToolScope::Write),
            ..Default::default()
        }
    }

    #[tracing::instrument(name = "tool.apply_patch", skip_all)]
    async fn run(
        &self,
        ctx: xai_tool_runtime::ToolCallContext,
        input: ApplyPatchInput,
    ) -> Result<ApplyPatchOutput, xai_tool_runtime::ToolError> {
        use crate::types::tool_metadata::shared_resources;
        let resources = shared_resources(&ctx)?;

        let (cwd, fs, notification_handle);
        {
            cwd = crate::types::tool_metadata::resolve_cwd(&ctx, &resources).await?;
            let res = resources.lock().await;
            fs = res.require::<FileSystem>()?.0.clone();
            notification_handle = res.require::<NotificationHandle>()?.0.clone();
        }
        let tool_call_id = ctx.call_id.as_str().to_owned();

        // The dispatcher holds the workspace writer here. Recompute against
        // the approved syntax tree, including memory policy and both move paths.
        let plan = match ctx.get::<PatchPlan>() {
            Some(approved) => {
                let stale = || {
                    xai_tool_runtime::ToolError::custom(
                        "stale_approval",
                        "Patch inputs or policy changed. Replan and request new approval.",
                    )
                };
                if input.patch != approved.parsed.patch {
                    return Err(stale());
                }
                let fresh = PatchPlan::stage(&resources, &cwd, approved.parsed.clone())
                    .await
                    .map_err(|_| stale())?;
                if fresh != *approved
                    || ctx.get::<PatchPolicy>().is_some_and(|policy| !(policy.0)())
                {
                    return Err(stale());
                }
                approved
            }
            None => {
                let parsed = match parser::parse_patch(&input.patch) {
                    Ok(parsed) => Arc::new(parsed),
                    Err(err) => return Ok(ApplyPatchOutput::ParseError(err.to_string())),
                };
                match PatchPlan::stage(&resources, &cwd, parsed).await {
                    Ok(plan) => Arc::new(plan),
                    Err(message) => return Ok(ApplyPatchOutput::ApplicationError(message)),
                }
            }
        };
        let cancellation = ctx.get::<xai_tool_runtime::Cancellation>();
        let mut completed = Vec::new();
        for edit in plan.edits() {
            let error = if cancellation
                .as_ref()
                .is_some_and(|token| token.0.is_cancelled())
            {
                if completed.is_empty() {
                    return Err(crate::contract::cancelled());
                }
                Some("cancelled".to_string())
            } else {
                apply_edit(&resources, &fs, edit).await.err()
            };
            if let Some(error) = error {
                return Ok(ApplyPatchOutput::ApplicationError(format!(
                    "Patch stopped at {}: {error}. Completed writes: [{}]. Inspect disk before retrying.",
                    edit.path.display(),
                    completed.join(", "),
                )));
            }
            completed.push(format!(
                "{} {}",
                if edit.after.is_some() {
                    "wrote"
                } else {
                    "deleted"
                },
                edit.path.display()
            ));
            notification_handle.send_file_written(FileWritten {
                tool_call_id: tool_call_id.clone(),
                absolute_path: edit.path.to_owned(),
                content: edit.after.unwrap_or_default().to_owned(),
                previous_content: edit.before.map(str::to_owned),
                is_new_file: edit.before.is_none(),
            });
        }
        let file_results: Vec<_> = plan.changes.iter().map(Change::result).collect();
        let tool_output_for_prompt = build_summary(&file_results);

        Ok(ApplyPatchOutput::Success {
            files: file_results,
            tool_output_for_prompt,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::local::LocalFs;
    use crate::notification::types::ToolNotificationHandle;
    use crate::types::resources::Resources;
    use crate::types::tool_metadata::test_ctx;
    use tempfile::TempDir;

    /// Set up Resources with real filesystem for tests.
    fn test_resources(cwd: &std::path::Path) -> Resources {
        let mut resources = Resources::new();
        resources.insert(Cwd(cwd.to_path_buf()));
        resources.insert(FileSystem(Arc::new(LocalFs)));
        resources.insert(NotificationHandle(ToolNotificationHandle::noop()));
        resources
    }

    /// Build a runtime `ToolCallContext` with the given shared resources.
    fn make_input(patch: &str) -> ApplyPatchInput {
        ApplyPatchInput {
            patch: patch.to_string(),
        }
    }

    fn wrap_patch(body: &str) -> String {
        format!("*** Begin Patch\n{body}\n*** End Patch")
    }

    #[tokio::test]
    async fn apply_patch_stages_repeated_paths_and_both_sides_of_moves() {
        let tmp = TempDir::new().unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        let input = make_input(&wrap_patch(
            "*** Add File: draft\n+one\n\
             *** Update File: ./draft\n*** Move to: final\n@@\n-one\n+two\n\
             *** Update File: final\n@@\n-two\n+three\n\
             *** Update File: final\n@@\n-three\n+four",
        ));
        let plan = PatchPlan::prepare(
            &shared,
            tmp.path(),
            Arc::new(parser::parse_patch(&input.patch).unwrap()),
            false,
        )
        .await
        .unwrap();
        assert!(!tmp.path().join("draft").exists());
        let edits: Vec<_> = plan
            .edits()
            .map(|e| {
                (
                    e.path.file_name().unwrap().to_str().unwrap(),
                    e.before,
                    e.after,
                )
            })
            .collect();
        assert_eq!(
            edits,
            [
                ("draft", None, Some("one\n")),
                ("final", None, Some("two\n")),
                ("draft", Some("one\n"), None),
                ("final", Some("two\n"), Some("three\n")),
                ("final", Some("three\n"), Some("four\n")),
            ]
        );
        let mut ctx = test_ctx(shared);
        ctx.insert(plan);
        let output = xai_tool_runtime::Tool::run(&ApplyPatchTool, ctx, input)
            .await
            .unwrap();
        assert!(
            matches!(output, ApplyPatchOutput::Success { .. }),
            "{output:?}"
        );
        assert!(!tmp.path().join("draft").exists());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("final")).unwrap(),
            "four\n"
        );
    }

    #[tokio::test]
    async fn apply_patch_rejects_invalid_final_operation_before_any_write() {
        let tmp = TempDir::new().unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        std::fs::write(tmp.path().join("file"), "original\n").unwrap();
        for tail in [
            "*** Update File: file\n@@\n-no match\n+replacement",
            "*** Update File: file\n*** Move to: ../escape\n@@\n-original\n+replacement",
            "*** Update File: file\n*** Move to: new\n@@\n-original\n+replacement",
            "*** Add File: new/child\n+child",
            "*** Delete File: new\n*** Update File: new\n@@\n-ok\n+after",
        ] {
            let input = make_input(&wrap_patch(&format!("*** Add File: new\n+ok\n{tail}")));
            let output =
                xai_tool_runtime::Tool::run(&ApplyPatchTool, test_ctx(shared.clone()), input)
                    .await
                    .unwrap();
            assert!(
                matches!(output, ApplyPatchOutput::ApplicationError(_)),
                "{tail}: {output:?}"
            );
            assert!(!tmp.path().join("new").exists());
            assert_eq!(
                std::fs::read_to_string(tmp.path().join("file")).unwrap(),
                "original\n"
            );
        }
    }

    #[tokio::test]
    async fn apply_patch_rejects_changed_approved_source_and_cancellation() {
        let tmp = TempDir::new().unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        let path = tmp.path().join("file");
        std::fs::write(&path, "initial\n").unwrap();
        let input = make_input(&wrap_patch("*** Update File: file\n@@\n+appended"));
        let mut ctx = test_ctx(shared.clone());
        ctx.insert(
            PatchPlan::prepare(
                &shared,
                tmp.path(),
                Arc::new(parser::parse_patch(&input.patch).unwrap()),
                false,
            )
            .await
            .unwrap(),
        );
        std::fs::write(&path, "changed\n").unwrap();
        let err = xai_tool_runtime::Tool::run(&ApplyPatchTool, ctx, input.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("new approval"), "{err}");
        let mut ctx = test_ctx(shared);
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        ctx.insert(xai_tool_runtime::Cancellation(cancellation));
        assert!(
            xai_tool_runtime::Tool::run(&ApplyPatchTool, ctx, input)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "changed\n");
    }

    #[tokio::test]
    async fn apply_patch_rechecks_renamed_files_before_writing_any_part() {
        let tmp = TempDir::new().unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        let source = tmp.path().join("source file");
        let destination = tmp.path().join("new file");
        std::fs::write(&source, "old\n").unwrap();
        let input = make_input(&wrap_patch(
            "*** Add File: first\n+pending\n\
             *** Update File: source file\n*** Move to: new file\n-old\n+new\n\
             *** Update File: ./new file\n-new\n+edited",
        ));
        let mut ctx = test_ctx(shared.clone());
        let parsed = Arc::new(parser::parse_patch(&input.patch).unwrap());
        let plan = PatchPlan::prepare(&shared, tmp.path(), parsed, false)
            .await
            .unwrap();
        assert_eq!(plan.edits().last().unwrap().before, Some("new\n"));
        ctx.insert(plan);
        std::fs::write(&destination, "created while waiting\n").unwrap();
        let error = xai_tool_runtime::Tool::run(&ApplyPatchTool, ctx, input)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("new approval"), "{error}");
        assert_eq!(std::fs::read_to_string(source).unwrap(), "old\n");
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            "created while waiting\n"
        );
        assert!(!tmp.path().join("first").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_patch_rechecks_approved_destination_symlink() {
        let tmp = TempDir::new().unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        let link = tmp.path().join("link");
        for dir in ["before", "after"] {
            std::fs::create_dir(tmp.path().join(dir)).unwrap();
        }
        std::os::unix::fs::symlink("before", &link).unwrap();
        let input = make_input(&wrap_patch("*** Add File: link/new\n+new"));
        let mut ctx = test_ctx(shared.clone());
        ctx.insert(
            PatchPlan::prepare(
                &shared,
                tmp.path(),
                Arc::new(parser::parse_patch(&input.patch).unwrap()),
                false,
            )
            .await
            .unwrap(),
        );
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("after", &link).unwrap();
        let err = xai_tool_runtime::Tool::run(&ApplyPatchTool, ctx, input)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("new approval"), "{err}");
        for dir in ["before", "after"] {
            assert!(!tmp.path().join(dir).join("new").exists());
        }
    }

    #[tokio::test]
    async fn apply_patch_read_only_memory_is_denied_during_approval() {
        let tmp = TempDir::new().unwrap();
        let (resources, access) = memory_resources(tmp.path());
        let input = make_input(&wrap_patch(
            "*** Add File: ordinary\n+one\n*** Add File: memory/topics/new.md\n+topic",
        ));
        let result = PatchPlan::prepare(
            &resources.into_shared(),
            tmp.path(),
            Arc::new(parser::parse_patch(&input.patch).unwrap()),
            true,
        )
        .await;
        assert!(matches!(result, Err(message) if message.contains("read-only")));
        assert!(access.policy_writes().is_empty());
        assert!(!tmp.path().join("ordinary").exists());
    }

    #[tokio::test]
    async fn apply_patch_reports_completed_destination_on_move_io_failure() {
        use crate::computer::types::ComputerError;
        struct NoDelete;
        #[async_trait::async_trait]
        impl AsyncFileSystem for NoDelete {
            async fn read_file(&self, path: &Path) -> Result<Vec<u8>, ComputerError> {
                LocalFs.read_file(path).await
            }
            async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), ComputerError> {
                LocalFs.write_file(path, data).await
            }
            async fn file_exists(&self, path: &Path) -> Result<bool, ComputerError> {
                LocalFs.file_exists(path).await
            }
            async fn delete_file(&self, _path: &Path) -> Result<(), ComputerError> {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
            }
        }
        let tmp = TempDir::new().unwrap();
        let mut resources = test_resources(tmp.path());
        resources.insert(FileSystem(Arc::new(NoDelete)));
        std::fs::write(tmp.path().join("source"), "one\n").unwrap();
        let input = make_input(&wrap_patch(
            "*** Update File: source\n*** Move to: destination\n-one\n+two\n*** Add File: later\n+x",
        ));
        let output =
            xai_tool_runtime::Tool::run(&ApplyPatchTool, test_ctx(resources.into_shared()), input)
                .await
                .unwrap();
        assert!(
            matches!(output, ApplyPatchOutput::ApplicationError(message) if message.contains("Completed writes: [wrote") && message.contains("destination") && message.contains("source"))
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("source")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("destination")).unwrap(),
            "two\n"
        );
        assert!(!tmp.path().join("later").exists());
    }

    // ── Add file ─────────────────────────────────────────────────

    #[tokio::test]
    async fn add_file_creates_with_correct_content() {
        let tmp = TempDir::new().unwrap();
        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = wrap_patch("*** Add File: new.txt\n+hello\n+world");
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(&patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::Success {
                files,
                tool_output_for_prompt,
            } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files.first().map(|f| f.action.as_str()), Some("added"));
                assert!(tool_output_for_prompt.contains("A "));
                let content = std::fs::read_to_string(tmp.path().join("new.txt")).unwrap();
                assert_eq!(content, "hello\nworld\n");
            }
            other => panic!("Expected Success, got: {other:?}"),
        }
    }

    // ── Delete file ──────────────────────────────────────────────

    #[tokio::test]
    async fn delete_file_removes_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("del.txt"), "content").unwrap();

        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = wrap_patch("*** Delete File: del.txt");
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(&patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::Success {
                files,
                tool_output_for_prompt,
            } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files.first().map(|f| f.action.as_str()), Some("deleted"));
                assert!(tool_output_for_prompt.contains("D "));
                assert!(!tmp.path().join("del.txt").exists());
            }
            other => panic!("Expected Success, got: {other:?}"),
        }
    }

    // ── Update file ──────────────────────────────────────────────

    #[tokio::test]
    async fn update_file_modifies_content() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("update.txt"), "foo\nbar\n").unwrap();

        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = wrap_patch("*** Update File: update.txt\n@@\n foo\n-bar\n+baz");
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(&patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::Success {
                files,
                tool_output_for_prompt,
            } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files.first().map(|f| f.action.as_str()), Some("modified"));
                assert!(tool_output_for_prompt.contains("M "));
                let content = std::fs::read_to_string(tmp.path().join("update.txt")).unwrap();
                assert_eq!(content, "foo\nbaz\n");
            }
            other => panic!("Expected Success, got: {other:?}"),
        }
    }

    // ── Move file ────────────────────────────────────────────────

    #[tokio::test]
    async fn move_file_renames_and_modifies() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("src.txt"), "line\n").unwrap();

        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = wrap_patch("*** Update File: src.txt\n*** Move to: dst.txt\n@@\n-line\n+line2");
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(&patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::Success { files, .. } => {
                assert_eq!(files.len(), 1);
                let Some(file) = files.first() else {
                    panic!("expected a file: {files:?}");
                };
                assert_eq!(file.action, "moved");
                assert_eq!(file.move_to, Some(tmp.path().join("dst.txt")));
                assert!(!tmp.path().join("src.txt").exists());
                let content = std::fs::read_to_string(tmp.path().join("dst.txt")).unwrap();
                assert_eq!(content, "line2\n");
            }
            other => panic!("Expected Success, got: {other:?}"),
        }
    }

    // ── Multiple files in one patch ──────────────────────────────

    #[tokio::test]
    async fn multiple_files_in_one_patch() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("existing.txt"), "old\n").unwrap();

        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = wrap_patch(
            "*** Add File: a.txt\n+aaa\n\
             *** Add File: b.txt\n+bbb",
        );
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(&patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::Success {
                files,
                tool_output_for_prompt,
            } => {
                assert_eq!(files.len(), 2);
                assert!(tool_output_for_prompt.contains("A "));
                assert_eq!(
                    std::fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
                    "aaa\n"
                );
                assert_eq!(
                    std::fs::read_to_string(tmp.path().join("b.txt")).unwrap(),
                    "bbb\n"
                );
            }
            other => panic!("Expected Success, got: {other:?}"),
        }
    }

    // ── Memory v2 jail ───────────────────────────────────────────

    fn memory_resources(
        cwd: &std::path::Path,
    ) -> (
        Resources,
        Arc<
            crate::implementations::grok_build_hashline::memory_v2_test_support::FakeMemoryV2Access,
        >,
    ) {
        use crate::implementations::grok_build_hashline::memory_v2_test_support::FakeMemoryV2Access;
        let access = Arc::new(FakeMemoryV2Access::new(&cwd.join("memory")));
        let mut resources = test_resources(cwd);
        resources.insert(crate::types::memory_v2::MemoryV2AccessResource(
            access.clone(),
        ));
        (resources, access)
    }

    #[tokio::test]
    async fn memory_v2_add_topic_goes_through_policy() {
        let tmp = TempDir::new().unwrap();
        let (resources, access) = memory_resources(tmp.path());
        let topic = tmp.path().join("memory/topics/style.md");

        let patch = wrap_patch("*** Add File: memory/topics/style.md\n+# Style");
        let result = xai_tool_runtime::Tool::run(
            &ApplyPatchTool,
            test_ctx(resources.into_shared()),
            make_input(&patch),
        )
        .await
        .unwrap();

        assert!(
            matches!(result, ApplyPatchOutput::Success { .. }),
            "got {result:?}"
        );
        assert_eq!(std::fs::read_to_string(&topic).unwrap(), "# Style\n");
        assert_eq!(access.policy_writes(), vec![topic]);
        assert!(
            std::fs::read_to_string(tmp.path().join("memory/MEMORY.md"))
                .unwrap()
                .contains("topics/style.md")
        );
    }

    #[tokio::test]
    async fn memory_v2_update_manifest_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let (resources, _access) = memory_resources(tmp.path());
        let manifest = tmp.path().join("memory/MEMORY.md");
        let before = std::fs::read_to_string(&manifest).unwrap();

        let patch = wrap_patch("*** Update File: memory/MEMORY.md\n@@\n-# Memory\n+# Hijacked");
        let result = xai_tool_runtime::Tool::run(
            &ApplyPatchTool,
            test_ctx(resources.into_shared()),
            make_input(&patch),
        )
        .await
        .unwrap();

        match result {
            ApplyPatchOutput::ApplicationError(msg) => {
                assert!(msg.contains("protected"), "got: {msg}");
            }
            other => panic!("Expected ApplicationError, got: {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), before);
    }

    #[tokio::test]
    async fn memory_v2_protected_add_is_rejected_before_ordinary_add() {
        let tmp = TempDir::new().unwrap();
        let (resources, access) = memory_resources(tmp.path());
        let manifest = tmp.path().join("memory/MEMORY.md");
        let manifest_before = std::fs::read_to_string(&manifest).unwrap();

        let patch = wrap_patch(
            "*** Add File: outside.txt\n+must not persist\n\
             *** Add File: memory/MEMORY.md\n+# Hijacked",
        );
        let result = xai_tool_runtime::Tool::run(
            &ApplyPatchTool,
            test_ctx(resources.into_shared()),
            make_input(&patch),
        )
        .await
        .unwrap();

        assert!(
            matches!(result, ApplyPatchOutput::ApplicationError(ref msg) if msg.contains("protected")),
            "got {result:?}"
        );
        assert!(
            !tmp.path().join("outside.txt").exists(),
            "ordinary add must not run before all memory writes pass preflight"
        );
        assert_eq!(std::fs::read_to_string(manifest).unwrap(), manifest_before);
        assert!(access.policy_writes().is_empty());
    }

    #[tokio::test]
    async fn memory_v2_read_required_update_is_rejected_before_ordinary_update() {
        let tmp = TempDir::new().unwrap();
        let (resources, access) = memory_resources(tmp.path());
        let outside = tmp.path().join("outside.txt");
        let topic = tmp.path().join("memory/topics/rust.md");
        std::fs::write(&outside, "before\n").unwrap();
        std::fs::write(&topic, "old\n").unwrap();

        let patch = wrap_patch(
            "*** Update File: outside.txt\n@@\n-before\n+after\n\
             *** Update File: memory/topics/rust.md\n@@\n-old\n+new",
        );
        let result = xai_tool_runtime::Tool::run(
            &ApplyPatchTool,
            test_ctx(resources.into_shared()),
            make_input(&patch),
        )
        .await
        .unwrap();

        assert!(
            matches!(result, ApplyPatchOutput::ApplicationError(ref msg) if msg.contains("read") && msg.contains("before editing")),
            "got {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(outside).unwrap(),
            "before\n",
            "ordinary update must not run before all memory writes pass preflight"
        );
        assert_eq!(std::fs::read_to_string(topic).unwrap(), "old\n");
        assert!(access.policy_writes().is_empty());
    }

    #[tokio::test]
    async fn memory_v2_delete_and_move_are_rejected_before_any_write() {
        let tmp = TempDir::new().unwrap();
        let (resources, access) = memory_resources(tmp.path());
        let shared = resources.into_shared();
        let topic = tmp.path().join("memory/topics/rust.md");
        std::fs::write(&topic, "keep\n").unwrap();

        let delete =
            wrap_patch("*** Add File: outside.txt\n+x\n*** Delete File: memory/topics/rust.md");
        let result = xai_tool_runtime::Tool::run(
            &ApplyPatchTool,
            test_ctx(shared.clone()),
            make_input(&delete),
        )
        .await
        .unwrap();
        assert!(
            matches!(result, ApplyPatchOutput::ApplicationError(ref msg) if msg.contains("memory workflow")),
            "got {result:?}"
        );
        assert!(topic.exists());
        assert!(
            !tmp.path().join("outside.txt").exists(),
            "rejection must happen before any change is applied"
        );

        let move_out = wrap_patch(
            "*** Update File: memory/topics/rust.md\n*** Move to: stolen.md\n@@\n-keep\n+gone",
        );
        let result =
            xai_tool_runtime::Tool::run(&ApplyPatchTool, test_ctx(shared), make_input(&move_out))
                .await
                .unwrap();
        assert!(
            matches!(result, ApplyPatchOutput::ApplicationError(_)),
            "got {result:?}"
        );
        assert_eq!(std::fs::read_to_string(&topic).unwrap(), "keep\n");
        assert!(!tmp.path().join("stolen.md").exists());
        assert!(access.policy_writes().is_empty());
    }

    // ── Parse error ──────────────────────────────────────────────

    #[tokio::test]
    async fn parse_error_returns_no_changes() {
        let tmp = TempDir::new().unwrap();
        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let result = xai_tool_runtime::Tool::run(
            &tool,
            test_ctx(shared.clone()),
            make_input("not a valid patch"),
        )
        .await
        .unwrap();

        match result {
            ApplyPatchOutput::ParseError(msg) => {
                assert!(msg.contains("Invalid patch"));
            }
            other => panic!("Expected ParseError, got: {other:?}"),
        }
    }

    // ── Application error ────────────────────────────────────────

    #[tokio::test]
    async fn application_error_on_missing_lines() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("file.txt"), "actual\n").unwrap();

        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = wrap_patch("*** Update File: file.txt\n@@\n-nonexistent\n+replacement");
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(&patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::ApplicationError(msg) => {
                assert!(msg.contains("Failed to find expected lines"));
            }
            other => panic!("Expected ApplicationError, got: {other:?}"),
        }
    }

    // ── Empty patch ──────────────────────────────────────────────

    #[tokio::test]
    async fn empty_patch_returns_parse_error() {
        let tmp = TempDir::new().unwrap();
        let tool = ApplyPatchTool;
        let resources = test_resources(tmp.path());
        let shared = resources.into_shared();

        let patch = "*** Begin Patch\n*** End Patch";
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), make_input(patch))
                .await
                .unwrap();

        match result {
            ApplyPatchOutput::ParseError(msg) => {
                assert!(msg.contains("at least one file operation"));
            }
            other => panic!("Expected ParseError, got: {other:?}"),
        }
    }
}
