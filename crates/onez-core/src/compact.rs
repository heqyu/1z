//! Conversation compaction (`/compact`): summarize the transcript into one structured checkpoint
//! message so later turns start from a small context instead of the full history.

use std::ops::Range;
use std::sync::Arc;

use rpi_agent::message::{AgentMessage, CustomMessage};
use rpi_agent::ConvertToLlm;
use rpi_ai::provider::{CacheRetention, SimpleStreamOptions};
use rpi_ai::types::{Content, Context, Message, StopReason, UserContent, UserMessage};
use serde::{Deserialize, Serialize};

use crate::agent::RunBinding;
use crate::session::user_message_text;
use crate::util::{now_ms, truncate_chars};

/// Role tag of the persisted compaction summary message.
pub const COMPACTION_SUMMARY_ROLE: &str = "compactionSummary";

/// Role tag of the persisted session context message (workspace state at session start).
pub const SESSION_CONTEXT_ROLE: &str = "sessionContext";

/// Prefix added when the summary is projected back into a provider-facing user message.
pub const COMPACTION_CONTEXT_PREFIX: &str =
    "以下是较早对话的上下文压缩摘要。请结合后面的原始消息继续回答：";

const SUMMARIZATION_SYSTEM_PROMPT: &str = "你是一个对话上下文压缩助手。用户会给你一段编程智能体与用户的对话记录，以及可选的会话目标和额外要求。请生成一份结构化的上下文检查点摘要，让另一个模型在不查看原始记录的情况下继续工作。\n只输出摘要正文，不要添加开场白或额外说明。默认使用与对话相同的语言。务必保留精确的文件路径、函数名、命令、错误信息、用户偏好和未完成事项。";

/// Auto-compaction triggers once the estimated next request reaches this percentage of the
/// effective context budget.
pub const AUTO_COMPACT_THRESHOLD_PERCENT: u64 = 90;

/// Extra instructions passed to the summarizer on automatic compaction.
pub const AUTO_COMPACTION_INSTRUCTIONS: &str = "自动上下文压缩：当前上下文即将达到窗口上限。请完整保留任务目标、用户约束、关键决策、已完成与未完成事项、关键文件路径 / 命令 / 错误信息以及下一步计划，便于后续直接继续工作。";

/// Token count at which auto-compaction starts for `window_tokens`.
pub fn auto_compact_threshold_tokens(window_tokens: u64) -> u64 {
    window_tokens
        .saturating_mul(AUTO_COMPACT_THRESHOLD_PERCENT)
        .div_ceil(100)
}

/// Whether a context using `used_tokens` out of `window_tokens` has reached the auto-compaction
/// threshold. A zero window (unknown model capacity) never auto-compacts.
pub fn should_auto_compact(used_tokens: u64, window_tokens: u64) -> bool {
    window_tokens > 0 && used_tokens >= auto_compact_threshold_tokens(window_tokens)
}

const SUMMARY_FORMAT: &str = "摘要格式（保持简洁）：\n\n## 目标\n[用户想要完成什么；可列出多项]\n\n## 约束与偏好\n- [用户提到的约束、偏好或要求，没有则写（无）]\n\n## 进展\n### 已完成\n- [x] [已完成的工作]\n\n### 进行中\n- [ ] [当前进行中的工作]\n\n### 阻塞\n- [阻塞问题，没有则写（无）]\n\n## 关键决策\n- **[决策]**：[简要理由]\n\n## 下一步\n1. [接下来应该做什么]\n\n## 关键上下文\n- [继续工作所需的文件路径、函数名、命令、数据、示例或错误信息；没有则写（无）]";

/// Whether `message` is a persisted compaction summary.
pub fn is_compaction_summary(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::Custom(custom) if custom.role == COMPACTION_SUMMARY_ROLE)
}

/// Whether `message` is the persisted session context message.
pub fn is_session_context(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::Custom(custom) if custom.role == SESSION_CONTEXT_ROLE)
}

/// Plain text of a compaction summary message.
pub fn compaction_summary_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::Custom(custom) if custom.role == COMPACTION_SUMMARY_ROLE => {
            Content::text_only(&custom.content, "\n").trim().to_string()
        }
        _ => String::new(),
    }
}

/// Builds the persisted session context message sent as the session's first model input.
pub fn session_context_message(body: &str, timestamp: i64) -> AgentMessage {
    AgentMessage::Custom(CustomMessage::new(
        SESSION_CONTEXT_ROLE,
        vec![Content::text(body)],
        serde_json::json!({}),
        timestamp,
    ))
}

/// Plain text of a session context message.
pub fn session_context_text(message: &AgentMessage) -> Option<String> {
    match message {
        AgentMessage::Custom(custom) if custom.role == SESSION_CONTEXT_ROLE => {
            let text = Content::text_only(&custom.content, "\n").trim().to_string();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Builds the persisted compaction summary message.
pub fn compaction_summary_message(
    summary: &str,
    data: serde_json::Value,
    timestamp: i64,
) -> AgentMessage {
    AgentMessage::Custom(CustomMessage::new(
        COMPACTION_SUMMARY_ROLE,
        vec![Content::text(summary)],
        data,
        timestamp,
    ))
}

/// Index of the last compaction summary in the visible transcript, or `0` when none exists.
///
/// Provider usage from messages before this index predates the checkpoint.
pub fn active_context_start(messages: &[AgentMessage]) -> usize {
    messages
        .iter()
        .rposition(is_compaction_summary)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RetainedTurn {
    Full,
    Exchange,
    Question,
}

const MAX_RETAINED_TURNS: usize = 2;
const UNKNOWN_WINDOW_RETENTION_TOKENS: u64 = 8_000;

fn retained_turn_ranges(
    messages: &[AgentMessage],
    end: usize,
    retained: &[RetainedTurn],
) -> Vec<(Range<usize>, RetainedTurn)> {
    if retained.is_empty() {
        return Vec::new();
    }
    let mut end = end;
    let mut ranges = Vec::with_capacity(retained.len());
    for (index, kind) in messages[..end]
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, message)| matches!(message, AgentMessage::User(_)).then_some(index))
        .zip(retained.iter().rev().copied())
    {
        ranges.push((index..end, kind));
        end = index;
    }
    ranges.reverse();
    ranges
}

fn prior_retention(
    messages: &[AgentMessage],
    checkpoint: usize,
) -> Vec<(Range<usize>, RetainedTurn)> {
    let Some(AgentMessage::Custom(marker)) = messages.get(checkpoint) else {
        return Vec::new();
    };
    if marker.role != COMPACTION_SUMMARY_ROLE {
        return Vec::new();
    }
    let Some(retained) = marker.data.get("retained_turns") else {
        return Vec::new();
    };
    let Ok(retained) = Vec::<RetainedTurn>::deserialize(retained) else {
        return Vec::new();
    };
    if retained.len() > MAX_RETAINED_TURNS {
        return Vec::new();
    }
    retained_turn_ranges(messages, checkpoint, &retained)
}

fn is_standalone_answer(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::Assistant(reply)
        if !reply.content.iter().any(|part| matches!(part, Content::ToolCall(_)))
            && reply.content.iter().any(|part| matches!(part, Content::Text(text) if !text.text.trim().is_empty())))
}

fn retained_indices(
    messages: &[AgentMessage],
    turn: Range<usize>,
    kind: RetainedTurn,
) -> impl Iterator<Item = usize> + '_ {
    let question = turn.start;
    let answer = (kind == RetainedTurn::Exchange)
        .then(|| {
            turn.clone()
                .rev()
                .find(|&index| !matches!(messages[index], AgentMessage::Custom(_)))
                .filter(|&index| is_standalone_answer(&messages[index]))
        })
        .flatten();
    turn.filter(move |&index| match kind {
        RetainedTurn::Full => !is_compaction_summary(&messages[index]),
        RetainedTurn::Exchange | RetainedTurn::Question => {
            index == question || Some(index) == answer
        }
    })
}

