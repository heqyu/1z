//! `AskUserQuestion`: structured multiple-choice / free-text questions asked to the user mid-run.
//!
//! The tool blocks asynchronously on a oneshot channel owned by [`AskUserBroker`]. Frontends
//! answer through `AgentService::answer_question` (or `Request::AnswerQuestion` over the daemon
//! protocol), which resolves the pending request and broadcasts its resolution. Aborting the run
//! cancels the tool's `CancellationToken`, removing the pending request and waking the waiter.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_agent::types::TextContentOrImage;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::types::{Schema, Tool};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Model-facing name of the structured user question tool.
pub const ASK_USER_QUESTION_TOOL: &str = "AskUserQuestion";

/// Maximum questions per tool call.
pub const MAX_QUESTIONS_PER_CALL: usize = 4;
/// Minimum options per question.
pub const MIN_OPTIONS_PER_QUESTION: usize = 2;
/// Maximum options per question.
pub const MAX_OPTIONS_PER_QUESTION: usize = 4;

/// One selectable option of a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

/// One structured question presented to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestion {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

/// User's answer to one question. Skipped or cancelled questions carry no selection or custom text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom: Option<String>,
}

/// One resolved (or cancelled) tool call's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionOutcome {
    /// User submitted answers aligned by index with the requested questions.
    Answered(Vec<QuestionAnswer>),
    /// User explicitly skipped answering; the model should decide and proceed.
    Skipped,
    /// User or system aborted the current run; the run should stop.
    Cancelled,
}

impl QuestionOutcome {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

/// Snapshot of a question batch awaiting user input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestionRequest {
    pub question_id: String,
    pub tool_call_id: String,
    pub questions: Vec<UserQuestion>,
}

/// How a pending question batch finished, broadcast as `UiEvent::QuestionResolved`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionResolution {
    Answered,
    Skipped,
    Cancelled,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AskUserInput {
    questions: Vec<RawQuestion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawQuestion {
    question: String,
    header: String,
    options: Vec<RawOption>,
    #[serde(default, alias = "multi_select")]
    multi_select: bool,
}

#[derive(Debug, Deserialize)]
struct RawOption {
    label: String,
    #[serde(default)]
    description: String,
}

fn clean_field(value: &str, field: &str, max_chars: usize) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} 不能为空"));
    }
    Ok(crate::util::truncate_chars(trimmed, max_chars))
}

/// Parses and validates raw tool arguments into clean questions. Labels are unique within each
/// question and headers are unique within a call so answers map unambiguously.
pub fn parse_questions(params: &serde_json::Value) -> Result<Vec<UserQuestion>, String> {
    let input: AskUserInput =
        serde_json::from_value(params.clone()).map_err(|err| format!("参数格式不正确：{err}"))?;
    if input.questions.is_empty() {
        return Err("`questions` 至少需要 1 个问题".into());
    }
    if input.questions.len() > MAX_QUESTIONS_PER_CALL {
        return Err(format!(
            "`questions` 最多包含 {MAX_QUESTIONS_PER_CALL} 个问题，当前为 {}",
            input.questions.len()
        ));
    }
    let mut headers = HashSet::new();
    let mut questions = Vec::with_capacity(input.questions.len());
    for (index, raw) in input.questions.into_iter().enumerate() {
        let pos = index + 1;
        let header = clean_field(&raw.header, &format!("第 {pos} 题的 header"), 24)?;
        if !headers.insert(header.clone()) {
            return Err(format!(
                "第 {pos} 题的 header「{header}」与其他问题重复，请保持唯一"
            ));
        }
        let question = clean_field(&raw.question, &format!("第 {pos} 题的 question"), 2_000)?;
        if raw.options.len() < MIN_OPTIONS_PER_QUESTION
            || raw.options.len() > MAX_OPTIONS_PER_QUESTION
        {
            return Err(format!(
                "第 {pos} 题需要提供 {MIN_OPTIONS_PER_QUESTION}–{MAX_OPTIONS_PER_QUESTION} 个选项，当前为 {}",
                raw.options.len()
            ));
        }
        let mut labels = HashSet::new();
        let mut options = Vec::with_capacity(raw.options.len());
        for option in raw.options {
            let label = clean_field(&option.label, &format!("第 {pos} 题的选项 label"), 80)?;
            if label.eq_ignore_ascii_case("other") || label == "其他" {
                return Err(format!(
                    "第 {pos} 题的选项 label「{label}」为保留的自定义输入项，请改用具体选项名称"
                ));
            }
            if !labels.insert(label.clone()) {
                return Err(format!("第 {pos} 题的选项 label「{label}」重复"));
            }
            options.push(QuestionOption {
                label,
                description: crate::util::truncate_chars(option.description.trim(), 500),
            });
        }
        questions.push(UserQuestion {
            question,
            header,
            options,
            multi_select: raw.multi_select,
        });
    }
    Ok(questions)
}

