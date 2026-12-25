//! 各服务商协议实现与共享策略。
//!
//! 共享部分包括推理级别到平台取值的映射，以及流式增量批刷新阈值。
//! 批刷新阈值说明：每个 `AssistantMessageEvent` 都携带完整的 `partial` 快照，
//! 若每个线路增量都立刻发事件，长输出的拷贝代价随消息长度呈平方级增长。
//! 按字节数或时间窗口批刷新，只在块边界强制冲刷，不改变最终消息与增量拼接结果。

pub use crate::llm::providers::anthropic::AnthropicProvider;
pub use crate::llm::providers::faux::{
    FauxBlock, FauxContent, FauxProvider, FauxScript, FauxStep, faux_assistant_message,
    faux_text, faux_thinking, faux_tool_call,
};
pub use crate::llm::providers::openai_completions::OpenAiCompletionsProvider;
pub use crate::llm::providers::openai_responses::OpenAiResponsesProvider;

pub mod anthropic;
pub mod faux;
pub mod openai_completions;
pub mod openai_responses;

/// 触发一次批量文本/思考增量刷新的字节数。
pub(crate) const DELTA_FLUSH_BYTES: usize = 64;

/// 增量最长滞留在缓冲区的时间。
pub(crate) const DELTA_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(40);

/// 解析本次请求实际使用的推理级别：模型声明了显式档位或请求为服务商自定义标签时
/// 走钳制，否则原样透传。
pub(crate) fn request_reasoning_level(
    model: &crate::llm::model::Model,
    requested: crate::llm::types::ThinkingLevel,
) -> crate::llm::types::ThinkingLevel {
    if model.supported_thinking_levels.is_some()
        || matches!(requested, crate::llm::types::ThinkingLevel::Provider(_))
    {
        model.clamp_thinking_level(requested)
    } else {
        requested
    }
}

/// 把平台推理级别映射为 OpenAI 系协议的 `effort` 取值。
///
/// 显式的 per-level 映射优先，它允许把 `Off` 映射为 `"none"`，也允许把平台
/// 自定义标签翻译成服务商取值；没有映射时才按默认表回落。
pub(crate) fn openai_reasoning_effort(
    model: &crate::llm::model::Model,
    level: crate::llm::types::ThinkingLevel,
) -> Option<&str> {
    use crate::llm::types::ThinkingLevel::*;
    if let Some(mapped) = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(&level))
    {
        return mapped.as_deref();
    }
    if level == Off {
        return None;
    }
    if let Some(declared) = &model.supported_thinking_levels {
        return declared
            .iter()
            .find(|&&offered| offered == level)
            .map(crate::llm::types::ThinkingLevel::as_str);
    }
    match level {
        Off | Provider(_) => None,
        Minimal => Some("minimal"),
        Low => Some("low"),
        Medium => Some("medium"),
        High | Xhigh | Max => Some("high"),
    }
}

#[cfg(test)]
mod tests {
    use super::openai_reasoning_effort;
    use crate::llm::{Api, Model, ThinkingLevel, ThinkingLevelMap};

    fn codex_model() -> Model {
        let mut model = Model::new(
            "gpt-test",
            "GPT Test",
            Api::OpenaiCodexResponses,
            "openai",
            "https://example.test",
        );
        model.reasoning = true;
        model
    }

    #[test]
    fn explicit_level_map_overrides_wire_labels_and_preserves_none() {
        let mut model = codex_model();
        let off = ThinkingLevel::Off;
        let max = ThinkingLevel::Max;
        let ultra = ThinkingLevel::parse("ultra").unwrap();
        let map = ThinkingLevelMap::from([
            (off, Some("none".to_string())),
            (max, Some("max".to_string())),
            (ultra, Some("max".to_string())),
        ]);
        model.thinking_level_map = Some(map);
        model.supported_thinking_levels = Some(vec![off, max, ultra]);
        assert_eq!(openai_reasoning_effort(&model, off), Some("none"));
        assert_eq!(openai_reasoning_effort(&model, max), Some("max"));
        assert_eq!(openai_reasoning_effort(&model, ultra), Some("max"));
    }

    #[test]
    fn declared_provider_label_without_map_passes_through() {
        let mut model = codex_model();
        let persistent = ThinkingLevel::parse("persistent").unwrap();
        model.supported_thinking_levels = Some(vec![persistent]);
        assert_eq!(
            openai_reasoning_effort(&model, persistent),
            Some("persistent")
        );
    }

    #[test]
    fn off_without_a_map_still_omits_effort() {
        let mut model = codex_model();
        let max = ThinkingLevel::Max;
        model.thinking_level_map = Some(ThinkingLevelMap::from([(max, Some("max".into()))]));
        model.supported_thinking_levels = Some(vec![ThinkingLevel::Off, max]);
        assert_eq!(openai_reasoning_effort(&model, ThinkingLevel::Off), None);
    }
}