fn active_context_order(messages: &[AgentMessage]) -> Vec<usize> {
    let context_index = messages.iter().position(is_session_context);
    let checkpoint = active_context_start(messages);
    if !messages.get(checkpoint).is_some_and(is_compaction_summary) {
        return (0..messages.len()).collect();
    }
    let leading_context = context_index
        .filter(|&index| index < checkpoint)
        .into_iter();
    leading_context
        .chain(std::iter::once(checkpoint))
        .chain(
            prior_retention(messages, checkpoint)
                .into_iter()
                .flat_map(|(range, kind)| retained_indices(messages, range, kind)),
        )
        .chain(checkpoint + 1..messages.len())
        .collect()
}

/// The latest checkpoint followed by retained original turns and messages added since it.
pub fn active_context_messages(messages: &[AgentMessage]) -> Vec<&AgentMessage> {
    active_context_order(messages)
        .into_iter()
        .map(|index| &messages[index])
        .collect()
}

/// Whether the active context contains at least one real conversation message to summarize.
pub fn has_compactable_content(messages: &[AgentMessage]) -> bool {
    let checkpoint = active_context_start(messages);
    messages[checkpoint..]
        .iter()
        .any(|message| !matches!(message, AgentMessage::Custom(_)))
        || !prior_retention(messages, checkpoint).is_empty()
}

pub(crate) struct CompactionPlan {
    summarize: Vec<usize>,
    retained: Vec<RetainedTurn>,
}

impl CompactionPlan {
    pub(crate) fn summary_messages<'a>(
        &'a self,
        messages: &'a [AgentMessage],
    ) -> impl Iterator<Item = &'a AgentMessage> {
        self.summarize.iter().map(|&index| &messages[index])
    }

    pub(crate) fn checkpoint(&self, summary: &str, auto: bool, before_tokens: u64) -> AgentMessage {
        let now = now_ms();
        compaction_summary_message(
            summary,
            serde_json::json!({
                "auto": auto,
                "compacted_at": now,
                "messages_compacted": self.summarize.len(),
                "before_tokens": before_tokens,
                "retained_turns": self.retained,
            }),
            now,
        )
    }
}

/// Prefer whole recent turns within a quarter of the window. In an oversized latest turn,
/// reserve the original question and final answer ahead of tool traffic. Leave headroom for
/// the checkpoint, new prompt, and output.
pub(crate) fn plan_compaction(
    messages: &[AgentMessage],
    window: u64,
    request_overhead: u64,
    replay_thinking: bool,
) -> Option<CompactionPlan> {
    let active = active_context_order(messages);
    let question_positions: Vec<usize> = active
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(position, &index)| {
            matches!(messages[index], AgentMessage::User(_)).then_some(position)
        })
        .take(MAX_RETAINED_TURNS)
        .collect();
    let mut retained = Vec::new();
    if let Some(&latest) = question_positions.first() {
        let hard_limit = if window == 0 {
            UNKNOWN_WINDOW_RETENTION_TOKENS
        } else {
            (window - window / 4).saturating_sub(with_fit_margin(request_overhead))
        };
        let soft_limit = if window == 0 {
            hard_limit
        } else {
            (window / 4).min(hard_limit)
        };
        let tokens = |index: usize| {
            with_fit_margin(crate::session::estimate_message_tokens_with_replay(
                &messages[index],
                replay_thinking,
            ))
        };
        let total = |range: Range<usize>| active[range].iter().copied().map(tokens).sum::<u64>();
        let inherited = prior_retention(messages, active_context_start(messages));
        let turn_kind = |position: usize| {
            inherited
                .iter()
                .find(|(range, _)| range.start == active[position])
                .map_or(RetainedTurn::Full, |(_, kind)| *kind)
        };
        let whole_turn = total(latest..active.len());
        let latest_retention = if whole_turn <= soft_limit {
            Some((turn_kind(latest), whole_turn))
        } else {
            let question_tokens = tokens(active[latest]);
            (question_tokens <= hard_limit).then(|| {
                let answer_tokens = active[latest + 1..]
                    .iter()
                    .rev()
                    .copied()
                    .find(|&index| !matches!(messages[index], AgentMessage::Custom(_)))
                    .filter(|&index| is_standalone_answer(&messages[index]))
                    .map(tokens);
                match answer_tokens {
                    Some(answer) if answer <= hard_limit - question_tokens => {
                        (RetainedTurn::Exchange, question_tokens + answer)
                    }
                    _ => (RetainedTurn::Question, question_tokens),
                }
            })
        };
        if let Some((latest_kind, latest_tokens)) = latest_retention {
            if let Some(&previous) = question_positions.get(1) {
                if total(previous..latest).saturating_add(latest_tokens) <= soft_limit {
                    retained.push(turn_kind(previous));
                }
            }
            retained.push(latest_kind);
        }
    }

    let kept: Vec<usize> = retained_turn_ranges(messages, messages.len(), &retained)
        .into_iter()
        .flat_map(|(range, kind)| retained_indices(messages, range, kind))
        .collect();
    let summarize: Vec<usize> = active
        .into_iter()
        .filter(|index| kept.binary_search(index).is_err())
        .collect();
    summarize
        .iter()
        .any(|&index| !matches!(messages[index], AgentMessage::Custom(_)))
        .then_some(CompactionPlan {
            summarize,
            retained,
        })
}