/// Validates client-submitted answers against the original questions (defense in depth; the
/// broker checks only shape and completeness so free-text is never rejected for wording).
pub fn validate_answers(
    questions: &[UserQuestion],
    answers: &[QuestionAnswer],
) -> Result<(), String> {
    if answers.len() != questions.len() {
        return Err(format!(
            "答案数量（{}）与问题数量（{}）不一致",
            answers.len(),
            questions.len()
        ));
    }
    for (index, (question, answer)) in questions.iter().zip(answers.iter()).enumerate() {
        let valid: HashSet<&str> = question.options.iter().map(|o| o.label.as_str()).collect();
        let mut seen = HashSet::new();
        for label in &answer.selected {
            if !valid.contains(label.as_str()) {
                return Err(format!("第 {} 题包含无效选项「{label}」", index + 1));
            }
            if !seen.insert(label.as_str()) {
                return Err(format!("第 {} 题的选项「{label}」重复", index + 1));
            }
        }
        if !question.multi_select && answer.selected.len() > 1 {
            return Err(format!("第 {} 题为单选题，只能选择一个选项", index + 1));
        }
        if answer
            .custom
            .as_deref()
            .is_some_and(|s| s.chars().count() > 4_000)
        {
            return Err(format!("第 {} 题的补充说明过长", index + 1));
        }
    }
    Ok(())
}

/// Formats resolved answers as a concise, deterministic tool result for the model.
pub fn format_outcome_for_model(outcome: &QuestionOutcome, questions: &[UserQuestion]) -> String {
    match outcome {
        QuestionOutcome::Cancelled => {
            "The user aborted the question. Stop and wait for the user's next instruction.".into()
        }
        QuestionOutcome::Skipped => {
            "The user chose to skip answering. Make a sensible decision yourself based on the context, proceed, and mention your choice in your response."
                .into()
        }
        QuestionOutcome::Answered(answers) => {
            let mut lines = vec!["The user answered your question(s):".to_string()];
            for (index, question) in questions.iter().enumerate() {
                let Some(answer) = answers.get(index) else {
                    continue;
                };
                let mut parts = answer.selected.clone();
                if let Some(custom) = answer
                    .custom
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if parts.is_empty() {
                        parts.push(custom.to_string());
                    } else {
                        parts.push(format!("补充：{custom}"));
                    }
                }
                let value = if parts.is_empty() {
                    "（未作答）".to_string()
                } else {
                    parts.join("、")
                };
                lines.push(format!("- [{}] {}：{}", question.header, question.question, value));
            }
            lines.push("请根据以上选择继续执行，不要重复询问相同的问题。".to_string());
            lines.join("\n")
        }
    }
}

struct PendingEntry {
    request: PendingQuestionRequest,
    tx: oneshot::Sender<QuestionOutcome>,
}

#[derive(Default)]
struct BrokerState {
    /// Keyed by session id; each session has at most one outstanding question batch.
    pending: HashMap<String, PendingEntry>,
}

/// Owns pending user-question waiters for one `AgentService`.
#[derive(Default)]
pub struct AskUserBroker {
    state: Mutex<BrokerState>,
}

