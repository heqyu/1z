//! 协议层核心类型：文本/思考/图片/工具调用内容块、消息、工具、上下文、用量与流式事件。
//!
//! 这些类型是智能体循环、会话持久化与各服务商线协议之间的边界。内容块与消息
//! 的 JSON 线格式被 SQLite 会话表与后台进程 IPC 直接复用，字段名与 `serde` 标签
//! 必须保持稳定。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// 包装 JSON Schema 的新类型。工具参数结构以 `serde_json::Value` 原样透传，
/// 以便不经转换直接发往服务商。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct Schema(pub serde_json::Value);

impl Schema {
    pub fn new(value: serde_json::Value) -> Self {
        Self(value)
    }

    pub fn empty_object() -> Self {
        Self(serde_json::Value::Object(serde_json::Map::new()))
    }

    pub fn as_value(&self) -> &serde_json::Value {
        &self.0
    }

    pub fn into_value(self) -> serde_json::Value {
        self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_null()
            || (self.0.is_object() && self.0.as_object().map(|m| m.is_empty()).unwrap_or(true))
    }
}

impl From<serde_json::Value> for Schema {
    fn from(v: serde_json::Value) -> Self {
        Self(v)
    }
}

// ----------------------------------------------------------------------------
// 内容块
// ----------------------------------------------------------------------------

/// 文本内容块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    /// 序列化为 `"type": "text"` 的判别字段。`default` 让 `Content` 这个带标签
    /// 的枚举消费掉 `type` 后仍能恢复该字段。
    #[serde(default, rename = "type")]
    pub kind: TextContentType,
    pub text: String,
    /// 服务商消息元数据签名。OpenAI Responses 的遗留 ID 或 V1 JSON。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

/// 文本块 `type` 标记。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextContentType;
impl Serialize for TextContentType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("text")
    }
}
impl<'de> Deserialize<'de> for TextContentType {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "text" {
            return Err(serde::de::Error::custom(format!(
                "expected \"text\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

/// 思考/推理内容块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    #[serde(default, rename = "type")]
    pub kind: ThinkingContentType,
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// 为真时表示安全过滤隐藏了思考正文，不透明载荷在 `thinking_signature` 中。
    #[serde(default, skip_serializing_if = "is_false")]
    pub redacted: bool,
}

/// 思考块 `type` 标记。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThinkingContentType;
impl Serialize for ThinkingContentType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("thinking")
    }
}
impl<'de> Deserialize<'de> for ThinkingContentType {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "thinking" {
            return Err(serde::de::Error::custom(format!(
                "expected \"thinking\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// 图片内容块（base64 编码）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    #[serde(default, rename = "type")]
    pub kind: ImageContentType,
    /// base64 数据。消息会在会话、循环与服务商之间克隆，单张图片体积远大于文本，
    /// 因此用 `Arc<str>` 共享。
    pub data: Arc<str>,
    pub mime_type: String,
}

/// 图片块 `type` 标记。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageContentType;
impl Serialize for ImageContentType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("image")
    }
}
impl<'de> Deserialize<'de> for ImageContentType {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "image" {
            return Err(serde::de::Error::custom(format!(
                "expected \"image\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

/// 模型发起的工具调用请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    #[serde(default, rename = "type")]
    pub kind: ToolCallType,
    pub id: String,
    pub name: String,
    /// 模型给出的参数。正常是一个 JSON 对象；部分解析恢复路径下允许其他 JSON 值。
    pub arguments: serde_json::Value,
}

impl ToolCall {
    /// 构造一个工具调用，`kind` 固定为 `toolCall`。
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: serde_json::Value) -> Self {
        Self {
            kind: ToolCallType,
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }
}

/// 工具调用块 `type` 标记。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolCallType;
impl Serialize for ToolCallType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("toolCall")
    }
}
impl<'de> Deserialize<'de> for ToolCallType {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "toolCall" {
            return Err(serde::de::Error::custom(format!(
                "expected \"toolCall\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

/// 助手侧内容块：文本、思考、图片、工具调用。按 `type` 字段做内部标签。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Content {
    Text(TextContent),
    Thinking(ThinkingContent),
    Image(ImageContent),
    ToolCall(ToolCall),
}

// 每个具体块自带 `type` 标记，这里逐个转发序列化，避免内部标签再写一次该字段。
impl Serialize for Content {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(block) => block.serialize(serializer),
            Self::Thinking(block) => block.serialize(serializer),
            Self::Image(block) => block.serialize(serializer),
            Self::ToolCall(block) => block.serialize(serializer),
        }
    }
}

impl Content {
    pub fn text<S: Into<String>>(s: S) -> Self {
        Content::Text(TextContent {
            kind: TextContentType,
            text: s.into(),
            text_signature: None,
        })
    }