/// Whether an idle context has content to summarize after protecting the recent turns.
pub fn has_compactable_content_for(
    messages: &[AgentMessage],
    window: u64,
    overhead: u64,
    replay_thinking: bool,
) -> bool {
    plan_compaction(messages, window, overhead, replay_thinking).is_some()
}

/// Flattens the transcript into a readable text block for the summarization prompt.
pub fn serialize_conversation<'a>(messages: impl IntoIterator<Item = &'a AgentMessage>) -> String {
    let mut out = String::new();
    for message in messages {
        match message {
            AgentMessage::User(user) => {
                let text = user_message_text(user);
                let text = text.trim();
                if !text.is_empty() {
                    out.push_str("[用户]\n");
                    out.push_str(&truncate_chars(text, 8_000));
                    out.push_str("\n\n");
                }
            }
            AgentMessage::Assistant(assistant) => {
                let mut parts = Vec::new();
                for block in &assistant.content {
                    match block {
                        Content::Text(text) => {
                            let text = text.text.trim();
                            if !text.is_empty() {
                                parts.push(truncate_chars(text, 8_000));
                            }
                        }
                        Content::ToolCall(call) => {
                            let args = truncate_chars(&call.arguments.to_string(), 600);
                            parts.push(format!("工具调用 {}({args})", call.name));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    out.push_str("[助手]\n");
                    out.push_str(&parts.join("\n"));
                    out.push_str("\n\n");
                }
            }
            AgentMessage::ToolResult(result) => {
                let text = Content::text_only(&result.content, "\n");
                let text = truncate_chars(text.trim(), 2_000);
                if !text.is_empty() || result.is_error {
                    let suffix = if result.is_error { " · 失败" } else { "" };
                    out.push_str(&format!("[工具结果 {}{suffix}]\n{text}\n\n", result.tool_name));
                }
            }
            AgentMessage::Custom(custom) if custom.role == SESSION_CONTEXT_ROLE => {
                let text = Content::text_only(&custom.content, "\n").trim().to_string();
                if !text.is_empty() {
                    out.push_str("[会话上下文，固定内容]\n");
                    out.push_str(&truncate_chars(&text, 4_000));
                    out.push_str("\n\n");
                }
            }
            AgentMessage::Custom(custom) if custom.role == COMPACTION_SUMMARY_ROLE => {
                let text = compaction_summary_text(message);
                if !text.is_empty() {
                    out.push_str("[此前的上下文摘要]\n");
                    out.push_str(&truncate_chars(&text, 8_000));
                    out.push_str("\n\n");
                }
            }
            AgentMessage::Custom(_) => {}
        }
    }
    out.trim().to_string()
}

/// Builds the user prompt for the summarization request.
pub fn summary_prompt<'a>(
    messages: impl IntoIterator<Item = &'a AgentMessage>,
    goal: Option<&str>,
    instructions: Option<&str>,
) -> String {
    let mut out = String::from("请把下面的对话压缩成结构化上下文检查点摘要。若有近期原文被保留，它会在后续请求中与摘要一同提供。\n\n");
    if let Some(goal) = goal.map(str::trim).filter(|goal| !goal.is_empty()) {
        out.push_str(&format!("会话目标（必须保留在摘要中）：\n{goal}\n\n"));
    }
    if let Some(extra) = instructions.map(str::trim).filter(|extra| !extra.is_empty()) {
        out.push_str(&format!("额外要求：\n{extra}\n\n"));
    }
    out.push_str(SUMMARY_FORMAT);
    out.push_str("\n\n<conversation>\n");
    out.push_str(&serialize_conversation(messages));
    out.push_str("\n</conversation>");
    out
}

/// Asks the run's model to summarize `messages` into one structured checkpoint summary.
pub async fn summarize<'a>(
    binding: &RunBinding,
    messages: impl IntoIterator<Item = &'a AgentMessage> + Send,
    goal: Option<&str>,
    instructions: Option<&str>,
    session_id: &str,
    request_id: &str,
) -> Result<String, String> {
    let prompt = summary_prompt(messages, goal, instructions);
    let context = Context {
        system_prompt: Some(SUMMARIZATION_SYSTEM_PROMPT.to_string()),
        messages: vec![Message::User(UserMessage::new(
            UserContent::Text(prompt),
            now_ms(),
        ))],
        tools: Vec::new(),
    };
    let mut options = SimpleStreamOptions {
        cache_retention: CacheRetention::None,
        max_retries: Some(1),
        ..SimpleStreamOptions::default()
    };
    crate::request_trace::apply_request_headers(
        &mut options,
        session_id,
        request_id,
        &binding.model.id,
    );
    let stream = binding
        .provider
        .stream_simple(&binding.model, &context, &options)
        .await;
    let message = stream
        .result()
        .await
        .map_err(|err| format!("压缩摘要请求中断：{err}"))?;
    match message.stop_reason {
        StopReason::Error => Err(message
            .error_message
            .unwrap_or_else(|| "压缩摘要请求失败".to_string())),
        StopReason::Aborted => Err("压缩摘要请求已取消".to_string()),
        _ => {
            let text = Content::text_only(&message.content, "\n").trim().to_string();
            if text.is_empty() {
                Err("模型没有返回摘要内容".to_string())
            } else {
                Ok(text)
            }
        }
    }
}

/// Compresses image blocks in a user message to WebP for model input, leaving other blocks as
/// they are. The stored transcript keeps the original image for preview and opening.
fn compress_user_content_for_model(content: UserContent) -> UserContent {
    match content {
        UserContent::Text(text) => UserContent::Text(text),
        UserContent::Blocks(blocks) => UserContent::Blocks(
            blocks
                .into_iter()
                .map(|block| match block {
                    Content::Image(image) => {
                        Content::Image(crate::image::model_image_content(&image))
                    }
                    other => other,
                })
                .collect(),
        ),
    }
}