impl AskUserBroker {
    /// Registers a pending batch and returns the receiver plus the published snapshot entry.
    pub fn register(
        &self,
        session_id: &str,
        tool_call_id: &str,
        questions: Vec<UserQuestion>,
    ) -> Result<
        (
            String,
            PendingQuestionRequest,
            oneshot::Receiver<QuestionOutcome>,
        ),
        String,
    > {
        let question_id = crate::util::new_id("q");
        let request = PendingQuestionRequest {
            question_id: question_id.clone(),
            tool_call_id: tool_call_id.to_string(),
            questions,
        };
        let (tx, rx) = oneshot::channel();
        let mut state = self
            .state
            .lock()
            .map_err(|_| "提问状态已损坏".to_string())?;
        if state.pending.contains_key(session_id) {
            return Err("该会话已有正在等待回答的问题，请一次只调用一个问题批次".into());
        }
        state.pending.insert(
            session_id.to_string(),
            PendingEntry {
                request: request.clone(),
                tx,
            },
        );
        Ok((question_id, request, rx))
    }

    pub fn pending_for(&self, session_id: &str) -> Option<PendingQuestionRequest> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.pending.get(session_id).map(|e| e.request.clone()))
    }

    pub fn has_pending_for(&self, session_id: &str) -> bool {
        self.pending_for(session_id).is_some()
    }

    fn take_if_matching(
        &self,
        session_id: &str,
        question_id: &str,
    ) -> Result<Option<PendingEntry>, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "提问状态已损坏".to_string())?;
        if state
            .pending
            .get(session_id)
            .is_some_and(|entry| entry.request.question_id == question_id)
        {
            Ok(state.pending.remove(session_id))
        } else {
            Ok(None)
        }
    }

    pub fn answer(
        &self,
        session_id: &str,
        question_id: &str,
        answers: Vec<QuestionAnswer>,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "提问状态已损坏".to_string())?;
        let entry = state
            .pending
            .get(session_id)
            .ok_or_else(|| "该问题已处理或已失效".to_string())?;
        if entry.request.question_id != question_id {
            return Err("问题编号不匹配，该问题可能已被回答".into());
        }
        validate_answers(&entry.request.questions, &answers)?;
        if let Some(entry) = state.pending.remove(session_id) {
            let _ = entry.tx.send(QuestionOutcome::Answered(answers));
        }
        Ok(())
    }

    pub fn skip(&self, session_id: &str, question_id: &str) -> Result<(), String> {
        let entry = self.take_if_matching(session_id, question_id)?;
        match entry {
            Some(entry) => {
                let _ = entry.tx.send(QuestionOutcome::Skipped);
                Ok(())
            }
            None => Err("该问题已处理或已失效".into()),
        }
    }

    /// Cancels every pending question batch (used when the agent service shuts down).
    pub fn cancel_all(&self) {
        let entries: Vec<PendingEntry> = match self.state.lock() {
            Ok(mut state) => state.pending.drain().map(|(_, entry)| entry).collect(),
            Err(_) => Vec::new(),
        };
        for entry in entries {
            let _ = entry.tx.send(QuestionOutcome::Cancelled);
        }
    }

    /// Cancels the pending question for `session_id` if present. Never fails when absent so it
    /// can run on abort, run finish and delete paths.
    pub fn cancel_session(&self, session_id: &str) -> bool {
        let entry = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.pending.remove(session_id));
        if let Some(entry) = entry {
            let _ = entry.tx.send(QuestionOutcome::Cancelled);
            true
        } else {
            false
        }
    }
}

/// The `AskUserQuestion` tool. `execution_mode` is Sequential so that a parallel batch never
/// blocks unrelated tools behind user input or opens two competing question cards at once.
pub struct AskUserQuestionTool {
    schema: Tool,
    session_id: String,
    broker: Arc<AskUserBroker>,
    notify: Arc<dyn Fn(crate::agent::UiEvent) + Send + Sync>,
}

