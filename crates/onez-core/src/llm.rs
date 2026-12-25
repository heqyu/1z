//! 原生 LLM 协议层：统一消息类型、事件流、错误分类、工具参数校验与四条 HTTP 协议实现。
//!
//! 模块划分：
//! - [`types`]：消息、内容块、用量与流式事件等协议无关契约
//! - [`model`]：模型条目与协议兼容配置
//! - [`error`]：`AiError` 与重试分类
//! - [`event_stream`]：单生产者单消费者的助手事件流
//! - [`provider`]：`Provider` trait 与流式调用选项
//! - [`http`]：代理解析与连接池空闲超时
//! - [`schema`]：工具参数校验与线协议 schema 投影
//! - [`providers`]：Anthropic / OpenAI Completions / OpenAI Responses 与 Faux 替身

pub mod cost;
pub mod error;
pub mod event_stream;
pub mod http;
pub mod json_parse;
pub mod model;
pub mod provider;
pub(crate) mod redact;
pub mod providers;
pub mod request;
pub mod retry;
pub mod schema;
pub mod sse;
pub mod strict_schema;
pub mod types;

pub use error::AiError;
pub use event_stream::{AssistantMessageEventStream, AssistantMessageEventStreamProducer};
pub use model::Model;
pub use provider::{
    CacheRetention, Provider, SimpleStreamOptions, DEFAULT_LLM_API_TIMEOUT,
    DEFAULT_STREAM_IDLE_TIMEOUT,
};
pub use schema::validate_tool_arguments;
pub use types::{
    Api, AssistantMessage, AssistantMessageEvent, Content, Context, DoneReason, ErrorReason,
    ImageContent, InputModality, Message, ModelCost, ModelCostRates, ModelCostTier, Schema,
    StopReason, TextContent, ThinkingBudgets, ThinkingContent, ThinkingLevel, ThinkingLevelMap,
    Tool, ToolCall, ToolCallType, ToolResultMessage, ToolResultRole, Usage, UsageCost, UserContent,
    UserMessage,
};
