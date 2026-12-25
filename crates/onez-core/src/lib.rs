//! 1z core: the headless agent runtime behind the 1z desktop app.
//!
//! 服务商流式层由原生 [`llm`] 模块实现；[`provider`] 负责模型目录、凭证解析与执行绑定，[`engine`]
//! 负责智能体循环，[`tools`] 提供内置文件与 Shell 工具。
//!
//! On top of those it adds what an agent IDE needs:
//! - [`config`]: app settings, provider definitions and model selection
//! - [`skills`]: user-level and project-level `SKILL.md` skills
//! - [`memory`]: user-level and project-level durable memory plus standing instructions
//! - [`prompt`]: system prompt assembly
//! - [`session`]: persisted conversations and forking from a user message
//! - [`diff`]: before/after snapshots of `write` / `edit` mutations and diff helpers
//! - [`agent`]: the run service with append-to-queue, interrupt-and-send and abort
//! - [`mode`]: work modes (blank, collab, PTC) and their per-session state
//! - [`checkpoint`]: workspace snapshots in a shadow git repository, with rollback
//! - [`markdown`]: a compact Markdown parser for rendering replies

pub mod agent;
pub mod ask_user;
pub mod checkpoint;
pub mod commands;
pub mod compact;
pub mod config;
pub mod context;
pub mod daemon;
pub mod diff;
pub mod engine;
pub mod image;
pub mod llm;
pub mod markdown;
pub mod mcp;
pub mod memory;
pub mod mode;
pub mod paths;
pub mod prompt;
pub mod provider;
pub mod request_trace;
pub mod session;
pub mod skills;
pub mod subagent;
pub mod title;
pub mod todo;
pub mod tools;
pub mod trace;
pub mod util;
pub mod workspace_badge;

pub use agent::{AgentService, RunRequest, UiEvent};
pub use config::{AppConfig, AppearancePref, ModelInfo, ProviderForm, ProviderModelForm, SessionModelConfig};
pub use context::WorkspaceContext;
pub use mode::{ModeState, WorkMode};
pub use paths::AppPaths;
pub use llm::ThinkingLevel;
pub use session::{Session, SessionStore, SessionSummary};
pub use todo::{TodoItem, TodoStatus, TodoSummary};

/// Re-exports of engine message and event types used by frontends.
pub mod types {
    pub use crate::engine::{AgentEvent, AgentMessage, AgentToolResult, TextContentOrImage};
    pub use crate::llm::types::{
        Api, AssistantMessage, Content, ImageContent, StopReason, ThinkingContent, ToolCall,
        ToolCallType, ToolResultMessage, ToolResultRole, UserContent, UserMessage,
    };
}