    pub fn thinking<S: Into<String>>(s: S) -> Self {
        Content::Thinking(ThinkingContent {
            kind: ThinkingContentType,
            thinking: s.into(),
            thinking_signature: None,
            redacted: false,
        })
    }

    pub fn tool_call<I: Into<String>, N: Into<String>>(
        id: I,
        name: N,
        arguments: serde_json::Value,
    ) -> Self {
        Content::ToolCall(ToolCall::new(id, name, arguments))
    }

    /// 拼接所有文本块的正文，丢弃思考、工具调用与图片块。
    pub fn text_only(content: &[Content], sep: &str) -> String {
        content
            .iter()
            .filter_map(|c| match c {
                Content::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(sep)
    }
}

// ----------------------------------------------------------------------------
// 用量与费用
// ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostRates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostTier {
    #[serde(flatten)]
    pub rates: ModelCostRates,
    pub input_tokens_above: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    #[serde(flatten)]
    pub rates: ModelCostRates,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ModelCostTier>,
}

/// 单次请求的用量与费用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total_tokens: i64,
    pub cost: UsageCost,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
}

impl Usage {
    pub fn zero() -> Self {
        Self {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 0,
            cost: UsageCost::default(),
        }
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.total_tokens += other.total_tokens;
        self.cost.input += other.cost.input;
        self.cost.output += other.cost.output;
        self.cost.cache_read += other.cost.cache_read;
        self.cost.cache_write += other.cost.cache_write;
        self.cost.total += other.cost.total;
    }

    /// 上下文占用 token 数：`total_tokens` 为正时取它，否则四项求和。
    pub fn context_tokens(&self) -> i64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.input + self.output + self.cache_read + self.cache_write
        }
    }
}

// ----------------------------------------------------------------------------
// 停止原因、协议与推理级别
// ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopReason {
    Pending,
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Pending => "pending",
            StopReason::Stop => "stop",
            StopReason::Length => "length",
            StopReason::ToolUse => "toolUse",
            StopReason::Error => "error",
            StopReason::Aborted => "aborted",
        }
    }
}

/// 支持的线协议。字符串回退 `Other` 用于自定义协议名。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Api {
    OpenaiCompletions,
    OpenaiResponses,
    OpenaiCodexResponses,
    AnthropicMessages,
    Faux,
    Other(String),
}

impl Api {
    pub fn as_str(&self) -> &str {
        match self {
            Api::OpenaiCompletions => "openai-completions",
            Api::OpenaiResponses => "openai-responses",
            Api::OpenaiCodexResponses => "openai-codex-responses",
            Api::AnthropicMessages => "anthropic-messages",
            Api::Faux => "faux",
            Api::Other(s) => s.as_str(),
        }
    }
}

impl Serialize for Api {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Api {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.as_str() {
            "openai-completions" => Api::OpenaiCompletions,
            "openai-responses" => Api::OpenaiResponses,
            "openai-codex-responses" => Api::OpenaiCodexResponses,
            "anthropic-messages" => Api::AnthropicMessages,
            "faux" => Api::Faux,
            other => Api::Other(other.to_string()),
        })
    }
}

/// 服务商标识。保持开放字符串，以容忍用户自定义服务商。
pub type ProviderId = String;

/// 模型接受的输入模态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputModality {
    Text,
    Image,
}

/// 标准推理级别，或服务商声明的自定义标签。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ThinkingLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Provider(ProviderThinkingLabel),
}

/// 内联 64 字节 UTF-8 标签。私有字段把经过校验的长度与字节放在一起。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderThinkingLabel {
    bytes: [u8; 64],
    len: u8,
}

impl ProviderThinkingLabel {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("validated UTF-8 label")
    }
}

