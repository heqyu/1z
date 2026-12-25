//! 模型条目与协议兼容配置；决定请求如何按服务商差异裁剪。

use crate::llm::types::{
    Api, InputModality, ModelCost, ProviderId, ThinkingLevel, ThinkingLevelMap,
};
use serde::{Deserialize, Serialize};

/// Anthropic Messages 协议的兼容开关。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct AnthropicMessagesCompat {
    /// 默认 `true`。
    pub supports_eager_tool_input_streaming: Option<bool>,
    /// 默认 `true`。
    pub supports_long_cache_retention: Option<bool>,
    /// 默认 `false`。
    pub send_session_affinity_headers: Option<bool>,
    /// 默认 `true`。
    pub supports_cache_control_on_tools: Option<bool>,
    /// 默认 `true`。
    pub supports_temperature: Option<bool>,
    /// 默认 `false`。
    pub force_adaptive_thinking: Option<bool>,
    /// 默认 `false`。
    pub allow_empty_signature: Option<bool>,
    /// 默认 `false`。
    pub supports_strict_tools: Option<bool>,
}

impl AnthropicMessagesCompat {
    pub fn eager_tool_input_streaming(&self) -> bool {
        self.supports_eager_tool_input_streaming.unwrap_or(true)
    }
    pub fn long_cache_retention(&self) -> bool {
        self.supports_long_cache_retention.unwrap_or(true)
    }
    pub fn cache_control_on_tools(&self) -> bool {
        self.supports_cache_control_on_tools.unwrap_or(true)
    }
    pub fn temperature(&self) -> bool {
        self.supports_temperature.unwrap_or(true)
    }
    pub fn adaptive_thinking(&self) -> bool {
        self.force_adaptive_thinking.unwrap_or(false)
    }
    pub fn empty_signature(&self) -> bool {
        self.allow_empty_signature.unwrap_or(false)
    }
    pub fn strict_tools(&self) -> bool {
        self.supports_strict_tools.unwrap_or(false)
    }
}

/// 下一次请求是否会携带模型自身先前的推理内容回放。
///
/// 当推理会被回放时，提示词不应再声称“推理不会带入下一轮”。
/// - `openai-completions`：仅在 `requiresThinkingAsText` 或 `requiresReasoningContent` 开启时回放。
/// - `openai-responses` / `openai-codex-responses` / `anthropic-messages`：会回放。
/// - 其余：推理被丢弃。
pub fn prior_reasoning_is_replayed(model: &Model) -> bool {
    match model.api {
        Api::OpenaiCompletions => matches!(
            model.compat.as_ref(),
            Some(StreamingProtocolCompat::OpenaiCompletions(compat))
                if compat.requires_thinking_as_text == Some(true)
                    || compat.requires_reasoning_content == Some(true)
        ),
        Api::OpenaiResponses | Api::OpenaiCodexResponses => true,
        Api::AnthropicMessages => true,
        _ => false,
    }
}

/// OpenAI Chat Completions 协议的兼容开关。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenaiCompletionsCompat {
    pub supports_store: Option<bool>,
    pub supports_developer_role: Option<bool>,
    pub supports_reasoning_effort: Option<bool>,
    pub supports_usage_in_streaming: Option<bool>,
    pub supports_finish_reason: Option<bool>,
    pub max_tokens_field: Option<MaxTokensField>,
    pub requires_tool_result_name: Option<bool>,
    pub requires_assistant_after_tool_result: Option<bool>,
    pub requires_thinking_as_text: Option<bool>,
    /// 是否在助手消息顶层 `reasoning_content` 字段回放历史思考。
    #[serde(alias = "requiresReasoningContentOnAssistantMessages")]
    pub requires_reasoning_content: Option<bool>,
    /// 思考请求格式。未设置时沿用 OpenAI 请求形态。
    pub thinking_format: Option<OpenaiThinkingFormat>,
    /// 端点是否把隐藏推理 token 计入同一个 `max_tokens` 预算。
    pub reasoning_counts_toward_max_tokens: Option<bool>,
    pub supports_strict_mode: Option<bool>,
    pub send_session_affinity_headers: Option<bool>,
    pub supports_long_cache_retention: Option<bool>,
}

