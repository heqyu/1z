//! The tool interface the engine dispatches.

use std::sync::Arc;

use async_trait::async_trait;
use crate::llm::types::Tool;
use tokio_util::sync::CancellationToken;

use super::error::AgentError;
use super::types::{AgentToolResult, ToolExecutionMode, ToolResultPartial};

/// A tool the agent can call, held as `Arc<dyn AgentTool>` and looked up by schema name.
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// The provider-facing tool definition.
    fn schema(&self) -> &Tool;

    /// Human-readable label for UI display.
    fn label(&self) -> &str;

    /// Per-tool execution-mode override. A single `Sequential` tool forces the whole batch to
    /// run one call at a time.
    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    /// Compatibility shim for raw tool-call arguments before schema validation.
    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        Ok(args)
    }

    /// Executes the tool call. `on_update` streams partial results; the loop drops calls made
    /// after `execute` settles.
    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError>;
}