impl std::fmt::Debug for ProviderThinkingLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl ThinkingLevel {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Provider(label) => label.as_str(),
        }
    }

    /// 解析非空且不超过 64 UTF-8 字节、不含空白或控制字符的标签。
    pub fn parse(label: &str) -> Option<Self> {
        Some(match label {
            "off" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::Xhigh,
            "max" => Self::Max,
            _ => {
                let mut bytes = [0; 64];
                if label.is_empty() || label.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return None;
                }
                bytes
                    .get_mut(..label.len())?
                    .copy_from_slice(label.as_bytes());
                Self::Provider(ProviderThinkingLabel {
                    bytes,
                    len: label.len() as u8,
                })
            }
        })
    }
}

impl Serialize for ThinkingLevel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ThinkingLevel {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let label = String::deserialize(deserializer)?;
        Self::parse(&label).ok_or_else(|| serde::de::Error::custom("invalid thinking level label"))
    }
}

/// 把平台推理级别映射到服务商取值；`None` 表示该级别不可用。
pub type ThinkingLevelMap = BTreeMap<ThinkingLevel, Option<String>>;

/// 预算制推理模型的各档 token 预算。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<u64>,
}

// ----------------------------------------------------------------------------
// 消息
// ----------------------------------------------------------------------------

/// 用户内容既可以是纯字符串，也可以是文本/图片块列表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<Content>),
}

impl UserContent {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            UserContent::Text(s) => Some(s),
            UserContent::Blocks(_) => None,
        }
    }
}

impl From<String> for UserContent {
    fn from(s: String) -> Self {
        UserContent::Text(s)
    }
}