/// OpenAI 兼容端点的思考请求格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenaiThinkingFormat {
    /// 按能力发送 `reasoning_effort`。
    Openai,
    /// 额外发送 `thinking: { type: "enabled" | "disabled" }`。
    Deepseek,
}

/// 输出上限字段名称。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxCompletionTokens,
    MaxTokens,
}

/// OpenAI Responses 协议的兼容开关。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenaiResponsesCompat {
    pub supports_developer_role: Option<bool>,
    pub supports_long_cache_retention: Option<bool>,
    pub supports_strict_mode: Option<bool>,
}

/// 按协议区分的兼容配置块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum StreamingProtocolCompat {
    AnthropicMessages(AnthropicMessagesCompat),
    OpenaiCompletions(OpenaiCompletionsCompat),
    OpenaiResponses(OpenaiResponsesCompat),
    /// 自定义未知协议的透传配置。
    Other(serde_json::Value),
    /// 未配置（默认）。
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub provider: ProviderId,
    pub base_url: String,
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    /// 按选择顺序声明的服务商原生推理档位，第一项为回退档。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_thinking_levels: Option<Vec<ThinkingLevel>>,
    pub input: Vec<InputModality>,
    pub cost: ModelCost,
    /// 是否显式配置过价格（包含刻意设为免费的情况）。
    #[serde(default)]
    pub cost_configured: bool,
    pub context_window: u64,
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<StreamingProtocolCompat>,
}