impl AskUserQuestionTool {
    pub fn new(
        session_id: String,
        broker: Arc<AskUserBroker>,
        notify: impl Fn(crate::agent::UiEvent) + Send + Sync + 'static,
    ) -> Self {
        let schema = Tool {
            name: ASK_USER_QUESTION_TOOL.to_string(),
            description: "Ask the user structured multiple-choice questions (with optional custom input and a Skip option) and wait for their answers before continuing. \
Use it when you must present discrete options or next steps, when you are blocked and need the user to choose a path forward, or when a decision from the user determines your next action \
(such as choosing between alternative implementations, confirming a product-impacting behavior, or resolving ambiguous requirements that cannot be discovered from code or docs). \
Do NOT use it for facts you can find yourself with tools, or when the user already gave a clear instruction. \
1-4 questions per call, 2-4 options each, `header` is a short tab label (max 12 chars recommended, unique per call), `multi_select` allows choosing multiple options. \
Users can always type a custom answer via Other or skip the question. After answers arrive, follow them instead of re-asking.".to_string(),
            parameters: Schema::new(serde_json::json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 4,
                        "description": "Questions to ask the user (1-4 items).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": {
                                    "type": "string",
                                    "description": "The complete question to ask, phrased clearly and concisely."
                                },
                                "header": {
                                    "type": "string",
                                    "description": "Short label (max 12 chars recommended), displayed as a tag/chip; unique across the call."
                                },
                                "options": {
                                    "type": "array",
                                    "minItems": 2,
                                    "maxItems": 4,
                                    "description": "The available choices (2-4 items). Do not add an 'Other' option; custom input is provided automatically.",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": {
                                                "type": "string",
                                                "description": "Concise choice label (1-5 words)."
                                            },
                                            "description": {
                                                "type": "string",
                                                "description": "Explanation of what this choice means or its trade-offs."
                                            }
                                        },
                                        "required": ["label", "description"],
                                        "additionalProperties": false
                                    }
                                },
                                "multiSelect": {
                                    "type": "boolean",
                                    "description": "Set to true to allow the user to select multiple options. Defaults to false.",
                                    "default": false
                                }
                            },
                            "required": ["question", "header", "options"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["questions"],
                "additionalProperties": false
            })),
            constrained_sampling: None,
        };
        Self {
            schema,
            session_id,
            broker,
            notify: Arc::new(notify),
        }
    }
}