impl From<&str> for UserContent {
    fn from(s: &str) -> Self {
        UserContent::Text(s.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    #[serde(rename = "role")]
    pub role: UserRole,
    pub content: UserContent,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserRole;
impl Serialize for UserRole {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("user")
    }
}
impl<'de> Deserialize<'de> for UserRole {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "user" {
            return Err(serde::de::Error::custom(format!(
                "expected \"user\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

impl UserMessage {
    pub fn new(content: impl Into<UserContent>, timestamp: i64) -> Self {
        Self {
            role: UserRole,
            content: content.into(),
            timestamp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    #[serde(rename = "role")]
    pub role: ToolResultRole,
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<Content>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    /// 工具自身报告的用量（例如子智能体汇总的模型用量）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub is_error: bool,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolResultRole;
impl Serialize for ToolResultRole {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("toolResult")
    }
}
impl<'de> Deserialize<'de> for ToolResultRole {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "toolResult" {
            return Err(serde::de::Error::custom(format!(
                "expected \"toolResult\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

/// 助手消息。映射器在流式过程中逐事件推进它，结束后作为终态消息发出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    #[serde(rename = "role")]
    pub role: AssistantRole,
    pub content: Vec<Content>,
    pub api: Api,
    pub provider: ProviderId,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssistantRole;
impl Serialize for AssistantRole {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("assistant")
    }
}
impl<'de> Deserialize<'de> for AssistantRole {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "assistant" {
            return Err(serde::de::Error::custom(format!(
                "expected \"assistant\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

impl AssistantMessage {
    /// 构造一条内容为空、用量为零、停止原因为 `Pending` 的助手消息。
    pub fn empty(
        api: Api,
        provider: impl Into<String>,
        model: impl Into<String>,
        timestamp: i64,
    ) -> Self {
        Self {
            role: AssistantRole,
            content: Vec::new(),
            api,
            provider: provider.into(),
            model: model.into(),
            response_model: None,
            response_id: None,
            usage: Usage::zero(),
            stop_reason: StopReason::Pending,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp,
        }
    }

    /// 构造一条错误或中止终态消息。
    pub fn terminal(
        api: Api,
        provider: impl Into<String>,
        model: impl Into<String>,
        stop_reason: StopReason,
        error_message: impl Into<String>,
        timestamp: i64,
    ) -> Self {
        Self {
            role: AssistantRole,
            content: Vec::new(),
            api,
            provider: provider.into(),
            model: model.into(),
            response_model: None,
            response_id: None,
            usage: Usage::zero(),
            stop_reason,
            error_message: Some(error_message.into()),
            raw_stop_reason: None,
            end_turn: None,
            timestamp,
        }
    }
}

/// 面向服务商的统一消息枚举。具体结构体保留 `role` 字段，因此先解出 `role`
/// 标签，再把整个对象交给对应结构体反序列化。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    User(UserMessage),
    Assistant(Box<AssistantMessage>),
    ToolResult(Box<ToolResultMessage>),
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let role = value
            .get("role")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| serde::de::Error::missing_field("role"))?;
        match role {
            "user" => serde_json::from_value(value)
                .map(Message::User)
                .map_err(serde::de::Error::custom),
            "assistant" => serde_json::from_value(value)
                .map(|message| Message::Assistant(Box::new(message)))
                .map_err(serde::de::Error::custom),
            "toolResult" => serde_json::from_value(value)
                .map(|message| Message::ToolResult(Box::new(message)))
                .map_err(serde::de::Error::custom),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["user", "assistant", "toolResult"],
            )),
        }
    }
}

impl From<UserMessage> for Message {
    fn from(m: UserMessage) -> Self {
        Message::User(m)
    }
}
impl From<AssistantMessage> for Message {
    fn from(m: AssistantMessage) -> Self {
        Message::Assistant(Box::new(m))
    }
}
impl From<ToolResultMessage> for Message {
    fn from(m: ToolResultMessage) -> Self {
        Message::ToolResult(Box::new(m))
    }
}

// ----------------------------------------------------------------------------
// 工具与上下文
// ----------------------------------------------------------------------------

/// 工具定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Schema,
}

/// 交给服务商流式调用的上下文。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
}

impl Context {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            system_prompt: None,
            messages,
            tools: Vec::new(),
        }
    }
}

// ----------------------------------------------------------------------------
// 流式事件
// ----------------------------------------------------------------------------

/// 服务商发出的事件序列：先发一次 `Start`，随后每个内容块发出
/// `{Start, Delta*, End}` 三元组，最后以一个终态 `Done` 或 `Error` 收尾。
///
/// 每个非终态事件携带在途 `AssistantMessage` 的 `Arc` 快照，订阅方据此实时渲染。
#[derive(Debug, Clone, PartialEq)]
pub enum AssistantMessageEvent {
    Start {
        partial: Arc<AssistantMessage>,
    },
    TextStart {
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    TextDelta {
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    TextEnd {
        content_index: usize,
        content: String,
        partial: Arc<AssistantMessage>,
    },
    ThinkingStart {
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
        partial: Arc<AssistantMessage>,
    },
    ToolCallStart {
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,
        partial: Arc<AssistantMessage>,
    },
    Done {
        reason: DoneReason,
        message: AssistantMessage,
    },
    Error {
        reason: ErrorReason,
        error: AssistantMessage,
    },
}

/// `Done` 事件的终态原因，是 `StopReason` 的成功子集。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DoneReason {
    Stop,
    Length,
    ToolUse,
}

impl DoneReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DoneReason::Stop => "stop",
            DoneReason::Length => "length",
            DoneReason::ToolUse => "toolUse",
        }
    }
}

impl From<DoneReason> for StopReason {
    fn from(r: DoneReason) -> Self {
        match r {
            DoneReason::Stop => StopReason::Stop,
            DoneReason::Length => StopReason::Length,
            DoneReason::ToolUse => StopReason::ToolUse,
        }
    }
}

/// `Error` 事件的终态原因，是 `StopReason` 的失败子集。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorReason {
    Aborted,
    Error,
}

impl ErrorReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorReason::Aborted => "aborted",
            ErrorReason::Error => "error",
        }
    }
}

impl From<ErrorReason> for StopReason {
    fn from(r: ErrorReason) -> Self {
        match r {
            ErrorReason::Aborted => StopReason::Aborted,
            ErrorReason::Error => StopReason::Error,
        }
    }
}

impl AssistantMessageEvent {
    /// 事件类型标签。
    pub fn type_tag(&self) -> &'static str {
        match self {
            AssistantMessageEvent::Start { .. } => "start",
            AssistantMessageEvent::TextStart { .. } => "text_start",
            AssistantMessageEvent::TextDelta { .. } => "text_delta",
            AssistantMessageEvent::TextEnd { .. } => "text_end",
            AssistantMessageEvent::ThinkingStart { .. } => "thinking_start",
            AssistantMessageEvent::ThinkingDelta { .. } => "thinking_delta",
            AssistantMessageEvent::ThinkingEnd { .. } => "thinking_end",
            AssistantMessageEvent::ToolCallStart { .. } => "toolcall_start",
            AssistantMessageEvent::ToolCallDelta { .. } => "toolcall_delta",
            AssistantMessageEvent::ToolCallEnd { .. } => "toolcall_end",
            AssistantMessageEvent::Done { .. } => "done",
            AssistantMessageEvent::Error { .. } => "error",
        }
    }

    /// 是否为终态事件。
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
        )
    }