impl Model {
    /// 构造最小模型条目：价格与窗口为空。
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        api: Api,
        provider: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api,
            provider: provider.into(),
            base_url: base_url.into(),
            reasoning: false,
            thinking_level_map: None,
            supported_thinking_levels: None,
            input: vec![InputModality::Text],
            cost: ModelCost::default(),
            cost_configured: false,
            context_window: 0,
            max_tokens: 0,
            sampling_params: None,
            headers: None,
            compat: None,
        }
    }

    /// 显式的零费率与内置非零费率都算作已知价格。
    pub fn has_pricing(&self) -> bool {
        self.cost_configured || self.cost != ModelCost::default()
    }

    /// 非推理模型只提供 `off`；推理模型按声明顺序给出支持的档位，
    /// 未声明时由 `thinking_level_map` 决定标准档位。
    pub fn supported_thinking_levels(&self) -> Vec<ThinkingLevel> {
        use crate::llm::types::ThinkingLevel::*;
        if !self.reasoning {
            return vec![Off];
        }
        if let Some(declared) = &self.supported_thinking_levels {
            let budget_only = self.api == Api::AnthropicMessages
                && !matches!(
                    &self.compat,
                    Some(StreamingProtocolCompat::AnthropicMessages(c)) if c.adaptive_thinking()
                );
            let mut levels = Vec::new();
            for &level in declared {
                if budget_only && matches!(level, Provider(_)) {
                    continue;
                }
                if !levels.contains(&level) {
                    levels.push(level);
                }
            }
            if levels.is_empty() {
                levels.push(Off);
            }
            return levels;
        }
        let map = self.thinking_level_map.as_ref();
        let supported = |lvl: ThinkingLevel| -> bool {
            match map.and_then(|m| m.get(&lvl)) {
                Some(None) => false,
                Some(Some(_)) => true,
                None => true,
            }
        };
        let mut levels = vec![Off, Minimal, Low, Medium, High];
        if matches!(map.and_then(|m| m.get(&Xhigh)), Some(Some(_))) {
            levels.push(Xhigh);
        }
        if matches!(map.and_then(|m| m.get(&Max)), Some(Some(_))) {
            levels.push(Max);
        }
        levels.retain(|&lvl| supported(lvl));
        levels
    }

    /// 显式档位列表接受精确匹配，否则回退到首项；标准档位取不高于请求的最高档，
    /// 没有则取最低档。
    pub fn clamp_thinking_level(&self, requested: ThinkingLevel) -> ThinkingLevel {
        let supported = self.supported_thinking_levels();
        if self.supported_thinking_levels.is_some() {
            return if supported.contains(&requested) {
                requested
            } else {
                supported[0]
            };
        }
        if matches!(requested, ThinkingLevel::Provider(_)) {
            return supported.first().copied().unwrap_or(ThinkingLevel::Off);
        }
        supported
            .iter()
            .rev()
            .find(|&&level| level <= requested)
            .or_else(|| supported.first())
            .copied()
            .unwrap_or(ThinkingLevel::Off)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::ThinkingLevel::*;

    #[test]
    fn declared_native_labels_preserve_order_and_override_legacy_map() {
        let mut model = Model::new("model", "Model", Api::OpenaiResponses, "test", "");
        model.reasoning = true;
        let ultra = ThinkingLevel::parse("ultra").unwrap();
        let persistent = ThinkingLevel::parse("persistent").unwrap();
        assert_eq!(model.clamp_thinking_level(ultra), Off);
        model.thinking_level_map = Some([(Low, None)].into());
        model.supported_thinking_levels = Some(vec![persistent, Low, ultra]);
        assert_eq!(model.supported_thinking_levels(), [persistent, Low, ultra]);
        assert_eq!(model.clamp_thinking_level(ultra), ultra);
        assert_eq!(model.clamp_thinking_level(Medium), persistent);
        model.supported_thinking_levels = Some(vec![ultra, Low, ultra]);
        assert_eq!(model.supported_thinking_levels(), [ultra, Low]);
        model.supported_thinking_levels = Some(vec![]);
        assert_eq!(model.supported_thinking_levels(), [Off]);
        model.supported_thinking_levels = Some(vec![persistent]);
        model.reasoning = false;
        assert_eq!(model.supported_thinking_levels(), [Off]);
        assert_eq!(model.clamp_thinking_level(persistent), Off);
    }

    #[test]
    fn thinking_levels_follow_reasoning_capability_and_model_map() {
        let mut model = Model::new("model", "Model", Api::OpenaiResponses, "test", "");
        assert_eq!(model.supported_thinking_levels(), [Off]);
        model.reasoning = true;
        assert_eq!(
            model.supported_thinking_levels(),
            [Off, Minimal, Low, Medium, High]
        );
        model.thinking_level_map =
            Some([(Off, None), (High, None), (Xhigh, Some("xhigh".into()))].into());
        assert_eq!(
            model.supported_thinking_levels(),
            [Minimal, Low, Medium, Xhigh]
        );
        assert_eq!(model.clamp_thinking_level(High), Medium);
        assert_eq!(model.clamp_thinking_level(Off), Minimal);
        model.reasoning = false;
        assert_eq!(model.supported_thinking_levels(), [Off]);
        assert_eq!(model.clamp_thinking_level(Xhigh), Off);
    }

    #[test]
    fn prior_reasoning_is_replayed_by_protocol_and_compat() {
        let mut anthropic = Model::new("m", "M", Api::AnthropicMessages, "p", "");
        assert!(prior_reasoning_is_replayed(&anthropic));
        let responses = Model::new("m", "M", Api::OpenaiResponses, "p", "");
        assert!(prior_reasoning_is_replayed(&responses));
        let codex = Model::new("m", "M", Api::OpenaiCodexResponses, "p", "");
        assert!(prior_reasoning_is_replayed(&codex));
        let mut completions = Model::new("m", "M", Api::OpenaiCompletions, "p", "");
        assert!(!prior_reasoning_is_replayed(&completions));
        completions.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
            OpenaiCompletionsCompat {
                requires_reasoning_content: Some(true),
                ..Default::default()
            },
        ));
        assert!(prior_reasoning_is_replayed(&completions));
        anthropic.reasoning = true;
        assert!(prior_reasoning_is_replayed(&anthropic));
    }
}