fn compress_message_for_model(message: Message) -> Message {
    match message {
        Message::User(user) => {
            let content = compress_user_content_for_model(user.content);
            Message::User(UserMessage::new(content, user.timestamp))
        }
        Message::ToolResult(mut result) => {
            result.content = result
                .content
                .into_iter()
                .map(|block| match block {
                    Content::Image(image) => {
                        Content::Image(crate::image::model_image_content(&image))
                    }
                    other => other,
                })
                .collect();
            Message::ToolResult(result)
        }
        other => other,
    }
}

/// Projects the latest checkpoint and retained messages in logical order. The checkpoint
/// becomes a user message, and image blocks are compressed to WebP for the model.
pub fn project_to_provider(messages: impl IntoIterator<Item = AgentMessage>) -> Vec<Message> {
    let messages: Vec<AgentMessage> = messages.into_iter().collect();
    let order = active_context_order(&messages);
    let mut out = Vec::with_capacity(order.len());
    let mut messages: Vec<Option<AgentMessage>> = messages.into_iter().map(Some).collect();
    let mut active = order
        .into_iter()
        .filter_map(|index| messages[index].take())
        .peekable();
    while let Some(message) = active.next() {
        match message {
            AgentMessage::User(user) => out.push(Message::User(user)),
            AgentMessage::Assistant(mut assistant) => {
                // Cancellation can leave a partial call in the last streamed assistant.
                // Match only adjacent results in this batch. Never replay a tool or invent a
                // successful result. The UI, SQLite transcript and forks keep the original.
                let mut results = std::collections::HashMap::new();
                while let Some(AgentMessage::ToolResult(result)) =
                    active.next_if(|msg| matches!(msg, AgentMessage::ToolResult(_)))
                {
                    results.entry(result.tool_call_id.clone()).or_insert(result);
                }
                let mut ordered = Vec::with_capacity(results.len());
                let original_len = assistant.content.len();
                assistant.content.retain(|block| {
                    let Content::ToolCall(call) = block else {
                        return true;
                    };
                    if call.id.is_empty() || call.name.is_empty() {
                        return false;
                    }
                    let Some(result) = results.remove(&call.id) else {
                        return false;
                    };
                    ordered.push(Message::ToolResult(result));
                    true
                });
                if ordered.is_empty()
                    && (assistant.content.len() != original_len
                        || matches!(
                            assistant.stop_reason,
                            StopReason::Aborted | StopReason::Error
                        ))
                {
                    let has_text = assistant.content.iter().any(
                        |block| matches!(block, Content::Text(text) if !text.text.trim().is_empty()),
                    );
                    if !has_text {
                        continue;
                    }
                    if assistant.stop_reason == StopReason::ToolUse {
                        assistant.stop_reason = StopReason::Stop;
                    }
                }
                out.push(Message::Assistant(assistant));
                out.extend(ordered);
            }
            AgentMessage::ToolResult(_) => {} // orphan: never cross a turn boundary
            AgentMessage::Custom(custom) if custom.role == SESSION_CONTEXT_ROLE => {
                let text = Content::text_only(&custom.content, "\n").trim().to_string();
                if !text.is_empty() {
                    out.push(Message::User(UserMessage::new(
                        UserContent::Text(text),
                        custom.timestamp,
                    )));
                }
            }
            AgentMessage::Custom(custom) if custom.role == COMPACTION_SUMMARY_ROLE => {
                let text = Content::text_only(&custom.content, "\n").trim().to_string();
                if !text.is_empty() {
                    let content = format!("{COMPACTION_CONTEXT_PREFIX}\n\n{text}");
                    out.push(Message::User(UserMessage::new(
                        UserContent::Text(content),
                        custom.timestamp,
                    )));
                }
            }
            AgentMessage::Custom(_) => {}
        }
    }
    out.into_iter().map(compress_message_for_model).collect()
}

/// Safety margin applied to client-side token estimates when fitting a request to the context
/// budget. The CJK-aware character heuristic runs ~12% below real tokenizer counts on mixed
/// code/tool JSON, so trimming targets a slightly smaller window to keep the actual request
/// inside the configured budget.
const FIT_ESTIMATE_MARGIN_PERCENT: u64 = 115;

fn with_fit_margin(tokens: u64) -> u64 {
    tokens
        .saturating_mul(FIT_ESTIMATE_MARGIN_PERCENT)
        .div_ceil(100)
}

/// LLM-boundary converter installed on the agent so compaction summaries reach the model.
pub fn convert_to_llm() -> ConvertToLlm {
    Arc::new(|messages| {
        let projected = project_to_provider(messages);
        Box::pin(async move { projected })
    })
}

/// LLM-boundary converter for a run that must stay within `budget_tokens` (the effective
/// context-window budget of the model). It applies the same projection as [`convert_to_llm`] and
/// then fits the provider-facing messages to the budget, so trimming happens before every model
/// request (mid-turn tool loops and steering included) and is measured on the wire content.
/// A compaction summary at the start of the active context is always kept as the anchor.
pub fn convert_to_llm_with_budget(
    budget_tokens: u64,
    overhead_tokens: u64,
    replay_thinking: bool,
) -> ConvertToLlm {
    Arc::new(move |messages| {
        let preserve_summary =
            messages
                .get(active_context_start(&messages))
                .is_some_and(|message| {
                    is_compaction_summary(message) && !compaction_summary_text(message).is_empty()
                });
        let projected = project_to_provider(messages);
        let projected = fit_provider_messages_to_budget_keeping(
            projected,
            budget_tokens,
            overhead_tokens,
            replay_thinking,
            usize::from(preserve_summary),
        );
        Box::pin(async move { projected })
    })
}

/// Drops the oldest provider-facing messages so the kept window stays within `budget_tokens`.
///
/// The estimate is taken on the messages that actually go on the wire (images already compressed
/// to WebP, custom messages already projected), plus `overhead_tokens` for the system prompt and
/// tool schemas. `replay_thinking` mirrors the model's wire behavior so dropped `Thinking` blocks
/// are counted only when the model replays prior reasoning. The newest step is always kept; older
/// turns are removed whole and an assistant tool call is never separated from its tool results.
pub fn fit_provider_messages_to_budget(
    messages: Vec<Message>,
    budget_tokens: u64,
    overhead_tokens: u64,
    replay_thinking: bool,
) -> Vec<Message> {
    fit_provider_messages_to_budget_keeping(messages, budget_tokens, overhead_tokens, replay_thinking, 0)
}

