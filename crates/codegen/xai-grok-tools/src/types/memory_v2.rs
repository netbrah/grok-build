//! Host-provided policy hook for ordinary file tools accessing memory v2.
//!
//! The tools crate owns only this narrow interface. The memory crate implements
//! containment, optimistic concurrency, atomic writes, and manifest refreshes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Result of routing a write through the memory v2 policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryV2Write {
    /// The path is outside configured memory v2 roots; preserve normal tool behavior.
    Outside,
    /// The policy completed the write and refreshed the generated manifest.
    Written { previous_content: Option<Vec<u8>> },
}

/// Session-scoped policy implemented by the memory storage layer.
pub trait MemoryV2Access: std::fmt::Debug + Send + Sync {
    /// Classifiers can remain installed to protect a disabled or unavailable
    /// tree without exposing paths to the prompt.
    fn is_active(&self) -> bool {
        true
    }

    /// Read-only children must also reject writes routed through shell tools.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Validate a read/search/list target. Returns whether it belongs to memory v2.
    fn validate_read(&self, path: &Path) -> Result<bool, String>;

    /// Record the full content observed by a successful ordinary file read.
    fn record_read(&self, path: &Path, contents: &[u8]) -> Result<(), String>;

    /// Validate a create/replace without persisting it.
    ///
    /// Returns whether the path belongs to memory v2. Implementations must
    /// perform the same deterministic policy checks as [`Self::write_file`].
    fn preflight_write(&self, path: &Path, contents: &[u8]) -> Result<bool, String>;

    /// Atomically create or replace a permitted memory v2 file.
    fn write_file(&self, path: &Path, contents: &[u8]) -> Result<MemoryV2Write, String>;

    /// Return both configured scope roots for prompt and UI metadata.
    fn scope_roots(&self) -> [PathBuf; 2];
}

/// Ephemeral ToolBridge resource shared by all ordinary file tools in a session.
#[derive(Clone)]
pub struct MemoryV2AccessResource(pub Arc<dyn MemoryV2Access>);

impl std::fmt::Debug for MemoryV2AccessResource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MemoryV2AccessResource").finish()
    }
}

impl MemoryV2AccessResource {
    /// Check declared targets before approval and again at dispatch. Patch
    /// staging checks each endpoint using the same underlying policy.
    pub fn check_child_target(&self, cwd: &Path, path: &Path) -> Result<(), String> {
        if !self.0.is_read_only() {
            return Ok(());
        }
        let absolute = cwd.join(path);
        if matches!(self.0.preflight_write(&absolute, &[]), Ok(false)) {
            return Ok(());
        }
        Err("Child sessions cannot modify memory files.".into())
    }