    /// 取事件携带的消息快照；终态事件返回终态消息本身。
    pub fn partial(&self) -> &AssistantMessage {
        match self {
            AssistantMessageEvent::Start { partial }
            | AssistantMessageEvent::TextStart { partial, .. }
            | AssistantMessageEvent::TextDelta { partial, .. }
            | AssistantMessageEvent::TextEnd { partial, .. }
            | AssistantMessageEvent::ThinkingStart { partial, .. }
            | AssistantMessageEvent::ThinkingDelta { partial, .. }
            | AssistantMessageEvent::ThinkingEnd { partial, .. }
            | AssistantMessageEvent::ToolCallStart { partial, .. }
            | AssistantMessageEvent::ToolCallDelta { partial, .. }
            | AssistantMessageEvent::ToolCallEnd { partial, .. } => partial,
            AssistantMessageEvent::Done { message, .. } => message,
            AssistantMessageEvent::Error { error, .. } => error,
        }
    }

    /// 事件在内存中的载荷字节数，用于队列预算统计，不触发序列化或额外分配。
    pub fn accounted_payload_bytes(&self) -> usize {
        let extra = match self {
            Self::TextDelta { delta, .. }
            | Self::ThinkingDelta { delta, .. }
            | Self::ToolCallDelta { delta, .. } => delta.len(),
            Self::TextEnd { content, .. } | Self::ThinkingEnd { content, .. } => content.len(),
            Self::ToolCallEnd { tool_call, .. } => tool_payload_bytes(tool_call),
            _ => 0,
        };
        std::mem::size_of::<Self>() + message_payload_bytes(self.partial()) + extra
    }
}

fn json_payload_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    std::mem::size_of::<Value>()
        + match value {
            Value::String(s) => s.len(),
            Value::Array(values) => values.iter().map(json_payload_bytes).sum(),
            Value::Object(values) => values
                .iter()
                .map(|(k, v)| k.len() + json_payload_bytes(v))
                .sum(),
            _ => 0,
        }
}

fn tool_payload_bytes(tool: &ToolCall) -> usize {
    tool.id.len() + tool.name.len() + json_payload_bytes(&tool.arguments)
}

fn message_payload_bytes(message: &AssistantMessage) -> usize {
    let mut bytes = std::mem::size_of::<AssistantMessage>()
        + message.api.as_str().len()
        + message.provider.len()
        + message.model.len();
    for value in [
        &message.response_model,
        &message.response_id,
        &message.error_message,
        &message.raw_stop_reason,
    ] {
        bytes += value.as_ref().map_or(0, String::len);
    }
    for content in &message.content {
        bytes += std::mem::size_of::<Content>()
            + match content {
                Content::Text(text) => {
                    text.text.len() + text.text_signature.as_ref().map_or(0, String::len)
                }
                Content::Thinking(thinking) => {
                    thinking.thinking.len()
                        + thinking.thinking_signature.as_ref().map_or(0, String::len)
                }
                Content::Image(image) => image.data.len() + image.mime_type.len(),
                Content::ToolCall(tool) => tool_payload_bytes(tool),
            };
    }
    bytes
}

