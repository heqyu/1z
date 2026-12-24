//! Conversation trace statistics: combines persisted transcript data with live timing metrics
//! recorded by the daemon into one summary for the UI.

use rpi_agent::message::AgentMessage;
use rpi_ai::types::Content;

use crate::session::{Session, SessionTrace, TraceEvent};
use crate::util;

/// Aggregated metrics for one conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceSummary {
    pub started_at: i64,
    pub total_ms: u64,
    pub recorded: bool,
    pub turns: u64,
    pub model_ms: Option<u64>,
    pub tool_ms: Option<u64>,
    /// Number of model responses recorded in the conversation.
    pub model_calls: u64,
    pub wait_user_ms: u64,
    pub first_reply_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
    pub avg_output_tps: Option<f64>,
    pub tool_calls: u64,
    pub tool_failures: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Token and tool-call totals derived from a transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub tool_calls: u64,
    pub tool_failures: u64,
    pub subagent_model_calls: u64,
    pub subagent_output_tokens: u64,
    pub subagent_model_ms: u64,
}

/// One user turn split from the transcript, enriched with recorded timing metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnSummary {
    /// 1-based turn number.
    pub index: usize,
    /// Index of the turn's user message in `session.messages`.
    pub user_index: usize,
    pub prompt: String,
    pub started_at: i64,
    pub duration_ms: u64,
    /// Whether the daemon recorded timing details for this turn.
    pub recorded: bool,
    /// Whether this is the last turn of a currently running session.
    pub active: bool,
    pub model_ms: Option<u64>,
    pub tool_ms: Option<u64>,
    pub first_reply_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub tool_calls: u64,
    pub tool_failures: u64,
    /// Indices of every message belonging to this turn, including the user message.
    pub message_indices: Vec<usize>,
    /// Timed steps of the turn, recorded by the daemon or derived from message timestamps.
    pub events: Vec<TurnEventSummary>,
}

/// One timed step inside a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEventSummary {
    /// Offset from the turn start.
    pub at_ms: u64,
    pub kind: TurnEventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnEventKind {
    Model {
        elapsed_ms: Option<u64>,
        first_token_ms: Option<u64>,
        input_tokens: u64,
        output_tokens: u64,
        tool_calls: u64,
        stop_reason: String,
        error: Option<String>,
    },
    Tool {
        name: String,
        summary: String,
        elapsed_ms: Option<u64>,
        is_error: bool,
    },
}