#[async_trait]
impl AgentTool for AskUserQuestionTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        ASK_USER_QUESTION_TOOL
    }

    fn execution_mode(&self) -> rpi_agent::ToolExecutionMode {
        rpi_agent::ToolExecutionMode::Sequential
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let questions = parse_questions(&params).map_err(|err| {
            AgentError::Validation(format!("{ASK_USER_QUESTION_TOOL} 参数无效：{err}"))
        })?;
        let (_question_id, request, mut rx) = self
            .broker
            .register(&self.session_id, tool_call_id, questions.clone())
            .map_err(AgentError::Tool)?;

        (self.notify)(crate::agent::UiEvent::QuestionRequested {
            session_id: self.session_id.clone(),
            request: request.clone(),
        });

        let outcome = tokio::select! {
            biased;
            _ = signal.cancelled() => {
                let _ = self.broker.cancel_session(&self.session_id);
                QuestionOutcome::Cancelled
            }
            received = &mut rx => {
                received.unwrap_or(QuestionOutcome::Cancelled)
            }
        };

        if matches!(outcome, QuestionOutcome::Cancelled) {
            // Ensure stale UI cards clear even when the abort came from signal cancellation.
            (self.notify)(crate::agent::UiEvent::QuestionResolved {
                session_id: self.session_id.clone(),
                question_id: request.question_id.clone(),
                resolution: QuestionResolution::Cancelled,
            });
            return Err(AgentError::Abort);
        }

        let (resolution, text) = match &outcome {
            QuestionOutcome::Answered(_) => (
                QuestionResolution::Answered,
                format_outcome_for_model(&outcome, &questions),
            ),
            QuestionOutcome::Skipped => (
                QuestionResolution::Skipped,
                format_outcome_for_model(&outcome, &questions),
            ),
            QuestionOutcome::Cancelled => unreachable!(),
        };
        (self.notify)(crate::agent::UiEvent::QuestionResolved {
            session_id: self.session_id.clone(),
            question_id: request.question_id,
            resolution,
        });

        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(text)],
            details: serde_json::json!({
                "questions": questions,
                "outcome": match outcome {
                    QuestionOutcome::Answered(ref answers) => serde_json::json!({
                        "status": "answered",
                        "answers": answers,
                    }),
                    QuestionOutcome::Skipped => serde_json::json!({ "status": "skipped" }),
                    QuestionOutcome::Cancelled => serde_json::json!({ "status": "cancelled" }),
                },
            }),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_params() -> serde_json::Value {
        serde_json::json!({
            "questions": [
                {
                    "question": "采用哪种缓存方案？",
                    "header": "缓存方案",
                    "multiSelect": false,
                    "options": [
                        { "label": "内存缓存", "description": "最快但不持久" },
                        { "label": "Redis", "description": "支持多实例共享" }
                    ]
                },
                {
                    "question": "需要同时支持哪些端？",
                    "header": "平台",
                    "multiSelect": true,
                    "options": [
                        { "label": "桌面端", "description": "Windows / macOS" },
                        { "label": "CLI", "description": "命令行前端" }
                    ]
                }
            ]
        })
    }

    #[test]
    fn parses_and_formats_camel_case_input() {
        let questions = parse_questions(&sample_params()).unwrap();
        assert_eq!(questions.len(), 2);
        assert!(!questions[0].multi_select);
        assert!(questions[1].multi_select);
        let text = format_outcome_for_model(
            &QuestionOutcome::Answered(vec![
                QuestionAnswer {
                    selected: vec!["Redis".into()],
                    custom: None,
                },
                QuestionAnswer {
                    selected: vec!["CLI".into()],
                    custom: Some("优先命令行".into()),
                },
            ]),
            &questions,
        );
        assert!(text.contains("[缓存方案] 采用哪种缓存方案？：Redis"));
        assert!(text.contains("[平台] 需要同时支持哪些端？：CLI、补充：优先命令行"));
    }

    #[test]
    fn snake_case_multi_select_and_pure_custom_answer_are_supported() {
        let params = serde_json::json!({
            "questions": [{
                "question": "选哪些？",
                "header": "多选",
                "multi_select": true,
                "options": [{"label": "甲"}, {"label": "乙"}]
            }]
        });
        let questions = parse_questions(&params).unwrap();
        assert!(questions[0].multi_select);
        assert_eq!(questions[0].options[0].description, "");
        let text = format_outcome_for_model(
            &QuestionOutcome::Answered(vec![QuestionAnswer {
                selected: Vec::new(),
                custom: Some("我自己定".into()),
            }]),
            &questions,
        );
        assert!(text.contains("：我自己定"));
        assert!(!text.contains("补充："));
    }

    #[test]
    fn rejects_invalid_options_and_duplicate_headers() {
        let mut params = sample_params();
        params["questions"][0]["options"] = serde_json::json!([{ "label": "只有一个" }]);
        assert!(parse_questions(&params).is_err());

        let mut params = sample_params();
        params["questions"][1]["header"] = params["questions"][0]["header"].clone();
        assert!(parse_questions(&params).is_err());

        let mut params = sample_params();
        params["questions"][0]["options"] = serde_json::json!([
            { "label": "Other" },
            { "label": "有效项" }
        ]);
        assert!(parse_questions(&params).is_err());

        let mut params = sample_params();
        let first = params["questions"][0].clone();
        params["questions"] = serde_json::json!([first]);
        params["questions"][0]["options"] = serde_json::json!([]);
        assert!(parse_questions(&params).is_err());
    }

    #[test]
    fn validate_answers_rejects_mismatched_multi_select_and_unknown_labels() {
        let questions = parse_questions(&sample_params()).unwrap();
        assert!(validate_answers(
            &questions,
            &[QuestionAnswer::default(), QuestionAnswer::default()]
        )
        .is_ok());
        assert!(validate_answers(
            &questions,
            &[
                QuestionAnswer {
                    selected: vec!["内存缓存".into(), "Redis".into()],
                    custom: None,
                },
                QuestionAnswer::default(),
            ]
        )
        .is_err());
        assert!(validate_answers(
            &questions,
            &[
                QuestionAnswer {
                    selected: vec!["不存在".into()],
                    custom: None,
                },
                QuestionAnswer::default(),
            ]
        )
        .is_err());
    }

    #[tokio::test]
    async fn broker_answer_skip_and_cancel_resolve_waiters_once() {
        let broker = Arc::new(AskUserBroker::default());
        let (qid, _, rx) = broker
            .register("s1", "call-1", parse_questions(&sample_params()).unwrap())
            .unwrap();
        assert!(broker.has_pending_for("s1"));
        broker
            .answer(
                "s1",
                &qid,
                vec![QuestionAnswer::default(), QuestionAnswer::default()],
            )
            .unwrap();
        assert!(!broker.has_pending_for("s1"));
        assert!(matches!(rx.await.unwrap(), QuestionOutcome::Answered(_)));
        assert!(broker.skip("s1", &qid).is_err());

        let (qid2, _, rx2) = broker
            .register("s1", "call-2", parse_questions(&sample_params()).unwrap())
            .unwrap();
        broker.skip("s1", &qid2).unwrap();
        assert_eq!(rx2.await.unwrap(), QuestionOutcome::Skipped);

        broker
            .register("s1", "call-3", parse_questions(&sample_params()).unwrap())
            .unwrap();
        assert!(broker.cancel_session("s1"));
        assert!(!broker.cancel_session("s1"));
    }

    #[tokio::test]
    async fn tool_execute_resolves_with_answer_and_cancels_on_signal() {
        let broker = Arc::new(AskUserBroker::default());
        let events = Arc::new(Mutex::new(Vec::<crate::agent::UiEvent>::new()));
        let events_clone = events.clone();
        let tool = AskUserQuestionTool::new("s-tool".into(), broker.clone(), move |event| {
            events_clone.lock().unwrap().push(event);
        });
        assert_eq!(
            tool.execution_mode(),
            rpi_agent::ToolExecutionMode::Sequential
        );
        assert_eq!(tool.schema().name, ASK_USER_QUESTION_TOOL);

        let broker_bg = broker.clone();
        let handle = tokio::spawn(async move {
            tool.execute(
                "tc1",
                sample_params(),
                CancellationToken::new(),
                Arc::new(|_| {}),
            )
            .await
        });
        let qid = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(pending) = broker_bg.pending_for("s-tool") {
                    break pending.question_id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("question registered");
        broker
            .answer(
                "s-tool",
                &qid,
                vec![
                    QuestionAnswer {
                        selected: vec!["Redis".into()],
                        custom: None,
                    },
                    QuestionAnswer::default(),
                ],
            )
            .unwrap();
        let result = handle.await.unwrap().unwrap();
        let text = match &result.content[0] {
            TextContentOrImage::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("Redis"));

        // Cancellation path.
        let tool2 = AskUserQuestionTool::new("s-tool".into(), broker.clone(), |_| {});
        let token = CancellationToken::new();
        let child = token.child_token();
        let handle2 = tokio::spawn(async move {
            tool2
                .execute("tc2", sample_params(), child, Arc::new(|_| {}))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while broker.pending_for("s-tool").is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        token.cancel();
        let err = handle2.await.unwrap().unwrap_err();
        assert!(matches!(err, AgentError::Abort));
        assert!(!broker.has_pending_for("s-tool"));
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, crate::agent::UiEvent::QuestionResolved { .. })));
    }
}