// 事件序列化以 `type` 标签匹配线协议。
impl Serialize for AssistantMessageEvent {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let tag = self.type_tag();
        match self {
            AssistantMessageEvent::Start { partial } => {
                let mut m = s.serialize_map(Some(2))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("partial", &**partial)?;
                m.end()
            }
            AssistantMessageEvent::TextStart {
                content_index,
                partial,
            }
            | AssistantMessageEvent::ThinkingStart {
                content_index,
                partial,
            }
            | AssistantMessageEvent::ToolCallStart {
                content_index,
                partial,
            } => {
                let mut m = s.serialize_map(Some(3))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("contentIndex", content_index)?;
                m.serialize_entry("partial", &**partial)?;
                m.end()
            }
            AssistantMessageEvent::TextDelta {
                content_index,
                delta,
                partial,
            }
            | AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta,
                partial,
            }
            | AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                partial,
            } => {
                let mut m = s.serialize_map(Some(4))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("contentIndex", content_index)?;
                m.serialize_entry("delta", delta)?;
                m.serialize_entry("partial", &**partial)?;
                m.end()
            }
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                partial,
            }
            | AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                partial,
            } => {
                let mut m = s.serialize_map(Some(4))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("contentIndex", content_index)?;
                m.serialize_entry("content", content)?;
                m.serialize_entry("partial", &**partial)?;
                m.end()
            }
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                partial,
            } => {
                let mut m = s.serialize_map(Some(4))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("contentIndex", content_index)?;
                m.serialize_entry("toolCall", tool_call)?;
                m.serialize_entry("partial", &**partial)?;
                m.end()
            }
            AssistantMessageEvent::Done { reason, message } => {
                let mut m = s.serialize_map(Some(3))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("reason", reason.as_str())?;
                m.serialize_entry("message", message)?;
                m.end()
            }
            AssistantMessageEvent::Error { reason, error } => {
                let mut m = s.serialize_map(Some(3))?;
                m.serialize_entry("type", tag)?;
                m.serialize_entry("reason", reason.as_str())?;
                m.serialize_entry("error", error)?;
                m.end()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_round_trips_with_type_tag() {
        let blocks = vec![
            Content::text("hello"),
            Content::thinking("plan"),
            Content::tool_call("call-1", "read", json!({"path": "a"})),
        ];
        let value = serde_json::to_value(&blocks).unwrap();
        assert_eq!(value[0]["type"], json!("text"));
        assert_eq!(value[1]["type"], json!("thinking"));
        assert_eq!(value[2]["type"], json!("toolCall"));
        let decoded: Vec<Content> = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, blocks);
    }

    #[test]
    fn message_round_trips_by_role() {
        let messages = vec![
            Message::User(UserMessage::new("hi", 1)),
            Message::Assistant(Box::new(AssistantMessage::empty(
                Api::AnthropicMessages,
                "anthropic",
                "m",
                2,
            ))),
            Message::ToolResult(Box::new(ToolResultMessage {
                role: ToolResultRole,
                tool_call_id: "c".into(),
                tool_name: "t".into(),
                content: vec![Content::text("ok")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
            })),
        ];
        let value = serde_json::to_value(&messages).unwrap();
        assert_eq!(value[0]["role"], json!("user"));
        assert_eq!(value[1]["role"], json!("assistant"));
        assert_eq!(value[2]["role"], json!("toolResult"));
        let decoded: Vec<Message> = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, messages);
    }

    #[test]
    fn thinking_labels_round_trip_as_strings_and_map_keys() {
        let longest = "深".repeat(21) + "!";
        for label in ["medium", "ultra", "Persistent", &longest] {
            let level = ThinkingLevel::parse(label).unwrap();
            assert_eq!(level.as_str(), label);
            let value = serde_json::json!({(label): label});
            let map: ThinkingLevelMap = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(map[&level].as_deref(), Some(label));
            assert_eq!(serde_json::to_value(map).unwrap(), value);
        }
        for invalid in ["", "two words", "off\n", "x\0y", &(longest + "!")] {
            assert!(ThinkingLevel::parse(invalid).is_none());
        }
    }

    #[test]
    fn usage_context_tokens_prefers_total_then_sum() {
        let mut usage = Usage::zero();
        usage.input = 10;
        usage.output = 5;
        assert_eq!(usage.context_tokens(), 15);
        usage.total_tokens = 100;
        assert_eq!(usage.context_tokens(), 100);
    }

    #[test]
    fn stop_reason_as_str_matches_wire_expectations() {
        assert_eq!(StopReason::ToolUse.as_str(), "toolUse");
        assert_eq!(
            serde_json::to_value(StopReason::ToolUse).unwrap(),
            json!("tooluse")
        );
    }
}