fn fit_provider_messages_to_budget_keeping(
    messages: Vec<Message>,
    budget_tokens: u64,
    overhead_tokens: u64,
    replay_thinking: bool,
    preserve_prefix: usize,
) -> Vec<Message> {
    if budget_tokens == 0 || messages.is_empty() {
        return messages;
    }
    let per_message: Vec<u64> = messages
        .iter()
        .map(|message| {
            with_fit_margin(crate::session::estimate_provider_message_tokens(
                message,
                replay_thinking,
            ))
        })
        .collect();
    let overhead_tokens = with_fit_margin(overhead_tokens);
    let remaining_total: u64 = per_message.iter().sum();
    if remaining_total.saturating_add(overhead_tokens) <= budget_tokens {
        return messages;
    }
    let len = messages.len();
    let prefix = preserve_prefix.min(len);
    if prefix >= len {
        return messages;
    }
    let last_index = len - 1;
    let sum = |from: usize, to: usize| per_message[from..to].iter().sum::<u64>();
    let mut remaining = remaining_total;

    // Latest user prompt is the current turn's anchor; everything before it is older turns and
    // everything after it is this turn's tool loop (assistant steps + tool results).
    let anchor = (prefix..len).rev().find(|&index| matches!(messages[index], Message::User(_)));

    let Some(anchor) = anchor else {
        // No user prompt in the projected window: drop the oldest steps until it fits, keeping
        // the newest message even if it alone exceeds the budget.
        let mut start = prefix;
        while remaining.saturating_add(overhead_tokens) > budget_tokens && start < last_index {
            let Some(boundary) = (start + 1..=last_index).find(|&index| {
                matches!(messages[index], Message::User(_) | Message::Assistant(_))
            }) else {
                break;
            };
            remaining = remaining.saturating_sub(sum(start, boundary));
            start = boundary;
        }
        let mut kept: Vec<Message> = messages[..prefix].to_vec();
        kept.extend_from_slice(&messages[start..]);
        return kept;
    };

    let mut head_from = prefix;
    let mut suffix_from = anchor + 1;
    while remaining.saturating_add(overhead_tokens) > budget_tokens {
        if head_from < anchor {
            // Drop the oldest complete turn before the anchor: everything up to the next User.
            let next = (head_from + 1..=anchor)
                .find(|&index| matches!(messages[index], Message::User(_)))
                .unwrap_or(anchor);
            remaining = remaining.saturating_sub(sum(head_from, next));
            head_from = next;
            continue;
        }
        if suffix_from >= last_index {
            break;
        }
        // No older turns left: drop the oldest tool-loop step after the anchor, never splitting
        // an assistant tool call from its following tool results.
        let Some(boundary) = (suffix_from + 1..=last_index).find(|&index| {
            matches!(messages[index], Message::User(_) | Message::Assistant(_))
        }) else {
            break;
        };
        remaining = remaining.saturating_sub(sum(suffix_from, boundary));
        suffix_from = boundary;
    }
    // The preserved prefix (compaction summary) always stays in front.
    let mut kept: Vec<Message> = messages[..prefix].to_vec();
    kept.extend_from_slice(&messages[head_from..=anchor]);
    if suffix_from <= last_index {
        kept.extend_from_slice(&messages[suffix_from..]);
    }
    kept
}



/// Returns the active messages to send to the model so that their estimated tokens plus
/// `overhead_tokens` fit within `budget_tokens`.
///
/// The most recent compaction summary is kept as the anchor. When over budget, the oldest
/// complete turn groups (starting at a `User` message) after that anchor are dropped until the
/// estimate fits; the latest turn is always kept even if it alone exceeds the budget. With a
/// `0` budget (model window unknown) or when everything fits, the active context is unchanged.
pub fn fit_messages_to_budget(
    messages: &[AgentMessage],
    budget_tokens: u64,
    overhead_tokens: u64,
) -> Vec<AgentMessage> {
    fit_messages_to_budget_for(messages, budget_tokens, overhead_tokens, true)
}

