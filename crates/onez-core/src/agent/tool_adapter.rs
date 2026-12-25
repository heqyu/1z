//! Adapter wrapping external built-in tool implementations into `crate::engine::AgentTool`.

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::Tool;
use tokio_util::sync::CancellationToken;

use crate::engine::{
    AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolExecutionMode,
    ToolResultPartial,
};

struct AdaptedTool {
    inner: Arc<dyn rpi_agent::AgentTool>,
}

pub(crate) fn adapt_builtin_tool(inner: Arc<dyn rpi_agent::AgentTool>) -> Arc<dyn AgentTool> {
    Arc::new(AdaptedTool { inner })
}

fn convert_result(result: rpi_agent::AgentToolResult) -> AgentToolResult {
    AgentToolResult {
        content: result
            .content
            .into_iter()
            .map(|item| match item {
                rpi_agent::types::TextContentOrImage::Text(text) => TextContentOrImage::Text(text),
                rpi_agent::types::TextContentOrImage::Image(image) => {
                    TextContentOrImage::Image(image)
                }
            })
            .collect(),
        details: result.details,
        usage: result.usage,
        terminate: result.terminate,
    }
}

fn convert_error(err: rpi_agent::AgentError) -> AgentError {
    match err {
        rpi_agent::AgentError::Tool(msg) => AgentError::Tool(msg),
        rpi_agent::AgentError::StructuredTool(res) => {
            AgentError::StructuredTool(Box::new(convert_result(*res)))
        }
        rpi_agent::AgentError::Validation(msg) => AgentError::Validation(msg),
        rpi_agent::AgentError::Abort => AgentError::Abort,
        rpi_agent::AgentError::Provider(msg) => AgentError::Provider(msg),
        rpi_agent::AgentError::Queue(msg) => AgentError::Queue(msg),
        rpi_agent::AgentError::State(msg) => AgentError::State(msg),
    }
}

#[async_trait]
impl AgentTool for AdaptedTool {
    fn schema(&self) -> &Tool {
        self.inner.schema()
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        match self.inner.execution_mode() {
            rpi_agent::ToolExecutionMode::Sequential => ToolExecutionMode::Sequential,
            rpi_agent::ToolExecutionMode::Parallel => ToolExecutionMode::Parallel,
        }
    }

    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        self.inner.prepare_arguments(args).map_err(convert_error)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let forwarded: Arc<dyn Fn(rpi_agent::ToolResultPartial) + Send + Sync> =
            Arc::new(move |partial| on_update(convert_result(partial)));
        self.inner
            .execute(tool_call_id, params, signal, forwarded)
            .await
            .map(convert_result)
            .map_err(convert_error)
    }
}