/// Sums assistant usage, tool calls and failed tool results in `messages`.
pub fn transcript_totals(messages: &[AgentMessage]) -> TranscriptTotals {
    let mut totals = TranscriptTotals::default();
    for message in messages {
        match message {
            AgentMessage::User(_) => {}
            AgentMessage::Assistant(assistant) => {
                for block in &assistant.content {
                    if matches!(block, Content::ToolCall(_)) {
                        totals.tool_calls += 1;
                    }
                }
                let usage = &assistant.usage;
                let input = (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
                totals.input_tokens = totals.input_tokens.saturating_add(input);
                totals.output_tokens = totals
                    .output_tokens
                    .saturating_add(usage.output.max(0) as u64);
            }
            AgentMessage::ToolResult(result) => {
                if result.is_error {
                    totals.tool_failures += 1;
                }
                if let Some(usage) = &result.usage {
                    let input = (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
                    let output = usage.output.max(0) as u64;
                    totals.input_tokens = totals.input_tokens.saturating_add(input);
                    totals.output_tokens = totals.output_tokens.saturating_add(output);
                    totals.subagent_output_tokens =
                        totals.subagent_output_tokens.saturating_add(output);
                }
                if let Some(details) = &result.details {
                    if let Some(calls) = details.get("model_calls").and_then(|v| v.as_u64()) {
                        totals.subagent_model_calls =
                            totals.subagent_model_calls.saturating_add(calls);
                    }
                    if let Some(model_ms) = details.get("model_ms").and_then(|v| v.as_u64()) {
                        totals.subagent_model_ms =
                            totals.subagent_model_ms.saturating_add(model_ms);
                    }
                }
            }
            AgentMessage::Custom(_) => {}
        }
    }
    totals
}

/// Summarizes transcript-derived counts/tokens and persisted timing metrics.
///
/// `total_ms` is the sum of per-turn active durations (user prompt to turn settle), excluding
/// idle time between turns. `now_ms` can be supplied for a currently running session so the last
/// turn and total duration tick; pass `None` for a settled session.
pub fn summarize_session(session: &Session, now_ms: Option<i64>) -> TraceSummary {
    let turns_from_messages = session
        .messages
        .iter()
        .filter(|message| matches!(message, AgentMessage::User(_)))
        .count() as u64;
    let total_ms = total_turn_duration(session, now_ms);
    let trace = &session.trace;
    let totals = transcript_totals(&session.messages);
    // Every assistant message is one model response; delegated subagent calls add their own.
    let model_calls = session
        .messages
        .iter()
        .filter(|message| matches!(message, AgentMessage::Assistant(_)))
        .count() as u64
        + totals.subagent_model_calls;
    let tool_calls = totals
        .tool_calls
        .saturating_add(trace.compacted_tool_calls);
    let tool_failures = totals
        .tool_failures
        .saturating_add(trace.compacted_tool_failures);
    let input_tokens = totals
        .input_tokens
        .saturating_add(trace.compacted_input_tokens);
    let output_tokens = totals
        .output_tokens
        .saturating_add(trace.compacted_output_tokens);
    let recorded = trace.recorded;
    let turns = if recorded && trace.turns > 0 {
        trace.turns
    } else {
        turns_from_messages
    };
    let model_ms = recorded.then_some(trace.model_ms);
    let tool_ms = recorded.then_some(trace.tool_ms);
    let first_reply_ms = if recorded {
        SessionTrace::median(&trace.first_reply_ms)
    } else {
        None
    };
    let first_token_ms = if recorded {
        SessionTrace::median(&trace.first_token_ms)
    } else {
        None
    };
    let avg_output_tps = if recorded && trace.model_ms > 0 {
        // Subagent output tokens are included in `output_tokens` but their model time falls under
        // `trace.tool_ms`, so divide only the main conversation's output by main model time.
        let main_output_tokens = output_tokens.saturating_sub(totals.subagent_output_tokens);
        Some(main_output_tokens as f64 / (trace.model_ms as f64 / 1000.0))
    } else {
        None
    };

    TraceSummary {
        started_at: session.created_at,
        total_ms,
        recorded,
        turns,
        model_ms,
        tool_ms,
        model_calls,
        wait_user_ms: trace.wait_user_ms,
        first_reply_ms,
        first_token_ms,
        avg_output_tps,
        tool_calls,
        tool_failures,
        input_tokens,
        output_tokens,
    }
}

/// Splits the transcript into user turns (each user message starts a turn) and pairs them with
/// recorded per-turn timing details when available. Old sessions without per-turn records still
/// get duration/token/tool counts and timestamp-derived events.
///
/// `now_ms` should be `Some` for a currently running session so the last turn's duration ticks.
pub fn summarize_turns(session: &Session, now_ms: Option<i64>) -> Vec<TurnSummary> {
    let groups = turn_groups(&session.messages);
    let total_turns = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(position, (user_index, message_indices))| {
            let index = position + 1;
            let started_at = match &session.messages[user_index] {
                AgentMessage::User(user) => user.timestamp,
                _ => 0,
            };
            let prompt = match &session.messages[user_index] {
                AgentMessage::User(user) => {
                    crate::skills::display_user_text(&crate::session::user_message_display_text(
                        user,
                    ))
                }
                _ => String::new(),
            };
            let mut last_ts = started_at;
            let mut input_tokens = 0u64;
            let mut output_tokens = 0u64;
            let mut tool_calls = 0u64;
            let mut tool_failures = 0u64;
            for &message_index in &message_indices {
                let Some(message) = session.messages.get(message_index) else {
                    continue;
                };
                match message {
                    AgentMessage::User(user) => last_ts = last_ts.max(user.timestamp),
                    AgentMessage::Assistant(assistant) => {
                        last_ts = last_ts.max(assistant.timestamp);
                        for block in &assistant.content {
                            if matches!(block, Content::ToolCall(_)) {
                                tool_calls += 1;
                            }
                        }
                        let usage = &assistant.usage;
                        input_tokens +=
                            (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
                        output_tokens += usage.output.max(0) as u64;
                    }
                    AgentMessage::ToolResult(result) => {
                        last_ts = last_ts.max(result.timestamp);
                        if result.is_error {
                            tool_failures += 1;
                        }
                        if let Some(usage) = &result.usage {
                            input_tokens +=
                                (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
                            output_tokens += usage.output.max(0) as u64;
                        }
                    }
                    AgentMessage::Custom(custom) => last_ts = last_ts.max(custom.timestamp),
                }
            }
            let active = now_ms.is_some() && index == total_turns;
            let end_ts = match now_ms {
                Some(now) if active => last_ts.max(now),
                _ => last_ts,
            };
            let derived_duration = end_ts.saturating_sub(started_at).max(0) as u64;
            let recorded = session
                .trace
                .turn_traces
                .iter()
                .rev()
                .find(|trace| trace.turn == index as u64);
            let duration_ms = resolve_turn_duration(derived_duration, recorded, active);
            let events = match recorded.filter(|trace| !trace.events.is_empty()) {
                Some(trace) => trace.events.iter().map(event_from_recorded).collect(),
                None => derive_events(&session.messages, &message_indices, started_at),
            };
            TurnSummary {
                index,
                user_index,
                prompt,
                started_at,
                duration_ms,
                recorded: recorded.is_some(),
                active,
                model_ms: recorded.map(|trace| trace.model_ms),
                tool_ms: recorded.map(|trace| trace.tool_ms),
                first_reply_ms: recorded.and_then(|trace| trace.first_reply_ms),
                first_token_ms: recorded.and_then(|trace| trace.first_token_ms),
                input_tokens,
                output_tokens,
                tool_calls,
                tool_failures,
                message_indices,
                events,
            }
        })
        .collect()
}

fn turn_groups(messages: &[AgentMessage]) -> Vec<(usize, Vec<usize>)> {
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if matches!(message, AgentMessage::User(_)) {
            groups.push((index, vec![index]));
        } else if let Some((_, indices)) = groups.last_mut() {
            indices.push(index);
        }
    }
    groups
}

fn resolve_turn_duration(derived: u64, recorded: Option<&crate::session::TurnTrace>, active: bool) -> u64 {
    if active {
        derived.max(recorded.map(|trace| trace.duration_ms).unwrap_or(0))
    } else {
        match recorded {
            Some(trace) if trace.duration_ms > 0 => trace.duration_ms,
            _ => derived,
        }
    }
}

/// Sum of per-turn active durations, excluding idle time between turns. A live session's last
/// turn ticks until `now_ms`.
fn total_turn_duration(session: &Session, now_ms: Option<i64>) -> u64 {
    let groups = turn_groups(&session.messages);
    let total_turns = groups.len();
    let mut total = 0u64;
    for (position, (user_index, message_indices)) in groups.iter().enumerate() {
        let index = position + 1;
        let Some(AgentMessage::User(user)) = session.messages.get(*user_index) else {
            continue;
        };
        let started_at = user.timestamp;
        let mut last_ts = started_at;
        for &message_index in message_indices {
            if let Some(message) = session.messages.get(message_index) {
                match message {
                    AgentMessage::User(user) => last_ts = last_ts.max(user.timestamp),
                    AgentMessage::Assistant(assistant) => last_ts = last_ts.max(assistant.timestamp),
                    AgentMessage::ToolResult(result) => last_ts = last_ts.max(result.timestamp),
                    AgentMessage::Custom(custom) => last_ts = last_ts.max(custom.timestamp),
                }
            }
        }
        let active = now_ms.is_some() && index == total_turns;
        let end_ts = match now_ms {
            Some(now) if active => last_ts.max(now),
            _ => last_ts,
        };
        let derived = end_ts.saturating_sub(started_at).max(0) as u64;
        let recorded = session
            .trace
            .turn_traces
            .iter()
            .rev()
            .find(|trace| trace.turn == index as u64);
        total = total.saturating_add(resolve_turn_duration(derived, recorded, active));
    }
    total
}

fn event_from_recorded(event: &TraceEvent) -> TurnEventSummary {
    match event {
        TraceEvent::Model {
            at_ms,
            elapsed_ms,
            first_token_ms,
            input_tokens,
            output_tokens,
            tool_calls,
            stop_reason,
            error,
        } => TurnEventSummary {
            at_ms: *at_ms,
            kind: TurnEventKind::Model {
                elapsed_ms: Some(*elapsed_ms),
                first_token_ms: *first_token_ms,
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
                tool_calls: *tool_calls,
                stop_reason: stop_reason.clone(),
                error: error.clone(),
            },
        },
        TraceEvent::Tool {
            at_ms,
            name,
            summary,
            elapsed_ms,
            is_error,
        } => TurnEventSummary {
            at_ms: *at_ms,
            kind: TurnEventKind::Tool {
                name: name.clone(),
                summary: summary.clone(),
                elapsed_ms: Some(*elapsed_ms),
                is_error: *is_error,
            },
        },
    }
}

fn derive_events(
    messages: &[AgentMessage],
    message_indices: &[usize],
    started_at: i64,
) -> Vec<TurnEventSummary> {
    let mut events = Vec::new();
    for &index in message_indices {
        let Some(message) = messages.get(index) else {
            continue;
        };
        match message {
            AgentMessage::Assistant(assistant) => {
                let usage = &assistant.usage;
                let input_tokens =
                    (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
                let output_tokens = usage.output.max(0) as u64;
                let tool_calls = assistant
                    .content
                    .iter()
                    .filter(|block| matches!(block, Content::ToolCall(_)))
                    .count() as u64;
                events.push(TurnEventSummary {
                    at_ms: assistant.timestamp.saturating_sub(started_at).max(0) as u64,
                    kind: TurnEventKind::Model {
                        elapsed_ms: None,
                        first_token_ms: None,
                        input_tokens,
                        output_tokens,
                        tool_calls,
                        stop_reason: assistant.stop_reason.as_str().to_string(),
                        error: assistant.error_message.clone(),
                    },
                });
            }
            AgentMessage::ToolResult(result) => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        Content::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                events.push(TurnEventSummary {
                    at_ms: result.timestamp.saturating_sub(started_at).max(0) as u64,
                    kind: TurnEventKind::Tool {
                        name: result.tool_name.clone(),
                        summary: collapse_preview(&text, 80),
                        elapsed_ms: None,
                        is_error: result.is_error,
                    },
                });
            }
            _ => {}
        }
    }
    events
}

fn collapse_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    util::truncate_chars(&collapsed, max_chars)
}

/// Compact duration used by the trace view: `0ms`, `1.4s`, `2m57s`, `192h29m`.
pub fn format_elapsed_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    if ms < 60_000 {
        let seconds = ms as f64 / 1000.0;
        if seconds < 10.0 {
            let rounded = (seconds * 10.0).round() / 10.0;
            if (rounded.fract()).abs() < f64::EPSILON {
                format!("{}s", rounded as u64)
            } else {
                format!("{rounded:.1}s")
            }
        } else {
            format!("{}s", ms / 1000)
        }
    } else if ms < 3_600_000 {
        let minutes = ms / 60_000;
        let seconds = (ms % 60_000) / 1000;
        if seconds == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m{seconds}s")
        }
    } else {
        let hours = ms / 3_600_000;
        let minutes = (ms % 3_600_000) / 60_000;
        if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{minutes}m")
        }
    }
}