/// Like [`fit_messages_to_budget`], using the model's wire behavior for thinking blocks:
/// `replay_thinking = false` excludes prior reasoning that the provider would drop anyway.
pub fn fit_messages_to_budget_for(
    messages: &[AgentMessage],
    budget_tokens: u64,
    overhead_tokens: u64,
    replay_thinking: bool,
) -> Vec<AgentMessage> {
    let active = active_context_messages(messages);
    if budget_tokens == 0 || active.is_empty() {
        return active.into_iter().cloned().collect();
    }
    let per_message: Vec<u64> = active
        .iter()
        .map(|message| {
            with_fit_margin(crate::session::estimate_message_tokens_with_replay(
                message,
                replay_thinking,
            ))
        })
        .collect();
    let overhead_tokens = with_fit_margin(overhead_tokens);
    let anchor_len = usize::from(is_compaction_summary(active[0]));
    let sum = |from: usize, to: usize| per_message[from..to].iter().sum::<u64>();
    let mut remaining: u64 = per_message.iter().sum();

    // Latest user prompt is the pivot: earlier turns come before it, the current turn's tool loop
    // (assistant steps + tool results) comes after it.
    let last_user = (anchor_len..active.len()).rev().find(|&index| matches!(active[index], AgentMessage::User(_)));
    let mut head_from = anchor_len;
    let mut tail_from = last_user.map_or(anchor_len, |index| index + 1);
    let pivot = last_user.unwrap_or(anchor_len);

    loop {
        if remaining.saturating_add(overhead_tokens) <= budget_tokens {
            break;
        }
        // Older turns before the latest user prompt can be dropped whole: everything up to the
        // next User message, never past the latest prompt itself.
        if head_from < pivot {
            let next = (head_from + 1..=pivot)
                .find(|&index| matches!(active[index], AgentMessage::User(_)))
                .unwrap_or(pivot);
            remaining = remaining.saturating_sub(sum(head_from, next));
            head_from = next;
            continue;
        }
        // No older turn left: this is one turn's tool loop. Drop the oldest assistant step and
        // its tool results, always keeping the newest message.
        let Some(next_step) = (tail_from + 1..active.len())
            .find(|&index| matches!(active[index], AgentMessage::Assistant(_)))
        else {
            break;
        };
        remaining = remaining.saturating_sub(sum(tail_from, next_step));
        tail_from = next_step;
    }

    let kept = if let Some(last_user) = last_user {
        // Keep the anchor, the surviving older turns through the latest prompt, then the
        // surviving tool-loop steps of the current turn.
        let mut kept = active[..anchor_len].to_vec();
        if head_from <= last_user {
            kept.extend_from_slice(&active[head_from..=last_user]);
        }
        if tail_from < active.len() {
            kept.extend_from_slice(&active[tail_from..]);
        }
        kept
    } else {
        [&active[..anchor_len], &active[tail_from..]].concat()
    };
    kept.into_iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{Api, AssistantMessage, ToolCall, ToolCallType, ToolResultMessage, ToolResultRole};

    fn user(text: &str, ts: i64) -> AgentMessage {
        AgentMessage::User(UserMessage::new(UserContent::Text(text.into()), ts))
    }

    fn assistant(text: &str, ts: i64) -> AgentMessage {
        let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", ts);
        message.stop_reason = StopReason::Stop;
        message.content = vec![
            Content::text(text),
            Content::ToolCall(ToolCall {
                kind: ToolCallType,
                id: "call-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "src/main.rs"}),
                thought_signature: None,
                namespace: None,
                recorded: None,
            }),
        ];
        AgentMessage::Assistant(Box::new(message))
    }

    fn plain_answer(text: &str, ts: i64) -> AgentMessage {
        let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", ts);
        message.stop_reason = StopReason::Stop;
        message.content = vec![Content::text(text)];
        AgentMessage::Assistant(Box::new(message))
    }

    #[test]
    fn repeated_compaction_preserves_recent_turns_across_checkpoint_markers() {
        let mut messages = vec![
            user("too old", 1),
            plain_answer("old answer", 2),
            user("first retained", 3),
            plain_answer("first retained answer", 4),
            user("second retained", 5),
            plain_answer("second retained answer", 6),
        ];
        let first = plan_compaction(&messages, 32_768, 1_000, false).unwrap();
        assert_eq!(
            first.summary_messages(&messages).collect::<Vec<_>>(),
            [&messages[0], &messages[1]]
        );
        messages.push(first.checkpoint("first checkpoint", false, 0));
        assert!(plan_compaction(&messages, 32_768, 1_000, false).is_none());
        messages.extend([user("new question", 7), plain_answer("new answer", 8)]);
        let second = plan_compaction(&messages, 32_768, 1_000, false).unwrap();
        assert_eq!(
            second.summary_messages(&messages).collect::<Vec<_>>(),
            [&messages[6], &messages[2], &messages[3]]
        );
        messages.push(second.checkpoint("second checkpoint", true, 0));
        let active = active_context_messages(&messages);
        assert_eq!(
            active,
            [
                &messages[9],
                &messages[4],
                &messages[5],
                &messages[7],
                &messages[8]
            ]
        );
        let fitted = fit_messages_to_budget_for(&messages, 32_768, 1_000, false);
        assert_eq!(project_to_provider(fitted), project_to_provider(messages));
    }

    #[test]
    fn retains_one_or_two_complete_turns_based_on_budget() {
        let messages = vec![
            user("old", 1),
            plain_answer("answer", 2),
            user(&"older text ".repeat(1_050), 3),
            plain_answer("second answer", 4),
            user("latest", 5),
            plain_answer("answer", 6),
        ];
        let small = plan_compaction(&messages, 8_192, 512, false).unwrap();
        assert_eq!(small.retained, [RetainedTurn::Full]);
        let large = plan_compaction(&messages, 32_768, 512, false).unwrap();
        assert_eq!(large.retained, [RetainedTurn::Full, RetainedTurn::Full]);
    }

    #[test]
    fn large_tool_batch_is_summarized_with_recent_question_and_answer_left_raw() {
        let mut messages = vec![
            user("previous question", 1),
            plain_answer("previous answer", 2),
            user("latest question", 3),
            assistant("checking", 4),
            tool_result("call-1", &"long output ".repeat(10_000), 5),
            plain_answer("exact latest answer", 6),
        ];
        let plan = plan_compaction(&messages, 32_768, 1_000, false).unwrap();
        assert_eq!(plan.retained, [RetainedTurn::Full, RetainedTurn::Exchange]);
        assert_eq!(
            plan.summary_messages(&messages).collect::<Vec<_>>(),
            [&messages[3], &messages[4]]
        );
        let input = summary_prompt(plan.summary_messages(&messages), None, None);
        assert!(input.contains("long output"));
        assert!(!input.contains("exact latest answer"));
        messages.push(plan.checkpoint("tool findings", false, 0));
        assert_eq!(
            active_context_messages(&messages),
            [&messages[6], &messages[0], &messages[1], &messages[2], &messages[5]]
        );
        assert!(plan_compaction(&messages, 32_768, 1_000, false).is_none());

        // The regular projection still sends both sides of a small retained tool exchange.
        let mut small = vec![
            user("older question", 1),
            plain_answer("old answer", 2),
            user("previous", 3),
            plain_answer("previous answer", 4),
            user("latest question", 5),
            assistant("checking", 6),
            tool_result("call-1", "small output", 7),
            plain_answer("exact latest answer", 8),
        ];
        let plan = plan_compaction(&small, 32_768, 1_000, false).unwrap();
        small.push(plan.checkpoint("older findings", false, 0));
        let projected = project_to_provider(small);
        assert!(
            matches!(projected.as_slice(), [_, _, _, Message::User(_), Message::Assistant(call), Message::ToolResult(result), Message::Assistant(_)]
            if call.content.iter().any(|content| matches!(content, Content::ToolCall(tool) if tool.id == result.tool_call_id)))
        );
    }

    #[test]
    fn projection_keeps_visible_history_but_sends_only_latest_compacted_context() {
        let summary = compaction_summary_message(
            "## 目标\n完成 /compact",
            serde_json::json!({}),
            30,
        );
        let projected = project_to_provider(vec![
            user("old question", 1),
            assistant("old answer", 2),
            summary.clone(),
            user("next question", 40),
        ]);
        // Old messages stay in the visible transcript but are omitted from provider requests.
        assert_eq!(projected.len(), 2);
        match &projected[0] {
            Message::User(user) => match &user.content {
                UserContent::Text(text) => {
                    assert!(text.contains(COMPACTION_CONTEXT_PREFIX));
                    assert!(text.contains("完成 /compact"));
                }
                other => panic!("unexpected content: {other:?}"),
            },
            other => panic!("expected a user message, got {other:?}"),
        }
        assert!(matches!(&projected[1], Message::User(user) if matches!(&user.content, UserContent::Text(text) if text == "next question")));

        // A newer compaction summary replaces older summaries in the active context.
        let active = vec![
            user("old question", 1),
            assistant("old answer", 2),
            summary.clone(),
            user("next question", 40),
            assistant("next answer", 41),
            compaction_summary_message("## 目标\n第二次摘要", serde_json::json!({}), 50),
        ];
        let projected = project_to_provider(active.clone());
        assert_eq!(projected.len(), 1);
        match &projected[0] {
            Message::User(user) => {
                assert!(matches!(&user.content, UserContent::Text(text) if text.contains("第二次摘要") && !text.contains("完成 /compact")));
            }
            other => panic!("expected a user message, got {other:?}"),
        }
        assert_eq!(active_context_messages(&active).len(), 1);

        // Non-conversation custom messages are dropped.
        let custom = AgentMessage::Custom(rpi_agent::CustomMessage::new(
            "other",
            vec![Content::text("ignore me")],
            serde_json::json!({}),
            60,
        ));
        assert_eq!(project_to_provider(vec![custom]).len(), 0);
    }

    #[test]
    fn summary_prompt_includes_goal_instructions_and_tool_details() {
        let messages = vec![
            user("fix the bug", 1),
            assistant("reading main.rs", 2),
            AgentMessage::ToolResult(Box::new(ToolResultMessage {
                role: ToolResultRole,
                tool_call_id: "call-1".into(),
                tool_name: "read".into(),
                content: vec![Content::text("fn main() { panic!() }")],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                is_error: true,
                timestamp: 3,
            })),
        ];
        let prompt = summary_prompt(&messages, Some("修复构建"), Some("保留文件路径"));
        assert!(prompt.contains("会话目标（必须保留在摘要中）"));
        assert!(prompt.contains("修复构建"));
        assert!(prompt.contains("额外要求：\n保留文件路径"));
        assert!(prompt.contains("fix the bug"));
        assert!(prompt.contains("工具调用 read("));
        assert!(prompt.contains("src/main.rs"));
        assert!(prompt.contains("[工具结果 read · 失败]"));
        assert!(prompt.contains("fn main() { panic!() }"));
    }

    #[test]
    fn fit_messages_to_budget_keeps_summary_and_latest_turns() {
        let summary = compaction_summary_message("summary", serde_json::json!({}), 100);
        let old_user = user(&"a".repeat(4_000), 1);
        let old_answer = assistant(&"b".repeat(4_000), 2);
        let recent_user = user(&"c".repeat(4_000), 110);
        let recent_answer = assistant(&"d".repeat(4_000), 111);
        let latest_user = user("latest question", 120);
        let latest_answer = assistant("latest answer", 121);
        let messages = vec![
            old_user.clone(),
            old_answer.clone(),
            summary.clone(),
            recent_user.clone(),
            recent_answer.clone(),
            latest_user.clone(),
            latest_answer.clone(),
        ];

        // Everything fits: the active context (summary onward) is unchanged.
        let all = fit_messages_to_budget(&messages, 100_000, 0);
        assert_eq!(all.len(), 5);
        assert!(is_compaction_summary(&all[0]));

        // One turn too large: keep the summary and only the latest turn.
        let latest_tokens = crate::session::estimate_message_tokens(&latest_user)
            + crate::session::estimate_message_tokens(&latest_answer)
            + crate::session::estimate_message_tokens(&summary);
        let fitted = fit_messages_to_budget(&messages, latest_tokens + 20, 20);
        assert_eq!(fitted.len(), 3);
        assert!(is_compaction_summary(&fitted[0]));
        assert!(matches!(&fitted[1], AgentMessage::User(user) if user_message_text(user) == "latest question"));
        assert!(matches!(&fitted[2], AgentMessage::Assistant(_)));

        // The summary alone is not compactable; the latest turn is never dropped even if over.
        let tiny = fit_messages_to_budget(&messages, 1, 0);
        assert_eq!(tiny.len(), 3);

        // Without a summary, trimming cuts at User boundaries so tool history stays paired.
        let plain = vec![
            old_user,
            old_answer,
            recent_user,
            recent_answer,
        ];
        let latest_tokens = crate::session::estimate_message_tokens(&plain[2])
            + crate::session::estimate_message_tokens(&plain[3]);
        let fitted = fit_messages_to_budget(&plain, latest_tokens + 10, 10);
        assert_eq!(fitted.len(), 2);
        assert!(matches!(&fitted[0], AgentMessage::User(user) if user_message_text(user).starts_with("cccc")));

        // A zero budget (unknown model window) leaves the active context alone.
        assert_eq!(fit_messages_to_budget(&plain, 0, 0).len(), 4);
    }

    fn tool_result(id: &str, text: &str, ts: i64) -> AgentMessage {
        AgentMessage::ToolResult(Box::new(ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content: vec![Content::text(text)],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: ts,
        }))
    }

    fn thinking_assistant(thinking: &str, call_id: &str, ts: i64) -> AgentMessage {
        let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", ts);
        message.stop_reason = StopReason::ToolUse;
        message.content = vec![
            Content::Thinking(rpi_ai::types::ThinkingContent {
                kind: rpi_ai::types::ThinkingContentType,
                thinking: thinking.into(),
                thinking_signature: None,
                redacted: false,
            }),
            Content::ToolCall(ToolCall {
                kind: ToolCallType,
                id: call_id.into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                thought_signature: None,
                namespace: None,
                recorded: None,
            }),
        ];
        AgentMessage::Assistant(Box::new(message))
    }

    #[tokio::test]
    async fn interrupted_tool_calls_never_cross_into_the_next_request() {
        let mut interrupted = thinking_assistant("partial", "pending", 1);
        let AgentMessage::Assistant(reply) = &mut interrupted else {
            unreachable!()
        };
        reply.stop_reason = StopReason::Aborted;
        let history = vec![user("first", 0), interrupted, user("replace", 2)];
        let request = convert_to_llm_with_budget(600_000, 0, true)(history.clone()).await;
        assert_eq!(request.len(), 2);
        assert!(request.iter().all(|msg| matches!(msg, Message::User(_))));
        assert_eq!(history.len(), 3);
    }

    #[test]
    fn interrupted_parallel_batch_keeps_only_paired_results_in_call_order() {
        let mut batch = thinking_assistant("thinking", "first", 2);
        let AgentMessage::Assistant(reply) = &mut batch else {
            unreachable!()
        };
        for id in ["missing", "last"] {
            let mut block = reply.content[1].clone();
            let Content::ToolCall(call) = &mut block else {
                unreachable!()
            };
            call.id = id.into();
            reply.content.push(block);
        }
        let request = project_to_provider(vec![
            user("first", 0),
            tool_result("orphan", "early", 1),
            batch,
            tool_result("last", "ok", 3),
            tool_result("first", "ok", 4),
            tool_result("last", "duplicate", 5),
            user("replace", 6),
            tool_result("missing", "too late", 7),
        ]);
        assert_eq!(request.len(), 5);
        let Message::Assistant(reply) = &request[1] else {
            panic!("expected assistant")
        };
        let ids: Vec<_> = reply
            .content
            .iter()
            .filter_map(|block| match block {
                Content::ToolCall(call) => Some(call.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["first", "last"]);
        assert!(matches!(&request[2], Message::ToolResult(r) if r.tool_call_id == "first"));
        assert!(matches!(&request[3], Message::ToolResult(r) if r.tool_call_id == "last"));
        assert!(matches!(&request[4], Message::User(_)));
    }

    #[test]
    fn fit_messages_to_budget_trims_tool_steps_inside_a_single_turn() {
        // One user prompt followed only by tool-loop steps (no later User boundary).
        let mut messages = vec![user("do work", 0)];
        for step in 0..6 {
            let call = format!("call-{step}");
            messages.push(thinking_assistant(&"think ".repeat(40), &call, step as i64 * 2 + 1));
            messages.push(tool_result(&call, &"out ".repeat(80), step as i64 * 2 + 2));
        }
        let total: u64 = messages.iter().map(crate::session::estimate_message_tokens).sum();
        // Budget fits the prompt plus the last two steps.
        let last_two: u64 = messages[11..].iter().map(crate::session::estimate_message_tokens).sum();
        let fitted = fit_messages_to_budget(&messages, last_two + 40, 0);
        assert!(fitted.len() < messages.len(), "old tool steps should be dropped");
        // The newest step (assistant + its tool result) is always kept, and no orphan tool
        // result is left without the assistant that called it.
        assert!(matches!(fitted.last(), Some(AgentMessage::ToolResult(_))));
        assert!(fitted.iter().any(|message| matches!(message, AgentMessage::Assistant(_))));
        let estimate: u64 = fitted.iter().map(crate::session::estimate_message_tokens).sum();
        assert!(estimate + 40 <= total, "fitted context must fit: {estimate}");
    }

    #[test]
    fn fit_messages_to_budget_for_ignores_unreplayed_thinking() {
        let messages = vec![
            user("hello", 0),
            thinking_assistant(&"x".repeat(4_000), "call-0", 1),
            tool_result("call-0", "done", 2),
            user("next", 3),
            thinking_assistant(&"y".repeat(4_000), "call-1", 4),
            tool_result("call-1", "done", 5),
        ];
        let budget = 2_000;
        // With replay, thinking counts and older turns must be dropped.
        let replay = fit_messages_to_budget_for(&messages, budget, 0, true);
        assert!(replay.len() < messages.len(), "thinking must count when replayed");
        // Without replay, thinking is not sent: everything fits.
        let plain = fit_messages_to_budget_for(&messages, budget, 0, false);
        assert_eq!(plain.len(), messages.len(), "unreplayed thinking should not force trimming");
    }

    #[tokio::test]
    async fn provider_budget_keeps_summary_anchor_and_newest_step() {
        let summary = compaction_summary_message("## 目标\n继续", serde_json::json!({}), 5);
        let mut messages = vec![
            user("old question", 1),
            assistant(&"a".repeat(4_000), 2),
            summary.clone(),
            user("new question", 6),
        ];
        for step in 0..4 {
            let call = format!("call-{step}");
            messages.push(thinking_assistant(&"think ".repeat(40), &call, 10 + step as i64));
            messages.push(tool_result(&call, &"result ".repeat(40), 20 + step as i64));
        }
        let budget = 2_000u64;
        let projected = convert_to_llm_with_budget(budget, 0, true);
        let fitted = projected(messages).await;
        assert!(!fitted.is_empty());
        // The compaction summary survives as the first message even while trimming.
        match &fitted[0] {
            Message::User(user) => match &user.content {
                UserContent::Text(text) => assert!(text.contains(COMPACTION_CONTEXT_PREFIX)),
                other => panic!("unexpected summary content: {other:?}"),
            },
            other => panic!("expected summary user message, got {other:?}"),
        }
        // The newest step (assistant + tool result) is kept in order.
        assert!(matches!(
            fitted.last(),
            Some(Message::ToolResult(result)) if result.tool_call_id == "call-3"
        ));
        // No tool result appears without its assistant call before it.
        for (index, message) in fitted.iter().enumerate() {
            if let Message::ToolResult(result) = message {
                let has_call = fitted[..index].iter().any(|previous| match previous {
                    Message::Assistant(assistant) => assistant.content.iter().any(|block| {
                        matches!(block, Content::ToolCall(call) if call.id == result.tool_call_id)
                    }),
                    _ => false,
                });
                assert!(has_call, "tool result {} lost its call", result.tool_call_id);
            }
        }
    }

    #[test]
    fn auto_compaction_triggers_at_the_threshold_percentage() {
        assert!(!should_auto_compact(0, 0));
        assert!(!should_auto_compact(1_000_000, 0));
        // 90% of 1M is 943718.4, rounded up to 943719 tokens.
        assert_eq!(auto_compact_threshold_tokens(1024 * 1024), 943_719);
        assert!(!should_auto_compact(943_718, 1024 * 1024));
        assert!(should_auto_compact(943_719, 1024 * 1024));
        assert!(should_auto_compact(1024 * 1024 + 5, 1024 * 1024));
        // Budgets below 90% never trigger.
        assert!(!should_auto_compact(28_000, 32 * 1024));
        assert!(should_auto_compact(29_492, 32 * 1024));
    }

    #[test]
    fn compactable_content_is_scoped_to_the_active_context() {
        let summary = compaction_summary_message("done", serde_json::json!({}), 1);
        // Only a summary marker with no messages after it has nothing new to compact.
        assert!(!has_compactable_content(&[
            user("old", 0),
            summary.clone(),
        ]));
        assert!(has_compactable_content(&[
            user("old", 0),
            summary.clone(),
            user("next", 2)
        ]));
        assert!(has_compactable_content(&[user("first", 0)]));
        assert!(is_compaction_summary(&compaction_summary_message(
            "x",
            serde_json::json!({}),
            1
        )));
        assert_eq!(
            compaction_summary_text(&compaction_summary_message(
                " summary ",
                serde_json::json!({}),
                1
            )),
            "summary"
        );
    }
}