    /// Reuse the permission engine's write operands, including redirects.
    /// The OS sandbox remains responsible for arbitrary subprocess effects.
    pub fn check_child_command(&self, cwd: &Path, command: &str) -> Result<(), String> {
        use xai_grok_permission_rules::bash_command_splitting::{
            try_parse_shell, try_parse_word_only_commands_sequence, unwrap_wrappers,
        };
        use xai_grok_permission_rules::shell_access::{
            command_write_paths_split, is_safe_write_sink,
        };
        if !self.0.is_read_only() {
            return Ok(());
        }
        let denied = "Cannot verify this child command's memory write targets.";
        let tree = try_parse_shell(command).ok_or(denied)?;
        let writes = command_write_paths_split(tree.root_node(), command);
        if writes.unextracted_write_redirect {
            return Err(denied.into());
        }
        let check = |target: &str| {
            if is_safe_write_sink(target) {
                return Ok(());
            }
            let path = Path::new(target);
            for prefix in ["~", "$HOME", "${HOME}"] {
                if let Ok(rest) = path.strip_prefix(prefix) {
                    return self
                        .check_child_target(cwd, &xai_dirs::home_dir().ok_or(denied)?.join(rest));
                }
            }
            self.check_child_target(cwd, path)
        };
        let mut targets = writes
            .redirect_paths
            .into_iter()
            .chain(writes.word_paths)
            .chain(writes.creation_paths)
            .peekable();
        if targets.peek().is_none() {
            return Ok(());
        }
        for target in targets {
            check(&target)?;
        }
        // The generic permission check treats a move's source as a read.
        // A move also removes that file. A hard link aliases its contents.
        if let Some(commands) = try_parse_word_only_commands_sequence(&tree, command) {
            for invocation in commands {
                let Some((program, operands)) = unwrap_wrappers(invocation.words()).split_first()
                else {
                    continue;
                };
                if matches!(
                    Path::new(program).file_name().and_then(|p| p.to_str()),
                    Some("mv" | "ln" | "cd" | "pushd")
                ) {
                    for operand in operands.iter().filter(|arg| !arg.starts_with('-')) {
                        check(operand)?;
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) async fn check_child_command(
    resources: &crate::types::resources::SharedResources,
    cwd: &Path,
    command: &str,
) -> Result<(), xai_tool_runtime::ToolError> {
    let access = resources
        .lock()
        .await
        .get::<MemoryV2AccessResource>()
        .cloned();
    if let Some(access) = access {
        access
            .check_child_command(cwd, command)
            .map_err(xai_tool_runtime::ToolError::invalid_arguments)?;
    }
    Ok(())
}

/// Validate a path when memory v2 is active, preserving normal behavior outside its roots.
pub async fn validate_memory_v2_read(
    resources: &crate::types::resources::SharedResources,
    path: &Path,
) -> Result<bool, String> {
    let access = resources
        .lock()
        .await
        .get::<MemoryV2AccessResource>()
        .cloned();
    let Some(access) = access else {
        return Ok(false);
    };
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || access.0.validate_read(&path))
        .await
        .map_err(|error| format!("memory v2 read validation task failed: {error}"))?
}

/// Record a successful ordinary read for optimistic edit concurrency.
pub async fn record_memory_v2_read(
    resources: &crate::types::resources::SharedResources,
    path: &Path,
    contents: &[u8],
) -> Result<(), String> {
    let access = resources
        .lock()
        .await
        .get::<MemoryV2AccessResource>()
        .cloned();
    if let Some(access) = access {
        let path = path.to_path_buf();
        let contents = contents.to_vec();
        tokio::task::spawn_blocking(move || access.0.record_read(&path, &contents))
            .await
            .map_err(|error| format!("memory v2 read recording task failed: {error}"))??;
    }
    Ok(())
}

/// Validate a write through memory v2 without persisting it.
pub async fn preflight_memory_v2_write(
    resources: &crate::types::resources::SharedResources,
    path: &Path,
    contents: &[u8],
) -> Result<bool, String> {
    let access = resources
        .lock()
        .await
        .get::<MemoryV2AccessResource>()
        .cloned();
    let Some(access) = access else {
        return Ok(false);
    };
    let path = path.to_path_buf();
    let contents = contents.to_vec();
    tokio::task::spawn_blocking(move || access.0.preflight_write(&path, &contents))
        .await
        .map_err(|error| format!("memory v2 write preflight task failed: {error}"))?
}

/// Route a write through memory v2 when the path belongs to one of its scopes.
pub async fn write_memory_v2_file(
    resources: &crate::types::resources::SharedResources,
    path: &Path,
    contents: &[u8],
) -> Result<MemoryV2Write, String> {
    let access = resources
        .lock()
        .await
        .get::<MemoryV2AccessResource>()
        .cloned();
    let Some(access) = access else {
        return Ok(MemoryV2Write::Outside);
    };
    let path = path.to_path_buf();
    let contents = contents.to_vec();
    tokio::task::spawn_blocking(move || access.0.write_file(&path, &contents))
        .await
        .map_err(|error| format!("memory v2 write task failed: {error}"))?
}