/// Sidebar timestamps use the same wall-clock helper as the rest of the trace view.
pub fn format_started_at(ms: i64) -> String {
    util::format_date_time(ms)
}

/// Output generation rate: `102 tok/s`, or `1.2K tok/s` above 1000.
pub fn format_output_tps(tps: f64) -> String {
    if tps >= 1000.0 {
        format!("{:.1}K tok/s", tps / 1000.0)
    } else {
        format!("{tps:.0} tok/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{
        Api, AssistantMessage, StopReason, ToolCall, ToolCallType, ToolResultMessage,
        ToolResultRole, Usage, UserContent, UserMessage,
    };

    fn assistant_at(timestamp: i64, input: i64, output: i64, tool_call: bool) -> AgentMessage {
        let mut message =
            AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", timestamp);
        message.stop_reason = StopReason::Stop;
        message.usage = Usage {
            input,
            output,
            total_tokens: input + output,
            ..Usage::zero()
        };
        message.content = vec![Content::text("answer")];
        if tool_call {
            message.content.push(Content::ToolCall(ToolCall {
                kind: ToolCallType,
                id: "call-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                thought_signature: None,
                namespace: None,
                recorded: None,
            }));
        }
        AgentMessage::Assistant(Box::new(message))
    }

    #[test]
    fn summary_derives_counts_and_tokens_for_old_sessions() {
        let mut session = Session::new(std::path::Path::new("/ws"));
        session.created_at = 1_000;
        session.updated_at = 6_000;
        session.messages = vec![
            AgentMessage::User(UserMessage::new(UserContent::Text("q1".into()), 1_000)),
            assistant_at(2_000, 100, 20, true),
            AgentMessage::ToolResult(Box::new(ToolResultMessage {
                role: ToolResultRole,
                tool_call_id: "call-1".into(),
                tool_name: "read".into(),
                content: vec![Content::text("err")],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                is_error: true,
                timestamp: 3_000,
            })),
            AgentMessage::User(UserMessage::new(UserContent::Text("q2".into()), 4_000)),
            assistant_at(5_000, 200, 30, false),
        ];
        let summary = summarize_session(&session, None);
        assert_eq!(summary.started_at, 1_000);
        assert_eq!(summary.total_ms, 3_000);
        assert!(!summary.recorded);
        assert_eq!(summary.turns, 2);
        assert_eq!(summary.tool_calls, 1);
        assert_eq!(summary.tool_failures, 1);
        assert_eq!(summary.input_tokens, 300);
        assert_eq!(summary.output_tokens, 50);
        assert_eq!(summary.model_ms, None);
        assert_eq!(summary.tool_ms, None);
        assert_eq!(summary.first_reply_ms, None);
        assert_eq!(summary.first_token_ms, None);
        assert_eq!(summary.avg_output_tps, None);
    }

    #[test]
    fn summary_uses_recorded_trace_and_median_samples() {
        let mut session = Session::new(std::path::Path::new("/ws"));
        session.created_at = 1_000;
        session.updated_at = 11_000;
        session.messages = vec![
            AgentMessage::User(UserMessage::new(UserContent::Text("q".into()), 1_000)),
            assistant_at(3_000, 1_000, 500, false),
        ];
        session.trace = SessionTrace {
            recorded: true,
            turns: 1,
            model_ms: 2_000,
            tool_ms: 500,
            wait_user_ms: 0,
            first_reply_ms: vec![300, 100, 200],
            first_token_ms: vec![100, 300],
            ..SessionTrace::default()
        };
        let summary = summarize_session(&session, Some(20_000));
        assert!(summary.recorded);
        assert_eq!(summary.total_ms, 19_000);
        assert_eq!(summary.turns, 1);
        assert_eq!(summary.model_ms, Some(2_000));
        assert_eq!(summary.tool_ms, Some(500));
        assert_eq!(summary.first_reply_ms, Some(200));
        assert_eq!(summary.first_token_ms, Some(200));
        assert_eq!(summary.avg_output_tps, Some(250.0));
    }

    #[test]
    fn summary_keeps_compacted_usage_totals() {
        let mut session = Session::new(std::path::Path::new("/ws"));
        session.created_at = 1_000;
        session.updated_at = 4_000;
        session.messages = vec![
            crate::compact::compaction_summary_message("summary", serde_json::json!({}), 2_000),
            AgentMessage::User(UserMessage::new(UserContent::Text("next".into()), 3_000)),
            assistant_at(3_500, 100, 40, false),
        ];
        session.trace = SessionTrace {
            recorded: true,
            turns: 3,
            compacted_input_tokens: 900,
            compacted_output_tokens: 300,
            compacted_tool_calls: 2,
            compacted_tool_failures: 1,
            ..SessionTrace::default()
        };
        let summary = summarize_session(&session, None);
        assert_eq!(summary.input_tokens, 1_000);
        assert_eq!(summary.output_tokens, 340);
        assert_eq!(summary.tool_calls, 2);
        assert_eq!(summary.tool_failures, 1);
        assert_eq!(summary.turns, 3);
    }

    #[test]
    fn subagent_tool_usage_counts_toward_totals_without_inflating_output_rate() {
        let mut session = Session::new(std::path::Path::new("/ws"));
        session.created_at = 1_000;
        session.updated_at = 4_000;
        session.messages = vec![
            AgentMessage::User(UserMessage::new(UserContent::Text("q".into()), 1_000)),
            assistant_at(2_000, 100, 40, true),
            AgentMessage::ToolResult(Box::new(ToolResultMessage {
                role: ToolResultRole,
                tool_call_id: "call-1".into(),
                tool_name: "subagent".into(),
                content: vec![Content::text("child report")],
                details: Some(serde_json::json!({"model_calls": 3, "model_ms": 900})),
                usage: Some(Usage {
                    input: 200,
                    output: 100,
                    cache_read: 50,
                    cache_write: 10,
                    total_tokens: 360,
                    ..Usage::zero()
                }),
                added_tool_names: Vec::new(),
                is_error: false,
                timestamp: 3_000,
            })),
        ];
        session.trace = SessionTrace {
            recorded: true,
            turns: 1,
            model_ms: 1_000,
            tool_ms: 2_000,
            ..SessionTrace::default()
        };
        let totals = transcript_totals(&session.messages);
        assert_eq!(totals.subagent_model_calls, 3);
        assert_eq!(totals.subagent_model_ms, 900);
        assert_eq!(totals.subagent_output_tokens, 100);
        let summary = summarize_session(&session, None);
        assert_eq!(summary.input_tokens, 360);
        assert_eq!(summary.output_tokens, 140);
        assert_eq!(summary.model_calls, 4);
        // Only the main assistant's 40 output tokens are divided by the main 1s model time.
        assert_eq!(summary.avg_output_tps, Some(40.0));
        let turns = summarize_turns(&session, None);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].input_tokens, 360);
        assert_eq!(turns[0].output_tokens, 140);
        assert_eq!(turns[0].tool_calls, 1);
    }

    #[test]
    fn elapsed_formatting_matches_compact_style() {
        assert_eq!(format_elapsed_ms(0), "0ms");
        assert_eq!(format_elapsed_ms(999), "999ms");
        assert_eq!(format_elapsed_ms(1_400), "1.4s");
        assert_eq!(format_elapsed_ms(12_000), "12s");
        assert_eq!(format_elapsed_ms(119_000), "1m59s");
        assert_eq!(format_elapsed_ms(10_620_000), "2h57m");
        assert_eq!(format_elapsed_ms(192 * 3_600_000 + 29 * 60_000), "192h29m");
    }

    #[test]
    fn turns_use_recorded_events_and_fall_back_to_message_timestamps() {
        let mut session = Session::new(std::path::Path::new("/ws"));
        session.messages = vec![
            AgentMessage::User(UserMessage::new(UserContent::Text("first".into()), 1_000)),
            assistant_at(2_000, 100, 20, true),
            AgentMessage::ToolResult(Box::new(ToolResultMessage {
                role: ToolResultRole,
                tool_call_id: "call-1".into(),
                tool_name: "read".into(),
                content: vec![Content::text("file body")],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                is_error: false,
                timestamp: 3_000,
            })),
            AgentMessage::User(UserMessage::new(UserContent::Text("second".into()), 4_000)),
            assistant_at(5_000, 200, 30, false),
        ];
        session.trace = SessionTrace {
            recorded: true,
            turns: 2,
            turn_traces: vec![crate::session::TurnTrace {
                turn: 1,
                mode: None,
                duration_ms: 2_400,
                model_ms: 1_500,
                tool_ms: 600,
                first_reply_ms: Some(900),
                first_token_ms: Some(300),
                events: vec![
                    crate::session::TraceEvent::Model {
                        at_ms: 900,
                        elapsed_ms: 900,
                        first_token_ms: Some(300),
                        input_tokens: 100,
                        output_tokens: 20,
                        tool_calls: 1,
                        stop_reason: "toolUse".into(),
                        error: None,
                    },
                    crate::session::TraceEvent::Tool {
                        at_ms: 2_100,
                        name: "read".into(),
                        summary: r#"{"path":"a.rs"}"#.into(),
                        elapsed_ms: 1_200,
                        is_error: false,
                    },
                ],
            }],
            ..SessionTrace::default()
        };

        let turns = summarize_turns(&session, None);
        assert_eq!(turns.len(), 2);
        let first = &turns[0];
        assert_eq!(first.index, 1);
        assert_eq!(first.prompt, "first");
        assert_eq!(first.duration_ms, 2_400);
        assert!(first.recorded);
        assert_eq!(first.model_ms, Some(1_500));
        assert_eq!(first.tool_ms, Some(600));
        assert_eq!(first.first_reply_ms, Some(900));
        assert_eq!(first.first_token_ms, Some(300));
        assert_eq!(first.tool_calls, 1);
        assert_eq!(first.tool_failures, 0);
        assert_eq!(first.input_tokens, 100);
        assert_eq!(first.output_tokens, 20);
        assert_eq!(first.message_indices, vec![0, 1, 2]);
        assert_eq!(first.events.len(), 2);
        assert!(matches!(
            &first.events[0].kind,
            TurnEventKind::Model { elapsed_ms: Some(900), tool_calls: 1, stop_reason, .. } if stop_reason == "toolUse"
        ));
        assert!(matches!(
            &first.events[1].kind,
            TurnEventKind::Tool { name, summary, elapsed_ms: Some(1_200), is_error: false }
                if name == "read" && summary == r#"{"path":"a.rs"}"#
        ));

        // The second turn has no recorded detail: derive counts and events from timestamps.
        let second = &turns[1];
        assert_eq!(second.index, 2);
        assert_eq!(second.prompt, "second");
        assert_eq!(second.duration_ms, 1_000);
        assert!(!second.recorded);
        assert_eq!(second.model_ms, None);
        assert_eq!(second.tool_ms, None);
        assert_eq!(second.input_tokens, 200);
        assert_eq!(second.output_tokens, 30);
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].at_ms, 1_000);
        assert!(matches!(
            &second.events[0].kind,
            TurnEventKind::Model { elapsed_ms: None, input_tokens: 200, output_tokens: 30, .. }
        ));

        // A live session ticks the last turn's duration and marks it active.
        let live = summarize_turns(&session, Some(6_500));
        assert!(live[1].active);
        assert_eq!(live[1].duration_ms, 2_500);
        assert!(!live[0].active);
        // Total duration sums active turns only (recorded 2.4s + live 2.5s).
        assert_eq!(summarize_session(&session, Some(6_500)).total_ms, 4_900);
        assert_eq!(summarize_session(&session, None).total_ms, 3_400);
    }
}
