//! The worker-only API shares the coordinator's query waiters and subtree cancellation.
use std::time::Duration;

use crate::implementations::grok_build::task::backend::SubagentBackendResource;
use crate::implementations::grok_build::task::types::WorkerControlOutcome;
use crate::types::tool::{ToolKind, ToolNamespace};
use crate::types::tool_metadata::{ToolMetadata, shared_resources};
use xai_tool_runtime::{Tool, ToolCallContext, ToolError};
use xai_tool_types::{TaskOutputOutput, TaskOutputResult, WaitForAction, WaitForToolInput};

#[derive(Debug, Default)]
pub struct WaitForTool;

impl ToolMetadata for WaitForTool {
    crate::tool_contract! {
        input_schema: Self,
        llm_input_schema: Versioned,
        side_effects: TaskControl,
        replay_policy: Never,
        turn_scope: OtherAgent,
        concurrency: WriteExclusive,
        surface_policy: Configured,
    }

    fn kind(&self) -> ToolKind {
        ToolKind::WaitTasksAction
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::GrokBuild
    }

    fn description_template(&self) -> &str {
        "Control a worker by id. Use status for an immediate snapshot, wait for a result (default 30s, minimum 10s, maximum {max_wait_ms}), interrupt to stop its current turn if supported, or kill to cancel the subtree. A wait timeout leaves the worker running."
    }
}

impl Tool for WaitForTool {
    type Args = WaitForToolInput;
    type Output = TaskOutputOutput;

    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new("wait_for").expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new("wait_for", self.sanitized_description_template())
    }

    fn capabilities(&self) -> xai_tool_protocol::ToolCapabilities {
        xai_tool_protocol::ToolCapabilities {
            is_read_only: false,
            tool_scope: Some(xai_tool_protocol::ToolScope::Write),
            ..Default::default()
        }
    }

    async fn run(
        &self,
        ctx: ToolCallContext,
        input: Self::Args,
    ) -> Result<Self::Output, ToolError> {
        let target = input.target.trim().to_owned();
        if target.is_empty() {
            return Err(ToolError::invalid_arguments("target must be a worker id"));
        }
        let resources = shared_resources(&ctx)?;
        let backend = resources
            .lock()
            .await
            .require::<SubagentBackendResource>()?
            .clone();
        crate::contract::WorkspacePermit::release_for_wait(&ctx);
        let wait_hint = if input.action == WaitForAction::Wait {
            super::WaitHint::Elapsed {
                requested: super::requested_wait_timeout(input.timeout_ms),
                waited: Duration::from_millis(xai_tool_types::worker_wait_ms(input.timeout_ms)),
            }
        } else {
            super::WaitHint::NotRequested
        };
        let (status, message) = match backend.backend().wait_for(input).await {
            WorkerControlOutcome::Snapshot(snapshot) => {
                return Ok(super::format_subagent_snapshot(&snapshot, wait_hint));
            }
            WorkerControlOutcome::NotFound => {
                return Ok(TaskOutputOutput::TaskNotFound(format!(
                    "Worker {target} not found."
                )));
            }
            WorkerControlOutcome::Pending => (
                "pending",
                "Subtree cancellation requested. Exit is pending.",
            ),
            WorkerControlOutcome::Interrupted => {
                ("interrupted", "Worker turn interrupt requested.")
            }
            WorkerControlOutcome::Unsupported => {
                ("unsupported", "The worker cannot perform this action.")
            }
            WorkerControlOutcome::Abandoned => (
                "indeterminate",
                "Worker ownership was lost. Exit is unconfirmed.",
            ),
        };
        Ok(TaskOutputOutput::Result(TaskOutputResult {
            task_id: target,
            status: status.to_owned(),
            output: message.to_owned(),
            raw_output_bytes: message.len(),
            ..Default::default()
        }))
    }
}
