//! Read-only subagent tool: delegates isolated exploration and review work to a child agent
//! that only sees `read`, a read-only shell and (for exploration) `web_search`.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rpi_agent::message::AgentMessage;
use rpi_agent::types::{BeforeToolCallResult, TextContentOrImage};
use rpi_agent::{
    AgentBuilder, AgentError, AgentEvent, AgentTool, AgentToolResult, BeforeToolCall,
    ToolResultPartial,
};
use rpi_ai::types::{Content, Schema, Tool, Usage};
use rpi_tools::{create_read_tool, ExecutionToolContext, OsExecutionEnv};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::agent::{Resolver, RunBinding};
use crate::config::{parse_thinking_level, preset_thinking_level, AppConfig, PresetLevel};
use crate::paths::AppPaths;

/// Model-facing tool name of the read-only subagent tool.
pub const SUBAGENT_TOOL: &str = "subagent";

/// Maximum number of child assistant replies before tools are blocked.
pub const MAX_SUBAGENT_TURNS: usize = 500;
/// Default wall-clock deadline of one delegated task (20 minutes).
pub const DEFAULT_SUBAGENT_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Maximum number of characters returned to the parent agent.
pub const MAX_SUBAGENT_OUTPUT_CHARS: usize = 16_000;
/// Minimum interval between streamed progress updates for one child task.
pub const SUBAGENT_UPDATE_THROTTLE: Duration = Duration::from_millis(500);
/// Maximum number of child agents running concurrently inside one parent turn.
pub const SUBAGENT_CONCURRENCY: usize = 4;

/// Serializes JSONL appends across concurrent subagents in the same process so lines never
/// interleave.
static SUBAGENT_LOG_LOCK: Mutex<()> = Mutex::new(());

/// One JSONL record written to `<1z home>/subagent-runs.jsonl` after every subagent invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRunRecord {
    pub timestamp: i64,
    pub date: String,
    pub session_id: String,
    pub workspace: String,
    pub kind: String,
    pub model: String,
    pub description: String,
    pub turns: usize,
    pub tool_calls: usize,
    pub tool_failures: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub elapsed_ms: u64,
    pub model_ms: u64,
    pub outcome: String,
    pub hit_limit: bool,
    pub truncated: bool,
}

const EXPLORE_TEMPLATE: &str = include_str!("../../../prompts/subagents/explore.md");
const REVIEW_TEMPLATE: &str = include_str!("../../../prompts/subagents/review.md");

const BUILTIN_REVIEW_RULE_TEMPLATES: &[(&str, &str)] = &[
    (
        "general",
        include_str!("../../../prompts/subagents/review-templates/general.md"),
    ),
    (
        "game-lua",
        include_str!("../../../prompts/subagents/review-templates/game-lua.md"),
    ),
];

/// A reusable review-rule template that can be loaded into `<workspace>/.1z/review.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRuleTemplate {
    /// Stable identifier (file stem, e.g. `"general"`, `"game-lua"`).
    pub id: String,
    /// Display title taken from the first `# Heading` line, falling back to `id`.
    pub title: String,
    /// Short one-line summary taken from the first body line.
    pub description: String,
    /// Markdown content written verbatim into `<workspace>/.1z/review.md`.
    pub content: String,
    /// True when loaded from `<1z home>/subagents/review-templates/` (new template or override).
    pub is_user: bool,
}

/// Lists all available review rule templates: built-in templates first (overridden by repo or
/// `~/.1z/subagents/review-templates/<id>.md` when present), followed by extra user templates
/// sorted alphabetically by id.
pub fn list_review_rule_templates(paths: &AppPaths) -> Vec<ReviewRuleTemplate> {
    let mut templates: Vec<ReviewRuleTemplate> = BUILTIN_REVIEW_RULE_TEMPLATES
        .iter()
        .map(|(id, builtin)| {
            let content = crate::prompt::repo_template_path(&format!(
                "subagents/review-templates/{id}.md"
            ))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| (*builtin).to_string());
            parse_review_rule_template(id, &content, false)
        })
        .collect();

    let user_dir = paths.user_review_templates_dir();
    if let Ok(entries) = std::fs::read_dir(&user_dir) {
        let mut user_files: Vec<(String, String)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_file() {
                    return None;
                }
                let is_md = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
                if !is_md {
                    return None;
                }
                let id = path.file_stem()?.to_str()?.trim().to_string();
                if id.is_empty() {
                    return None;
                }
                let content = std::fs::read_to_string(&path).ok()?;
                (!content.trim().is_empty()).then_some((id, content))
            })
            .collect();
        user_files.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, content) in user_files {
            let parsed = parse_review_rule_template(&id, &content, true);
            if let Some(existing) = templates.iter_mut().find(|item| item.id == id) {
                *existing = parsed;
            } else {
                templates.push(parsed);
            }
        }
    }
    templates
}

/// Reads `<workspace>/.1z/review.md` when present and non-empty.
pub fn load_project_review_rules(workspace: &Path) -> Option<String> {
    std::fs::read_to_string(AppPaths::project_review_rules_file(workspace))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Writes `template` into `<workspace>/.1z/review.md`, creating `.1z/` if needed.
pub fn apply_review_rule_template(
    workspace: &Path,
    template: &ReviewRuleTemplate,
) -> Result<PathBuf, String> {
    let target = AppPaths::project_review_rules_file(workspace);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    std::fs::write(&target, &template.content).map_err(|err| err.to_string())?;
    Ok(target)
}

/// Removes `<workspace>/.1z/review.md` when present.
pub fn clear_project_review_rules(workspace: &Path) -> Result<(), String> {
    let target = AppPaths::project_review_rules_file(workspace);
    match std::fs::remove_file(&target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

fn parse_review_rule_template(id: &str, content: &str, is_user: bool) -> ReviewRuleTemplate {
    let mut title: Option<String> = None;
    let mut description = String::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.chars().all(|c| matches!(c, '-' | '*' | '=')) {
            continue;
        }
        if let Some(heading) = line.strip_prefix("# ") {
            if title.is_none() {
                let heading = heading.trim();
                if !heading.is_empty() {
                    title = Some(heading.to_string());
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if description.is_empty() {
            let cleaned = line
                .trim_start_matches(['-', '*', '•', ' '])
                .trim();
            if !cleaned.is_empty() {
                description = crate::util::truncate_chars(cleaned, 100);
            }
        }
        if title.is_some() && !description.is_empty() {
            break;
        }
    }
    ReviewRuleTemplate {
        id: id.to_string(),
        title: title.unwrap_or_else(|| id.to_string()),
        description,
        content: content.to_string(),
        is_user,
    }
}

fn subagent_schema() -> Tool {
    Tool {
        name: SUBAGENT_TOOL.to_string(),
        description: "Delegate read-only codebase exploration or an independent review to an \
isolated subagent that has its own empty conversation and returns a concise report. It can read \
files, run strictly read-only shell queries and (for explore) search the web; it cannot modify \
files, edit, manage memory or call other subagents. The prompt must be self-contained."
            .to_string(),
        parameters: Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "3-10 word summary of the subtask, shown in the collapsed UI tool row."
                },
                "prompt": {
                    "type": "string",
                    "description": "Self-contained task instruction including the question, relevant paths/symbols, and expected output format. The subagent cannot see the parent conversation."
                },
                "kind": {
                    "type": "string",
                    "enum": ["explore", "review"],
                    "description": "Read-only specialization: 'explore' (default) for codebase investigation and search; 'review' for independent diff/code review."
                },
                "model": {
                    "type": "string",
                    "enum": ["fast", "inherit"],
                    "description": "'fast' uses the Easy preset / lower thinking level (default for explore); 'inherit' uses the parent session model (for review, uses the configured review model when set in settings, otherwise the parent session model)."
                }
            },
            "required": ["description", "prompt"],
            "additionalProperties": false
        })),
        constrained_sampling: None,
    }
}

/// Turn, timeout and output limits of one delegated task.
#[derive(Debug, Clone, Copy)]
pub struct SubagentLimits {
    pub max_turns: usize,
    pub timeout: Duration,
    pub max_output_chars: usize,
    pub update_throttle: Duration,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_turns: MAX_SUBAGENT_TURNS,
            timeout: DEFAULT_SUBAGENT_TIMEOUT,
            max_output_chars: MAX_SUBAGENT_OUTPUT_CHARS,
            update_throttle: SUBAGENT_UPDATE_THROTTLE,
        }
    }
}

/// Runtime dependencies of the subagent tool: everything it needs to build and drive a child
/// agent without resolving credentials on its own.
#[derive(Clone)]
pub struct SubagentRuntime {
    pub paths: AppPaths,
    pub workspace: PathBuf,
    pub session_id: String,
    pub turn_request_id: String,
    pub parent_binding: RunBinding,
    pub turn_config: AppConfig,
    pub resolver: Resolver,
    pub parent_budget: u64,
    pub concurrency: Arc<tokio::sync::Semaphore>,
}

/// The `subagent` tool. `schema_only` carries no runtime so it can be assembled in synchronous
/// schema/budget estimates; a real run uses [`SubagentTool::new`].
pub struct SubagentTool {
    schema: Tool,
    runtime: Option<SubagentRuntime>,
    limits: SubagentLimits,
}

impl SubagentTool {
    /// Schema-only instance used for prompt/tool schema token estimation.
    pub fn schema_only() -> Self {
        Self {
            schema: subagent_schema(),
            runtime: None,
            limits: SubagentLimits::default(),
        }
    }

    /// Runnable instance bound to one parent turn.
    pub fn new(runtime: SubagentRuntime) -> Self {
        Self {
            schema: subagent_schema(),
            runtime: Some(runtime),
            limits: SubagentLimits::default(),
        }
    }

    /// Overrides the step, timeout and output limits (used by tests).
    pub fn with_limits(mut self, limits: SubagentLimits) -> Self {
        self.limits = limits;
        self
    }
}

#[async_trait]
impl AgentTool for SubagentTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        SUBAGENT_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| AgentError::Tool("subagent 工具当前不可用".into()))?;
        execute_subagent(runtime, &self.limits, params, signal, on_update).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentKind {
    Explore,
    Review,
}

impl SubagentKind {
    fn id(self) -> &'static str {
        match self {
            SubagentKind::Explore => "explore",
            SubagentKind::Review => "review",
        }
    }

    fn label_zh(self) -> &'static str {
        match self {
            SubagentKind::Explore => "探索",
            SubagentKind::Review => "审查",
        }
    }

    fn default_model(self) -> SubagentModel {
        match self {
            SubagentKind::Explore => SubagentModel::Fast,
            SubagentKind::Review => SubagentModel::Inherit,
        }
    }

    fn builtin_template(self) -> &'static str {
        match self {
            SubagentKind::Explore => EXPLORE_TEMPLATE,
            SubagentKind::Review => REVIEW_TEMPLATE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentModel {
    Fast,
    Inherit,
}

#[derive(Debug, serde::Deserialize)]
struct SubagentParams {
    #[serde(default)]
    description: String,
    prompt: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

fn parse_kind(value: Option<&str>) -> Result<SubagentKind, String> {
    let normalized = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    match normalized.as_deref() {
        None | Some("explore") => Ok(SubagentKind::Explore),
        Some("review") => Ok(SubagentKind::Review),
        Some(other) => Err(format!("未知的 kind：{other}（可选 explore / review）")),
    }
}

fn parse_model(value: Option<&str>, kind: SubagentKind) -> Result<SubagentModel, String> {
    let normalized = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    match normalized.as_deref() {
        None => Ok(kind.default_model()),
        Some("fast") => Ok(SubagentModel::Fast),
        Some("inherit") => Ok(SubagentModel::Inherit),
        Some(other) => Err(format!("未知的 model：{other}（可选 fast / inherit）")),
    }
}

fn resolve_child_binding(
    runtime: &SubagentRuntime,
    kind: SubagentKind,
    choice: SubagentModel,
) -> RunBinding {
    if kind == SubagentKind::Review && !runtime.turn_config.subagent.review.is_empty() {
        return resolve_review_binding(runtime);
    }
    match choice {
        SubagentModel::Inherit => runtime.parent_binding.clone(),
        SubagentModel::Fast => resolve_fast_binding(runtime),
    }
}

fn resolve_fast_binding(runtime: &SubagentRuntime) -> RunBinding {
    let easy = &runtime.turn_config.presets.easy;
    let mut binding = if runtime.parent_binding.provider.id() == "faux" {
        runtime.parent_binding.clone()
    } else if let Some(model) = easy
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        let mut derived = runtime.turn_config.clone();
        derived.select_model(model);
        (runtime.resolver)(&derived).unwrap_or_else(|_| runtime.parent_binding.clone())
    } else {
        runtime.parent_binding.clone()
    };
    let levels = binding.model.supported_thinking_levels();
    let level = easy
        .thinking_level
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(parse_thinking_level)
        .filter(|level| levels.contains(level))
        .unwrap_or_else(|| preset_thinking_level(&levels, PresetLevel::Easy));
    binding.thinking_level = level;
    binding
}

fn resolve_review_binding(runtime: &SubagentRuntime) -> RunBinding {
    if runtime.parent_binding.provider.id() == "faux" {
        return runtime.parent_binding.clone();
    }
    let review = &runtime.turn_config.subagent.review;
    let mut binding = if let Some(model) = review
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        let mut derived = runtime.turn_config.clone();
        derived.select_model(model);
        match (runtime.resolver)(&derived) {
            Ok(resolved) => resolved,
            Err(err) => {
                eprintln!(
                    "subagent review model '{model}' unavailable, falling back to parent model: {err}"
                );
                return runtime.parent_binding.clone();
            }
        }
    } else {
        runtime.parent_binding.clone()
    };
    if let Some(level) = review
        .thinking_level
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(parse_thinking_level)
    {
        let levels = binding.model.supported_thinking_levels();
        if levels.contains(&level) {
            binding.thinking_level = level;
        }
    }
    binding
}

async fn execute_subagent(
    runtime: &SubagentRuntime,
    limits: &SubagentLimits,
    params: serde_json::Value,
    signal: CancellationToken,
    on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
) -> Result<AgentToolResult, AgentError> {
    let params: SubagentParams = serde_json::from_value(params)
        .map_err(|err| AgentError::Validation(format!("subagent 参数无效：{err}")))?;
    let kind = parse_kind(params.kind.as_deref()).map_err(AgentError::Validation)?;
    let model_choice = parse_model(params.model.as_deref(), kind).map_err(AgentError::Validation)?;
    if params.prompt.trim().is_empty() {
        return Err(AgentError::Validation("subagent: prompt 不能为空".into()));
    }
    let _permit = tokio::select! {
        biased;
        _ = signal.cancelled() => return Err(AgentError::Abort),
        permit = runtime.concurrency.clone().acquire_owned() => permit
            .map_err(|_| AgentError::Tool("子智能体并发控制已关闭".into()))?,
    };
    let binding = resolve_child_binding(runtime, kind, model_choice);
    let started = Instant::now();

    let env = Arc::new(OsExecutionEnv::with_cwd(runtime.workspace.clone()));
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
    let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
    let ctx = ExecutionToolContext::new(env_dyn, Some(mut_env));
    let (shell_name, shell_tool) = build_child_shell_tool(&ctx, &runtime.workspace);
    let read_options = rpi_tools::ReadToolOptions {
        image_processor: Some(Arc::new(crate::image::OriginalImageProcessor)),
        ..rpi_tools::ReadToolOptions::default()
    };
    let mut tools: Vec<Arc<dyn AgentTool>> = vec![create_read_tool(&ctx, Some(read_options)), shell_tool];
    if kind == SubagentKind::Explore {
        tools.push(Arc::new(crate::tools::WebSearchTool::new()));
    }
    let template = load_subagent_template(&runtime.paths, kind);
    let review_rules = (kind == SubagentKind::Review)
        .then(|| load_project_review_rules(&runtime.workspace))
        .flatten();
    let system_prompt = render_subagent_template(
        &template,
        &runtime.workspace,
        &shell_name,
        &crate::util::today_date(),
        review_rules.as_deref(),
    );
    let child_overhead = crate::util::estimate_tokens(&system_prompt)
        + tools
            .iter()
            .filter_map(|tool| serde_json::to_string(tool.schema()).ok())
            .map(|schema| crate::util::estimate_tokens(&schema))
            .sum::<u64>()
        + 16;
    let mut budget_candidates = vec![200_000u64];
    if binding.model.context_window > 0 {
        budget_candidates.push(binding.model.context_window);
    }
    if runtime.parent_budget > 0 {
        budget_candidates.push(runtime.parent_budget);
    }
    let child_budget = budget_candidates.into_iter().min().unwrap_or(200_000);
    let replay_thinking = rpi_ai::model::prior_reasoning_is_replayed(&binding.model);

    let hit_limit = Arc::new(AtomicBool::new(false));
    let before = child_before_tool_call(hit_limit.clone(), *limits);

    let provider = binding.provider.clone();
    let session_id = runtime.session_id.clone();
    let turn_request_id = runtime.turn_request_id.clone();
    let stream_fn = rpi_agent::async_stream_fn(move |model, ctx, opts| {
        let provider = provider.clone();
        let mut opts = opts.clone();
        crate::request_trace::apply_request_headers(
            &mut opts,
            &session_id,
            &turn_request_id,
            &model.id,
        );
        Box::pin(async move { provider.stream_simple(model, ctx, &opts).await })
    });
    let child_agent = AgentBuilder::new()
        .model(binding.model.clone())
        .thinking_level(binding.thinking_level)
        .system_prompt(system_prompt)
        .tools(tools)
        .messages(Vec::new())
        .convert_to_llm(crate::compact::convert_to_llm_with_budget(
            child_budget,
            child_overhead,
            replay_thinking,
        ))
        .async_stream_fn(stream_fn)
        .before_tool_call(before)
        .session_id(runtime.session_id.clone())
        .build()
        .map_err(|err| AgentError::Tool(format!("无法创建子智能体：{err}")))?;

    let mut progress = ChildProgress::new(kind, binding.model.id.clone(), started);
    let mut rx = child_agent.subscribe();
    let user_message = AgentMessage::User(rpi_ai::types::UserMessage::new(
        rpi_ai::types::UserContent::Text(params.prompt),
        crate::util::now_ms(),
    ));
    let mut prompt = Box::pin(child_agent.prompt_message(user_message));
    let timeout_sleep = tokio::time::sleep(limits.timeout);
    tokio::pin!(timeout_sleep);
    let mut cancelled = false;
    let mut timed_out = false;
    let mut rx_open = true;
    let prompt_result = loop {
        tokio::select! {
            biased;
            result = &mut prompt => break Some(result),
            event = rx.recv(), if rx_open => match event {
                Ok(event) => progress.handle_event(event, limits, &on_update),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => rx_open = false,
            },
            _ = signal.cancelled() => {
                cancelled = true;
                child_agent.abort();
                let _ = tokio::time::timeout(Duration::from_secs(2), &mut prompt).await;
                break None;
            }
            _ = &mut timeout_sleep => {
                timed_out = true;
                child_agent.abort();
                let _ = tokio::time::timeout(Duration::from_secs(2), &mut prompt).await;
                break None;
            }
        }
    };
    while let Ok(event) = rx.try_recv() {
        progress.handle_event(event, limits, &on_update);
    }

    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let hit_limit = hit_limit.load(Ordering::SeqCst);
    let total_usage = progress.usage.clone();
    let model_calls = progress.model_calls;
    let model_ms = progress.model_ms;
    let tool_calls = progress.tool_calls;
    let tool_failures = progress.tool_failures;

    let description = params.description.trim().to_string();
    let log_run = |outcome: &str, truncated: bool| {
        let stats = SubagentStats {
            model_calls,
            model_ms,
            tool_calls,
            tool_failures,
            elapsed_ms,
            truncated,
            hit_limit,
        };
        record_subagent_run(
            runtime,
            kind,
            &binding,
            &description,
            &stats,
            &total_usage,
            outcome,
        );
    };

    if cancelled {
        log_run("cancelled", false);
        return Err(AgentError::Abort);
    }
    if timed_out {
        let raw = if !progress.last_text.trim().is_empty() {
            progress.last_text.trim().to_string()
        } else if !progress.steps.is_empty() {
            progress.steps_summary()
        } else {
            "子智能体在超时前未产出任何输出".to_string()
        };
        let (content, truncated) = truncate_subagent_output(&raw, limits.max_output_chars);
        log_run("timeout", truncated);
        let mut details = subagent_details(
            kind,
            &binding,
            SubagentStats {
                model_calls,
                model_ms,
                tool_calls,
                tool_failures,
                elapsed_ms,
                truncated,
                hit_limit,
            },
        );
        details["failure_kind"] = serde_json::Value::String("timeout".to_string());
        return Err(AgentError::StructuredTool(Box::new(AgentToolResult {
            content: vec![TextContentOrImage::text(content)],
            details,
            usage: Some(total_usage),
            added_tool_names: Vec::new(),
            terminate: false,
        })));
    }
    match &prompt_result {
        None => {
            log_run("cancelled", false);
            return Err(AgentError::Abort);
        }
        Some(Err(err)) => {
            if matches!(err, AgentError::Abort) {
                log_run("cancelled", false);
                return Err(AgentError::Abort);
            }
            let (content, truncated) =
                truncate_subagent_output(&format!("子智能体运行出错：{err}"), limits.max_output_chars);
            log_run("failed", truncated);
            let mut details = subagent_details(
                kind,
                &binding,
                SubagentStats {
                    model_calls,
                    model_ms,
                    tool_calls,
                    tool_failures,
                    elapsed_ms,
                    truncated,
                    hit_limit,
                },
            );
            details["failure_kind"] = serde_json::Value::String("failed".to_string());
            return Err(AgentError::StructuredTool(Box::new(AgentToolResult {
                content: vec![TextContentOrImage::text(content)],
                details,
                usage: Some(total_usage),
                added_tool_names: Vec::new(),
                terminate: false,
            })));
        }
        Some(Ok(())) => {}
    }
    if let Some(error) = progress.last_model_error.clone() {
        let (content, truncated) =
            truncate_subagent_output(&format!("子智能体模型请求失败：{error}"), limits.max_output_chars);
        log_run("model_error", truncated);
        let mut details = subagent_details(
            kind,
            &binding,
            SubagentStats {
                model_calls,
                model_ms,
                tool_calls,
                tool_failures,
                elapsed_ms,
                truncated,
                hit_limit,
            },
        );
        details["failure_kind"] = serde_json::Value::String("model_error".to_string());
        return Err(AgentError::StructuredTool(Box::new(AgentToolResult {
            content: vec![TextContentOrImage::text(content)],
            details,
            usage: Some(total_usage),
            added_tool_names: Vec::new(),
            terminate: false,
        })));
    }

    let raw = if progress.last_text.trim().is_empty() {
        "子智能体未产出结论".to_string()
    } else {
        progress.last_text.trim().to_string()
    };
    let (content, truncated) = truncate_subagent_output(&raw, limits.max_output_chars);
    log_run("ok", truncated);
    let details = subagent_details(
        kind,
        &binding,
        SubagentStats {
            model_calls,
            model_ms,
            tool_calls,
            tool_failures,
            elapsed_ms,
            truncated,
            hit_limit,
        },
    );
    Ok(AgentToolResult {
        content: vec![TextContentOrImage::text(content)],
        details,
        usage: Some(total_usage),
        added_tool_names: Vec::new(),
        terminate: false,
    })
}

fn record_subagent_run(
    runtime: &SubagentRuntime,
    kind: SubagentKind,
    binding: &RunBinding,
    description: &str,
    stats: &SubagentStats,
    usage: &Usage,
    outcome: &str,
) {
    let record = SubagentRunRecord {
        timestamp: crate::util::now_ms(),
        date: crate::util::today_date(),
        session_id: runtime.session_id.clone(),
        workspace: runtime.workspace.to_string_lossy().into_owned(),
        kind: kind.id().to_string(),
        model: format!("{}/{}", binding.model.provider, binding.model.id),
        description: description.to_string(),
        turns: stats.model_calls,
        tool_calls: stats.tool_calls,
        tool_failures: stats.tool_failures,
        input_tokens: (usage.input + usage.cache_read + usage.cache_write).max(0),
        output_tokens: usage.output.max(0),
        elapsed_ms: stats.elapsed_ms,
        model_ms: stats.model_ms,
        outcome: outcome.to_string(),
        hit_limit: stats.hit_limit,
        truncated: stats.truncated,
    };
    if let Err(err) = append_subagent_run_record(&runtime.paths.subagent_runs_log(), &record) {
        eprintln!("failed to write subagent run log: {err}");
    }
}

fn append_subagent_run_record(path: &Path, record: &SubagentRunRecord) -> Result<(), String> {
    let line = serde_json::to_string(record).map_err(|err| err.to_string())?;
    let _guard = SUBAGENT_LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| err.to_string())?;
    writeln!(file, "{line}").map_err(|err| err.to_string())
}

struct SubagentStats {
    model_calls: usize,
    model_ms: u64,
    tool_calls: usize,
    tool_failures: usize,
    elapsed_ms: u64,
    truncated: bool,
    hit_limit: bool,
}

fn subagent_details(
    kind: SubagentKind,
    binding: &RunBinding,
    stats: SubagentStats,
) -> serde_json::Value {
    serde_json::json!({
        "kind": kind.id(),
        "model": format!("{}/{}", binding.model.provider, binding.model.id),
        "model_calls": stats.model_calls as u64,
        "model_ms": stats.model_ms,
        "tool_calls": stats.tool_calls as u64,
        "tool_failures": stats.tool_failures as u64,
        "elapsed_ms": stats.elapsed_ms,
        "truncated": stats.truncated,
        "hit_limit": stats.hit_limit,
    })
}

fn truncate_subagent_output(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false);
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str(&format!("\n\n[输出已截断，仅保留前 {max_chars} 字符]"));
    (truncated, true)
}

fn build_child_shell_tool(
    ctx: &ExecutionToolContext,
    workspace: &Path,
) -> (String, Arc<dyn AgentTool>) {
    let name = crate::agent::ptc_shell_tool_name();
    #[cfg(windows)]
    {
        if name == crate::tools::FASTSH_TOOL {
            if let Some(fastsh) = crate::tools::find_fastsh() {
                return (
                    name.to_string(),
                    Arc::new(crate::tools::FastshTool::new(
                        fastsh,
                        workspace.to_path_buf(),
                    )),
                );
            }
        }
        if name == "powershell" {
            return (name.to_string(), rpi_tools::create_powershell_tool(ctx));
        }
    }
    let _ = workspace;
    (name.to_string(), rpi_tools::create_bash_tool(ctx, None))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepStatus {
    Pending,
    Done,
    Failed,
}

struct ProgressStep {
    status: StepStatus,
    text: String,
}

struct ChildProgress {
    kind: SubagentKind,
    model_id: String,
    started: Instant,
    steps: Vec<ProgressStep>,
    step_by_call: HashMap<String, usize>,
    last_emit: Option<Instant>,
    last_text: String,
    last_model_error: Option<String>,
    usage: Usage,
    model_calls: usize,
    model_ms: u64,
    model_started_at: Option<Instant>,
    tool_calls: usize,
    tool_failures: usize,
}

impl ChildProgress {
    fn new(kind: SubagentKind, model_id: String, started: Instant) -> Self {
        Self {
            kind,
            model_id,
            started,
            steps: Vec::new(),
            step_by_call: HashMap::new(),
            last_emit: None,
            last_text: String::new(),
            last_model_error: None,
            usage: Usage::zero(),
            model_calls: 0,
            model_ms: 0,
            model_started_at: None,
            tool_calls: 0,
            tool_failures: 0,
        }
    }

    fn handle_event(
        &mut self,
        event: AgentEvent,
        limits: &SubagentLimits,
        on_update: &Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) {
        match event {
            AgentEvent::TurnStart => {
                if self.model_started_at.is_none() {
                    self.model_started_at = Some(Instant::now());
                }
            }
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                self.model_calls = self.model_calls.saturating_add(1);
                if let Some(started_at) = self.model_started_at.take() {
                    self.model_ms = self.model_ms.saturating_add(
                        started_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    );
                }
                self.usage.add(&assistant.usage);
                let text = assistant_text(&assistant.content);
                if !text.trim().is_empty() {
                    self.last_text = text;
                }
                if assistant.stop_reason == rpi_ai::types::StopReason::Error {
                    self.last_model_error = Some(
                        assistant
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "模型请求失败".to_string()),
                    );
                } else {
                    self.last_model_error = None;
                }
                self.maybe_emit(limits, on_update);
            }
            AgentEvent::TurnEnd { .. } => {
                self.model_started_at = Some(Instant::now());
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                let text = tool_step_text(&tool_name, &args);
                let index = self.steps.len();
                self.steps.push(ProgressStep {
                    status: StepStatus::Pending,
                    text,
                });
                self.step_by_call.insert(tool_call_id, index);
                self.maybe_emit(limits, on_update);
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                is_error,
                ..
            } => {
                if let Some(index) = self.step_by_call.remove(&tool_call_id) {
                    if let Some(step) = self.steps.get_mut(index) {
                        step.status = if is_error {
                            StepStatus::Failed
                        } else {
                            StepStatus::Done
                        };
                    }
                }
                self.tool_calls = self.tool_calls.saturating_add(1);
                if is_error {
                    self.tool_failures = self.tool_failures.saturating_add(1);
                }
                self.maybe_emit(limits, on_update);
            }
            _ => {}
        }
    }

    fn maybe_emit(
        &mut self,
        limits: &SubagentLimits,
        on_update: &Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) {
        let now = Instant::now();
        if self
            .last_emit
            .is_some_and(|last| now.duration_since(last) < limits.update_throttle)
        {
            return;
        }
        self.last_emit = Some(now);
        let progress = self.render_progress();
        on_update(AgentToolResult::text(progress));
    }

    fn render_progress(&self) -> String {
        let step_number = self.model_calls.max(1);
        let elapsed = self.started.elapsed().as_secs_f64();
        let mut out = if self.model_id.is_empty() {
            format!(
                "[{} · 第 {} 步 · {} 次工具 · {:.1}s]",
                self.kind.label_zh(),
                step_number,
                self.tool_calls,
                elapsed
            )
        } else {
            format!(
                "[{} · {} · 第 {} 步 · {} 次工具 · {:.1}s]",
                self.kind.label_zh(),
                self.model_id,
                step_number,
                self.tool_calls,
                elapsed
            )
        };
        let start = self.steps.len().saturating_sub(6);
        for step in &self.steps[start..] {
            out.push('\n');
            out.push_str(step_icon(step.status));
            out.push(' ');
            out.push_str(&step.text);
        }
        out
    }

    fn steps_summary(&self) -> String {
        self.steps
            .iter()
            .rev()
            .take(6)
            .rev()
            .map(|step| format!("{} {}", step_icon(step.status), step.text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn step_icon(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Pending => "▶",
        StepStatus::Done => "✓",
        StepStatus::Failed => "✗",
    }
}

fn assistant_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            Content::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tool_step_text(tool_name: &str, args: &serde_json::Value) -> String {
    let detail = match tool_name {
        "read" => args.get("path").and_then(|value| value.as_str()),
        "fastsh" | "bash" | "powershell" => args.get("command").and_then(|value| value.as_str()),
        "web_search" => args.get("query").and_then(|value| value.as_str()),
        _ => None,
    }
    .map(str::to_string)
    .or_else(|| serde_json::to_string(args).ok())
    .unwrap_or_default();
    let collapsed = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = if collapsed.is_empty() {
        tool_name.to_string()
    } else {
        format!("{tool_name} {collapsed}")
    };
    crate::util::truncate_chars(&line, 160)
}

fn child_before_tool_call(
    hit_limit: Arc<AtomicBool>,
    limits: SubagentLimits,
) -> BeforeToolCall {
    let soft_stopped_turn = Arc::new(AtomicUsize::new(0));
    Arc::new(move |ctx, _signal| {
        // `stream_assistant_response` appends the finalized assistant message to
        // `ctx.context.messages` before tool preparation runs, so counting assistant messages
        // yields the exact 1-based child turn number even when the loop reuses the same stack slot.
        let turn_count = ctx
            .context
            .messages
            .iter()
            .filter(|message| matches!(message, AgentMessage::Assistant(_)))
            .count()
            .max(1);
        let result = check_child_tool_call(
            turn_count,
            ctx.tool_call.name.as_str(),
            ctx.args,
            &soft_stopped_turn,
            &hit_limit,
            &limits,
        );
        Box::pin(async move { result })
    })
}

fn check_child_tool_call(
    turn_count: usize,
    tool_name: &str,
    args: &serde_json::Value,
    soft_stopped_turn: &AtomicUsize,
    hit_limit: &AtomicBool,
    limits: &SubagentLimits,
) -> Option<BeforeToolCallResult> {
    if turn_count >= limits.max_turns {
        hit_limit.store(true, Ordering::SeqCst);
        return Some(blocked_call(
            "已达到轮次上限，请立即基于已收集的信息输出最终精简结论，不要再调用工具。",
            true,
        ));
    }
    let prev_soft = soft_stopped_turn.load(Ordering::SeqCst);
    if prev_soft > 0 && turn_count > prev_soft {
        hit_limit.store(true, Ordering::SeqCst);
        return Some(blocked_call(
            "已达到轮次上限，请立即基于已收集的信息输出最终精简结论，不要再调用工具。",
            true,
        ));
    }
    if prev_soft > 0 || turn_count.saturating_add(1) >= limits.max_turns {
        let _ = soft_stopped_turn.compare_exchange(
            0,
            turn_count,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        hit_limit.store(true, Ordering::SeqCst);
        return Some(blocked_call(
            "已达到轮次上限，请立即基于已收集的信息输出最终精简结论，不要再调用工具。",
            false,
        ));
    }
    if !matches!(
        tool_name,
        "read" | "web_search" | "fastsh" | "bash" | "powershell"
    ) {
        return Some(blocked_call(
            &format!("只读子智能体不允许调用工具 {tool_name}"),
            false,
        ));
    }
    if matches!(tool_name, "fastsh" | "bash" | "powershell") {
        let command = args
            .get("command")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if let Err(reason) = validate_readonly_shell_command(command) {
            return Some(BeforeToolCallResult {
                block: true,
                reason: Some(format!(
                    "只读子智能体禁止该命令：{reason}。请改用只读查询或 read 工具。"
                )),
                terminate: false,
                args: None,
            });
        }
    }
    None
}

fn blocked_call(reason: &str, terminate: bool) -> BeforeToolCallResult {
    BeforeToolCallResult {
        block: true,
        reason: Some(reason.to_string()),
        terminate,
        args: None,
    }
}

fn subagent_template_candidates(paths: &AppPaths, kind: SubagentKind) -> Vec<PathBuf> {
    let mut candidates = vec![paths
        .home
        .join("subagents")
        .join(format!("{}.md", kind.id()))];
    if let Some(repo) = crate::prompt::repo_template_path(&format!("subagents/{}.md", kind.id())) {
        candidates.push(repo);
    }
    candidates
}

fn load_subagent_template(paths: &AppPaths, kind: SubagentKind) -> String {
    load_subagent_template_from(
        &subagent_template_candidates(paths, kind),
        kind.builtin_template(),
    )
}

fn load_subagent_template_from(candidates: &[PathBuf], builtin: &str) -> String {
    candidates
        .iter()
        .find_map(|path| {
            std::fs::read_to_string(path)
                .ok()
                .filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_else(|| builtin.to_string())
}

fn render_review_rules_section(rules: Option<&str>) -> String {
    let Some(rules) = rules.map(str::trim).filter(|text| !text.is_empty()) else {
        return String::new();
    };
    format!(
        "## Project Review Rules\n\
         The current workspace defines project-specific review rules in `.1z/review.md`. \
         Enforce every applicable rule below with higher priority than generic preferences, \
         and cite the violated rule when reporting findings.\n\n\
         {rules}"
    )
}

fn render_subagent_template(
    template: &str,
    workspace: &Path,
    shell_tool: &str,
    date: &str,
    review_rules: Option<&str>,
) -> String {
    let rendered = template
        .replace("{{workspace}}", &workspace.to_string_lossy())
        .replace("{{shell_tool}}", shell_tool)
        .replace("{{date}}", date);
    let section = render_review_rules_section(review_rules);
    if rendered.contains("{{review_rules}}") {
        if section.is_empty() {
            rendered
                .replace("\n{{review_rules}}", "")
                .replace("{{review_rules}}", "")
                .trim_end()
                .to_string()
        } else {
            rendered.replace("{{review_rules}}", &format!("\n{section}"))
        }
    } else if !section.is_empty() {
        format!("{}\n\n{section}", rendered.trim_end())
    } else {
        rendered
    }
}

const FORBIDDEN_WRITE_COMMANDS: &[&str] = &[
    "rm", "del", "rmdir", "mv", "cp", "mkdir", "touch", "chmod", "chown", "dd", "truncate", "ln",
    "mklink", "tee",
];

const FORBIDDEN_EXECUTORS: &[&str] = &[
    "cargo", "npm", "pnpm", "yarn", "pip", "pip3", "python", "python3", "node", "pwsh",
    "powershell", "bash", "sh", "make", "cmake",
];

const READONLY_COMMANDS: &[&str] = &[
    "rg", "fd", "ls", "dir", "cat", "type", "head", "tail", "wc", "stat", "file", "tree",
    "diff", "jq", "awk", "sed", "sort", "uniq", "cut", "tr", "grep", "find", "outline", "slice",
    "pwd", "which", "where", "echo", "git",
];

const READONLY_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "blame",
    "branch",
    "rev-parse",
    "ls-files",
    "grep",
    "describe",
    "shortlog",
    "merge-base",
    "cat-file",
    "ls-tree",
];

/// Validates a shell command for the read-only subagent.
///
/// Only read-only commands and pipelines of them are accepted; output redirection, command
/// substitution, subshells, file mutations, in-place edits, shell executors and non-whitelisted
/// git subcommands are rejected with a human-readable reason.
pub fn validate_readonly_shell_command(command: &str) -> Result<(), String> {
    let segments = split_shell_segments(command)?;
    let mut saw_command = false;
    for words in segments {
        if words.is_empty() {
            continue;
        }
        saw_command = true;
        validate_shell_segment(&words)?;
    }
    if !saw_command {
        return Err("命令为空".to_string());
    }
    Ok(())
}

fn push_word(current: &mut Vec<String>, word: &mut String, in_word: &mut bool) {
    if *in_word {
        current.push(std::mem::take(word));
        *in_word = false;
    }
}

fn is_shell_boundary(ch: Option<&char>) -> bool {
    match ch {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '|' | '&' | ';' | '\n' | '\r'),
    }
}

fn starts_with_chars(slice: &[char], target: &str) -> Option<usize> {
    let expected: Vec<char> = target.chars().collect();
    if slice.len() >= expected.len() && slice[..expected.len()] == expected[..] {
        Some(expected.len())
    } else {
        None
    }
}

/// Consumes harmless stderr/null redirections (`2>&1`, `[1|2]>[>]/dev/null`, `&>[>]/dev/null`)
/// when present at `chars[i]`, returning the next cursor index. Any other redirection returns
/// `None` so the caller rejects it.
fn try_consume_safe_redirection(
    chars: &[char],
    i: usize,
    word: &mut String,
    in_word: &mut bool,
) -> Option<usize> {
    let consume_dev_null = |start: usize| -> Option<usize> {
        let mut j = start;
        if chars.get(j) == Some(&'>') {
            j += 1;
        }
        while matches!(chars.get(j), Some(' ' | '\t')) {
            j += 1;
        }
        let len = starts_with_chars(&chars[j..], "/dev/null")?;
        let end = j + len;
        is_shell_boundary(chars.get(end)).then_some(end)
    };

    if chars[i] == '&' && chars.get(i + 1) == Some(&'>') && word.is_empty() {
        return consume_dev_null(i + 2);
    }
    if chars[i] == '>' {
        if word == "2" {
            if let Some(len) = starts_with_chars(&chars[i..], ">&1") {
                let end = i + len;
                if is_shell_boundary(chars.get(end)) {
                    word.clear();
                    *in_word = false;
                    return Some(end);
                }
            }
        }
        if word.is_empty() || word == "1" || word == "2" {
            if let Some(end) = consume_dev_null(i + 1) {
                word.clear();
                *in_word = false;
                return Some(end);
            }
        }
    }
    None
}

fn split_shell_segments(command: &str) -> Result<Vec<Vec<String>>, String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
                if i >= chars.len() {
                    return Err("命令引号未闭合".to_string());
                }
                i += 1;
            }
            '"' => {
                in_word = true;
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    if ch == '`' {
                        return Err("不允许命令替换或反引号".to_string());
                    }
                    if ch == '$' && chars.get(i + 1) == Some(&'(') {
                        return Err("不允许命令替换或子 shell".to_string());
                    }
                    if ch == '\\' && i + 1 < chars.len() {
                        word.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    word.push(ch);
                    i += 1;
                }
                if !closed {
                    return Err("命令引号未闭合".to_string());
                }
            }
            '\\' => {
                in_word = true;
                if i + 1 < chars.len() {
                    word.push(chars[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '`' => return Err("不允许命令替换或反引号".to_string()),
            '$' if chars.get(i + 1) == Some(&'(') => {
                return Err("不允许命令替换或子 shell".to_string());
            }
            '>' => {
                if let Some(next) =
                    try_consume_safe_redirection(&chars, i, &mut word, &mut in_word)
                {
                    i = next;
                    continue;
                }
                return Err("不允许输出重定向".to_string());
            }
            '<' if chars.get(i + 1) == Some(&'(') => {
                return Err("不允许进程替换".to_string());
            }
            '&' => {
                if chars.get(i + 1) == Some(&'&') {
                    push_word(&mut current, &mut word, &mut in_word);
                    if !current.is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    i += 2;
                } else if chars.get(i + 1) == Some(&'>') {
                    if let Some(next) =
                        try_consume_safe_redirection(&chars, i, &mut word, &mut in_word)
                    {
                        i = next;
                        continue;
                    }
                    return Err("不允许输出重定向".to_string());
                } else {
                    return Err("不允许后台执行".to_string());
                }
            }
            '|' => {
                push_word(&mut current, &mut word, &mut in_word);
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                i += if chars.get(i + 1) == Some(&'|') { 2 } else { 1 };
            }
            ';' | '\n' | '\r' => {
                push_word(&mut current, &mut word, &mut in_word);
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                i += 1;
            }
            '(' | ')' => return Err("不允许子 shell 或括号分组".to_string()),
            c if c.is_whitespace() => {
                push_word(&mut current, &mut word, &mut in_word);
                i += 1;
            }
            c => {
                in_word = true;
                word.push(c);
                i += 1;
            }
        }
    }
    push_word(&mut current, &mut word, &mut in_word);
    if !current.is_empty() {
        segments.push(current);
    }
    Ok(segments)
}

fn normalize_program(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn validate_shell_segment(words: &[String]) -> Result<(), String> {
    let Some(first) = words.first() else {
        return Ok(());
    };
    let program = normalize_program(first);
    if FORBIDDEN_WRITE_COMMANDS.contains(&program.as_str()) {
        return Err(format!("`{program}` 是写操作命令"));
    }
    if FORBIDDEN_EXECUTORS.contains(&program.as_str()) {
        return Err(format!("`{program}` 会执行构建或脚本"));
    }
    match program.as_str() {
        "git" => validate_git_segment(&words[1..]),
        "sed" => validate_sed_segment(&words[1..]),
        "find" => validate_find_segment(&words[1..]),
        "fd" => validate_fd_segment(&words[1..]),
        "sort" => validate_sort_segment(&words[1..]),
        "tree" => validate_tree_segment(&words[1..]),
        "rg" => validate_rg_segment(&words[1..]),
        "awk" => validate_awk_segment(&words[1..]),
        other if READONLY_COMMANDS.contains(&other) => Ok(()),
        other => Err(format!("命令 `{other}` 不在只读白名单内")),
    }
}

fn validate_git_segment(args: &[String]) -> Result<(), String> {
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if matches!(
            arg.as_str(),
            "--no-pager" | "--no-optional-locks" | "--literal-pathspecs"
        ) {
            index += 1;
            continue;
        }
        if arg == "-c" {
            return Err("不允许通过 git -c 覆盖配置".to_string());
        }
        if arg == "-C" {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            return Err(format!("git 全局选项 `{arg}` 不在只读白名单内"));
        }
        break;
    }
    if index >= args.len() {
        return Err("缺少 git 子命令".to_string());
    }
    let subcommand = args[index].as_str();
    let rest = &args[index + 1..];
    if !READONLY_GIT_SUBCOMMANDS.contains(&subcommand) {
        return Err(format!("git 子命令 `{subcommand}` 不在只读白名单内"));
    }
    if subcommand == "branch" {
        validate_git_branch(rest)?;
    }
    for arg in rest {
        let name = arg.split('=').next().unwrap_or(arg.as_str());
        if matches!(
            name,
            "--ext-diff" | "--textconv" | "--open-files-in-pager" | "--upload-pack"
        ) || name.starts_with("--output")
        {
            return Err(format!("不允许 git 选项 `{arg}`"));
        }
    }
    Ok(())
}

fn validate_git_branch(args: &[String]) -> Result<(), String> {
    let mut expect_value = false;
    for arg in args {
        if expect_value {
            expect_value = false;
            continue;
        }
        if let Some(flag) = arg.strip_prefix("--") {
            let name = flag.split('=').next().unwrap_or(flag);
            if matches!(
                name,
                "delete"
                    | "move"
                    | "copy"
                    | "edit-description"
                    | "set-upstream-to"
                    | "unset-upstream"
                    | "create-reflog"
                    | "force"
            ) {
                return Err(format!("git branch 选项 `{arg}` 会修改分支"));
            }
            if !flag.contains('=')
                && matches!(
                    name,
                    "contains" | "no-contains" | "merged" | "no-merged" | "points-at" | "sort" | "format"
                )
            {
                expect_value = true;
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            if short
                .chars()
                .any(|c| matches!(c, 'd' | 'D' | 'm' | 'M' | 'c' | 'C' | 'f'))
            {
                return Err(format!("git branch 选项 `{arg}` 会修改分支"));
            }
        } else {
            return Err(format!("git branch 不接受位置参数 `{arg}`"));
        }
    }
    Ok(())
}

fn validate_sed_segment(args: &[String]) -> Result<(), String> {
    let mut scripts: Vec<&str> = Vec::new();
    let mut expect_expr = false;
    let mut saw_double_dash = false;
    let mut first_positional: Option<&str> = None;

    for arg in args {
        if expect_expr {
            scripts.push(arg.as_str());
            expect_expr = false;
            continue;
        }
        if saw_double_dash {
            if first_positional.is_none() {
                first_positional = Some(arg.as_str());
            }
            continue;
        }
        if arg == "--" {
            saw_double_dash = true;
            continue;
        }
        if arg == "--in-place" || arg.starts_with("--in-place=") {
            return Err("sed 不允许原地编辑".to_string());
        }
        if arg == "--file" || arg.starts_with("--file=") {
            return Err("sed 不允许从脚本文件加载命令".to_string());
        }
        if arg == "--expression" {
            expect_expr = true;
            continue;
        }
        if let Some(expr) = arg.strip_prefix("--expression=") {
            scripts.push(expr);
            continue;
        }
        if let Some(short) = arg.strip_prefix('-') {
            if !short.starts_with('-') && !short.is_empty() {
                let mut chars = short.chars();
                while let Some(c) = chars.next() {
                    if c == 'i' {
                        return Err("sed 不允许原地编辑".to_string());
                    }
                    if c == 'f' {
                        return Err("sed 不允许从脚本文件加载命令".to_string());
                    }
                    if c == 'e' {
                        let rest = chars.as_str();
                        if rest.is_empty() {
                            expect_expr = true;
                        } else {
                            scripts.push(rest);
                        }
                        break;
                    }
                }
                continue;
            }
        }
        if !arg.starts_with('-') && first_positional.is_none() {
            first_positional = Some(arg.as_str());
        }
    }
    if scripts.is_empty() {
        if let Some(expr) = first_positional {
            scripts.push(expr);
        }
    }
    for script in scripts {
        validate_sed_script(script)?;
    }
    Ok(())
}

fn validate_sed_script(script: &str) -> Result<(), String> {
    let chars: Vec<char> = script.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len()
            && (chars[i].is_whitespace() || matches!(chars[i], ';' | '{' | '}'))
        {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        loop {
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }
            match chars[i] {
                '0'..='9' | '$' | ',' | '+' | '~' | '!' => i += 1,
                '/' => i = skip_sed_delimited(&chars, i + 1, '/'),
                '\\' if i + 1 < chars.len() => {
                    let delim = chars[i + 1];
                    i = skip_sed_delimited(&chars, i + 2, delim);
                }
                _ => break,
            }
        }
        if i >= chars.len() {
            break;
        }
        let cmd = chars[i];
        i += 1;
        match cmd {
            'w' | 'W' => return Err("sed 不允许 w/W 写文件命令".to_string()),
            'e' => return Err("sed 不允许 e 执行外部命令".to_string()),
            's' | 'y' => {
                if i < chars.len() {
                    let delim = chars[i];
                    i = skip_sed_delimited(&chars, i + 1, delim);
                    i = skip_sed_delimited(&chars, i, delim);
                    if cmd == 's' {
                        while i < chars.len()
                            && !matches!(chars[i], ';' | '\n' | '\r' | '}')
                        {
                            match chars[i] {
                                'w' | 'W' => {
                                    return Err("sed 替换命令不允许 w 写文件标志".to_string());
                                }
                                'e' => {
                                    return Err("sed 替换命令不允许 e 执行标志".to_string());
                                }
                                _ => i += 1,
                            }
                        }
                    }
                }
            }
            '{' | '}' | ';' => {}
            _ => {
                while i < chars.len() && !matches!(chars[i], ';' | '\n' | '\r' | '}') {
                    i += 1;
                }
            }
        }
    }
    Ok(())
}

fn skip_sed_delimited(chars: &[char], mut i: usize, delim: char) -> usize {
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if chars[i] == delim {
            return i + 1;
        }
        i += 1;
    }
    i
}

fn validate_find_segment(args: &[String]) -> Result<(), String> {
    for arg in args {
        if matches!(
            arg.as_str(),
            "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprint0"
                | "-fprintf" | "-fls"
        ) {
            return Err(format!("find 不允许写操作参数 `{arg}`"));
        }
    }
    Ok(())
}

fn validate_fd_segment(args: &[String]) -> Result<(), String> {
    for arg in args {
        let name = arg.split('=').next().unwrap_or(arg.as_str());
        if matches!(name, "--exec" | "--exec-batch") {
            return Err("fd 不允许执行外部命令".to_string());
        }
        if let Some(short) = arg.strip_prefix('-') {
            if !short.starts_with('-') && short.chars().any(|c| matches!(c, 'x' | 'X')) {
                return Err("fd 不允许执行外部命令".to_string());
            }
        }
    }
    Ok(())
}

fn validate_sort_segment(args: &[String]) -> Result<(), String> {
    for arg in args {
        let name = arg.split('=').next().unwrap_or(arg.as_str());
        if name == "--output" || name == "--compress-program" {
            return Err(format!("sort 不允许写操作参数 `{arg}`"));
        }
        if let Some(short) = arg.strip_prefix('-') {
            if !short.starts_with('-') && short.chars().any(|c| c == 'o') {
                return Err("sort 不允许写输出文件".to_string());
            }
        }
    }
    Ok(())
}

fn validate_tree_segment(args: &[String]) -> Result<(), String> {
    for arg in args {
        let name = arg.split('=').next().unwrap_or(arg.as_str());
        if name == "--output" {
            return Err("tree 不允许写输出文件".to_string());
        }
        if let Some(short) = arg.strip_prefix('-') {
            if !short.starts_with('-') && short.chars().any(|c| c == 'o') {
                return Err("tree 不允许写输出文件".to_string());
            }
        }
    }
    Ok(())
}

fn validate_rg_segment(args: &[String]) -> Result<(), String> {
    for arg in args {
        let name = arg.split('=').next().unwrap_or(arg.as_str());
        if matches!(name, "--pre" | "--pre-glob" | "--hostname-bin") {
            return Err(format!("rg 不允许执行外部命令 `{arg}`"));
        }
    }
    Ok(())
}

fn validate_awk_segment(args: &[String]) -> Result<(), String> {
    let mut programs: Vec<&str> = Vec::new();
    let mut expect_value = false;
    let mut expect_source = false;
    let mut saw_double_dash = false;
    let mut first_positional: Option<&str> = None;

    for arg in args {
        if expect_source {
            programs.push(arg.as_str());
            expect_source = false;
            continue;
        }
        if expect_value {
            expect_value = false;
            continue;
        }
        if saw_double_dash {
            if first_positional.is_none() {
                first_positional = Some(arg.as_str());
            }
            continue;
        }
        if arg == "--" {
            saw_double_dash = true;
            continue;
        }
        let name = arg.split('=').next().unwrap_or(arg.as_str());
        if matches!(name, "--file" | "--exec" | "-f" | "-E")
            || (!arg.starts_with("--") && (arg.starts_with("-f") || arg.starts_with("-E")))
        {
            return Err("awk 不允许从外部脚本文件加载命令".to_string());
        }
        if arg == "--source" || arg == "-e" {
            expect_source = true;
            continue;
        }
        if let Some(src) = arg.strip_prefix("--source=") {
            programs.push(src);
            continue;
        }
        if matches!(arg.as_str(), "-F" | "-v" | "--field-separator" | "--assign") {
            expect_value = true;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            continue;
        }
        if first_positional.is_none() {
            first_positional = Some(arg.as_str());
        }
    }
    if programs.is_empty() {
        if let Some(script) = first_positional {
            programs.push(script);
        }
    }
    for script in programs {
        validate_awk_program(script)?;
    }
    Ok(())
}

fn validate_awk_program(script: &str) -> Result<(), String> {
    let chars: Vec<char> = script.chars().collect();
    let mut i = 0usize;
    let mut in_print = false;
    let mut print_paren_depth = 0usize;
    // Whether `/` at the current position starts a regex literal rather than division.
    let mut slash_starts_regex = true;

    while i < chars.len() {
        let c = chars[i];
        match c {
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 2;
                        continue;
                    }
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                slash_starts_regex = false;
            }
            '/' if slash_starts_regex => {
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 2;
                        continue;
                    }
                    if chars[i] == '/' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                slash_starts_regex = false;
            }
            '(' => {
                if in_print {
                    print_paren_depth += 1;
                }
                slash_starts_regex = true;
                i += 1;
            }
            ')' => {
                if in_print {
                    print_paren_depth = print_paren_depth.saturating_sub(1);
                }
                slash_starts_regex = false;
                i += 1;
            }
            ';' | '\n' | '\r' | '{' | '}' => {
                in_print = false;
                print_paren_depth = 0;
                slash_starts_regex = true;
                i += 1;
            }
            '|' => {
                if chars.get(i + 1) == Some(&'|') {
                    slash_starts_regex = true;
                    i += 2;
                } else {
                    return Err("awk 不允许管道执行外部命令".to_string());
                }
            }
            '>' => {
                if chars.get(i + 1) == Some(&'>') {
                    return Err("awk 不允许追加写文件".to_string());
                }
                if chars.get(i + 1) == Some(&'=') {
                    slash_starts_regex = true;
                    i += 2;
                } else if in_print && print_paren_depth == 0 {
                    return Err("awk 不允许重定向写文件".to_string());
                } else {
                    slash_starts_regex = true;
                    i += 1;
                }
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                match ident.as_str() {
                    "system" => {
                        let mut j = i;
                        while j < chars.len() && chars[j].is_whitespace() {
                            j += 1;
                        }
                        if chars.get(j) == Some(&'(') {
                            return Err("awk 不允许调用 system() 执行命令".to_string());
                        }
                        slash_starts_regex = false;
                    }
                    "getline" => {
                        return Err("awk 不允许使用 getline".to_string());
                    }
                    "print" | "printf" => {
                        in_print = true;
                        print_paren_depth = 0;
                        slash_starts_regex = true;
                    }
                    "if" | "while" | "for" | "return" | "in" | "else" => {
                        slash_starts_regex = true;
                    }
                    _ => {
                        slash_starts_regex = false;
                    }
                }
            }
            c if c.is_ascii_digit() || c == ']' => {
                slash_starts_regex = false;
                i += 1;
            }
            c if c.is_whitespace() => {
                i += 1;
            }
            _ => {
                slash_starts_regex = true;
                i += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_shell_allows_read_only_queries_and_pipelines() {
        for command in [
            "rg foo crates/",
            "rg foo crates/ 2>/dev/null",
            "rg foo crates/ 2> /dev/null | head -n 10",
            "git diff 2>&1 | head -n 50",
            "find crates -name '*.rs' 2>/dev/null",
            "fd .rs",
            "rg foo | head -n 20",
            "git status",
            "git diff HEAD~1",
            "git log -n 5 --oneline",
            "sed -n '1,20p' a.rs",
            "sed -n '1,20p' windows_engine.rs",
            "sed 's/window/element/g' a.rs",
            "awk 'NR > 5 && $1 > 10 { print $1 }' a.txt",
            "awk '{ if ($1 > 10 || $2 > 20) print ($1 > 10) }' a.txt",
            "awk '/foo|bar/ { print $1 }' a.txt",
            "awk '$0 ~ /foo|bar/ { print $1 / 2 }' a.txt",
            "find crates -name '*.rs'",
            "echo \"a > b\"",
            "rg \"a|b\" crates/",
            "git branch --show-current",
        ] {
            assert!(
                validate_readonly_shell_command(command).is_ok(),
                "expected allowed: {command}"
            );
        }
    }

    #[test]
    fn readonly_shell_rejects_writes_executors_and_non_whitelisted_commands() {
        for command in [
            "rm -rf tmp",
            "echo x > a.txt",
            "echo x 2>err.txt",
            "echo x >/dev/null.txt",
            "cat a | tee b",
            "sed -i 's/a/b/' f",
            "sed -n '1,5w pwned.txt' Cargo.toml",
            "sed 's/a/b/w pwned.txt' Cargo.toml",
            "sed '1,10{s/a/b/g; w out.txt}' Cargo.toml",
            "sed '1e rm -rf tmp' Cargo.toml",
            "sed -f evil.sed Cargo.toml",
            "awk '{ print $1 > \"pwned.txt\" }' Cargo.toml",
            "awk '{ print $1 > out }' Cargo.toml",
            "awk '{ print $1 >> \"pwned.txt\" }' Cargo.toml",
            "awk '{ print $1 | \"sh\" }' Cargo.toml",
            "awk 'BEGIN { \"id\" | getline }' Cargo.toml",
            "awk --source 'BEGIN { system(\"id\") }' Cargo.toml",
            "awk -f evil.awk Cargo.toml",
            "git checkout -- .",
            "git commit -m x",
            "git branch -D foo",
            "git branch new-branch",
            "find . -delete",
            "find . -exec rm {} \\;",
            "python -c \"open('a','w')\"",
            "cargo test",
            "echo $(rm -rf tmp)",
            "echo `rm -rf tmp`",
            "fd -x rm {}",
            "rg --pre cat foo",
            "git diff --output=out.patch",
        ] {
            assert!(
                validate_readonly_shell_command(command).is_err(),
                "expected rejected: {command}"
            );
        }
    }

    #[test]
    fn subagent_template_prefers_user_override_then_repo_then_builtin() {
        let root =
            std::env::temp_dir().join(format!("1z-subagent-template-{}", crate::util::new_id("t")));
        let user = root.join("home").join("subagents").join("explore.md");
        let repo = root.join("repo").join("prompts").join("subagents").join("explore.md");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
        std::fs::write(&repo, "REPO TEMPLATE {{workspace}}").unwrap();
        let builtin = SubagentKind::Explore.builtin_template();
        assert!(builtin.contains("read-only exploration subagent"));

        // User override wins over the repo template.
        std::fs::write(&user, "USER TEMPLATE {{workspace}}").unwrap();
        let chosen = load_subagent_template_from(&[user.clone(), repo.clone()], builtin);
        assert_eq!(chosen, "USER TEMPLATE {{workspace}}");

        // An empty user override is skipped and the repo template is used.
        std::fs::write(&user, "  \n").unwrap();
        let chosen = load_subagent_template_from(&[user.clone(), repo.clone()], builtin);
        assert_eq!(chosen, "REPO TEMPLATE {{workspace}}");

        // With no non-empty override the built-in copy is used.
        std::fs::remove_file(&repo).unwrap();
        let chosen = load_subagent_template_from(&[user, repo], builtin);
        assert_eq!(chosen, builtin);

        let rendered = render_subagent_template(
            &chosen,
            Path::new("/ws/project"),
            "fastsh",
            "2026-12-21",
            None,
        );
        assert!(rendered.contains("/ws/project"));
        assert!(rendered.contains("fastsh"));
        assert!(rendered.contains("2026-12-21"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn review_rule_templates_load_override_apply_and_inject_into_review_prompt() {
        let root = std::env::temp_dir().join(format!(
            "1z-review-rules-test-{}",
            crate::util::new_id("t")
        ));
        let paths = AppPaths::at(root.join("home"));
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let builtins = list_review_rule_templates(&paths);
        let ids: Vec<&str> = builtins.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["general", "game-lua"]);
        assert!(builtins.iter().all(|t| !t.is_user && !t.title.is_empty() && !t.description.is_empty()));

        // User templates can both add new templates and override built-in ones.
        let user_dir = paths.user_review_templates_dir();
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(
            user_dir.join("general.md"),
            "# 自定义通用审查\n\n团队定制规则。\n",
        )
        .unwrap();
        std::fs::write(
            user_dir.join("custom-cpp.md"),
            "# UE C++ 审查\n\n关注 UPROPERTY 与 GC。\n",
        )
        .unwrap();
        let merged = list_review_rule_templates(&paths);
        let merged_ids: Vec<&str> = merged.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(merged_ids, vec!["general", "game-lua", "custom-cpp"]);
        assert!(merged[0].is_user);
        assert_eq!(merged[0].title, "自定义通用审查");
        assert!(!merged[1].is_user);
        assert!(merged[2].is_user);
        assert_eq!(merged[2].title, "UE C++ 审查");

        // Apply `game-lua` template to workspace and verify disk load & prompt injection.
        assert!(load_project_review_rules(&workspace).is_none());
        let written = apply_review_rule_template(&workspace, &merged[1]).unwrap();
        assert_eq!(written, AppPaths::project_review_rules_file(&workspace));
        let loaded = load_project_review_rules(&workspace).unwrap();
        assert!(loaded.contains("游戏客户端 Lua"));

        let without_rules = render_subagent_template(
            REVIEW_TEMPLATE,
            &workspace,
            "fastsh",
            "2026-12-22",
            None,
        );
        assert!(!without_rules.contains("{{review_rules}}"));
        assert!(!without_rules.contains("## Project Review Rules"));

        let with_rules = render_subagent_template(
            REVIEW_TEMPLATE,
            &workspace,
            "fastsh",
            "2026-12-22",
            Some(&loaded),
        );
        assert!(with_rules.contains("## Project Review Rules"));
        assert!(with_rules.contains("游戏客户端 Lua"));
        assert!(!with_rules.contains("{{review_rules}}"));

        // Custom review prompt without placeholder still gets the project rules appended.
        let custom_without_placeholder = render_subagent_template(
            "Custom review prompt for {{workspace}}",
            &workspace,
            "fastsh",
            "2026-12-22",
            Some("RULE-42: forbid raw unwrap"),
        );
        assert!(custom_without_placeholder.contains("## Project Review Rules"));
        assert!(custom_without_placeholder.contains("RULE-42"));

        clear_project_review_rules(&workspace).unwrap();
        assert!(load_project_review_rules(&workspace).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn long_subagent_output_is_truncated_with_marker() {
        let short = "a".repeat(10);
        assert_eq!(truncate_subagent_output(&short, 16_000), (short.clone(), false));
        let long = "b".repeat(20);
        let (text, truncated) = truncate_subagent_output(&long, 5);
        assert!(truncated);
        assert_eq!(text, "bbbbb\n\n[输出已截断，仅保留前 5 字符]");
    }

    #[test]
    fn subagent_schema_matches_between_schema_only_and_runtime() {
        let schema_only = SubagentTool::schema_only();
        let schema = schema_only.schema();
        assert_eq!(schema.name, SUBAGENT_TOOL);
        assert_eq!(schema.parameters.as_value()["required"], serde_json::json!(["description", "prompt"]));
        assert_eq!(schema.parameters.as_value()["additionalProperties"], serde_json::json!(false));
        assert_eq!(
            schema.parameters.as_value()["properties"]["kind"]["enum"],
            serde_json::json!(["explore", "review"])
        );
        assert_eq!(
            schema.parameters.as_value()["properties"]["model"]["enum"],
            serde_json::json!(["fast", "inherit"])
        );
        assert_eq!(schema.parameters, subagent_schema().parameters);
    }

    #[test]
    fn child_progress_step_number_never_decreases_when_tool_finishes() {
        let mut progress = ChildProgress::new(
            SubagentKind::Explore,
            "m-fast".to_string(),
            Instant::now(),
        );
        progress.model_calls = 1;
        progress.steps.push(ProgressStep {
            status: StepStatus::Pending,
            text: "read a.rs".to_string(),
        });
        let while_running = progress.render_progress();
        assert!(while_running.contains("第 1 步"), "{while_running}");
        assert!(while_running.contains("m-fast"), "{while_running}");
        progress.steps[0].status = StepStatus::Done;
        progress.tool_calls = 1;
        let after_done = progress.render_progress();
        assert!(after_done.contains("第 1 步"), "{after_done}");
    }

    struct DummyProvider {
        id: String,
        models: Vec<rpi_ai::Model>,
    }

    #[async_trait]
    impl rpi_ai::Provider for DummyProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn models(&self) -> &[rpi_ai::Model] {
            &self.models
        }

        async fn stream_simple(
            &self,
            _model: &rpi_ai::Model,
            _ctx: &rpi_ai::types::Context,
            _opts: &rpi_ai::provider::SimpleStreamOptions,
        ) -> rpi_ai::event_stream::AssistantMessageEventStream {
            unreachable!("resolve_child_binding tests do not stream")
        }
    }

    #[test]
    fn fast_child_binding_skips_resolver_when_easy_model_unset_and_uses_it_when_set() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = calls.clone();
        let faux = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new(),
        );
        let mut model = faux.default_model().clone();
        model.id = "m-parent".to_string();
        model.provider = "custom".to_string();
        model.reasoning = true;
        let mut easy_model = model.clone();
        easy_model.id = "m-easy".to_string();
        let provider: Arc<dyn rpi_ai::Provider> = Arc::new(DummyProvider {
            id: "custom".to_string(),
            models: vec![model.clone(), easy_model.clone()],
        });
        let parent_binding = RunBinding {
            provider: provider.clone(),
            model,
            thinking_level: rpi_ai::ThinkingLevel::High,
        };
        let easy_binding = RunBinding {
            provider: provider.clone(),
            model: easy_model,
            thinking_level: rpi_ai::ThinkingLevel::High,
        };
        let mut runtime = SubagentRuntime {
            paths: AppPaths::at(std::env::temp_dir().join("1z-subagent-fast-test")),
            workspace: std::env::temp_dir(),
            session_id: "s1".into(),
            turn_request_id: "r1".into(),
            parent_binding,
            turn_config: AppConfig::default(),
            resolver: Arc::new(move |cfg| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                assert_eq!(cfg.default_model.as_deref(), Some("m-easy"));
                Ok(easy_binding.clone())
            }),
            parent_budget: 100_000,
            concurrency: Arc::new(tokio::sync::Semaphore::new(SUBAGENT_CONCURRENCY)),
        };

        // Without an explicit Easy preset model, reuse the parent binding directly.
        let resolved = resolve_child_binding(&runtime, SubagentKind::Explore, SubagentModel::Fast);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(resolved.model.id, "m-parent");
        assert_eq!(resolved.thinking_level, rpi_ai::ThinkingLevel::Off);

        // With an explicit Easy preset model, resolve through the provided resolver.
        runtime.turn_config.presets.easy.model = Some("m-easy".into());
        let resolved = resolve_child_binding(&runtime, SubagentKind::Explore, SubagentModel::Fast);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(resolved.model.id, "m-easy");
        assert_eq!(resolved.thinking_level, rpi_ai::ThinkingLevel::Off);
    }

    #[test]
    fn review_child_binding_uses_configured_review_model_and_falls_back_to_parent() {
        let faux = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new(),
        );
        let mut parent_model = faux.default_model().clone();
        parent_model.id = "m-parent".to_string();
        parent_model.provider = "custom".to_string();
        parent_model.reasoning = true;
        let mut review_model = parent_model.clone();
        review_model.id = "m-review".to_string();
        let provider: Arc<dyn rpi_ai::Provider> = Arc::new(DummyProvider {
            id: "custom".to_string(),
            models: vec![parent_model.clone(), review_model.clone()],
        });
        let parent_binding = RunBinding {
            provider: provider.clone(),
            model: parent_model,
            thinking_level: rpi_ai::ThinkingLevel::Medium,
        };
        let review_binding = RunBinding {
            provider: provider.clone(),
            model: review_model,
            thinking_level: rpi_ai::ThinkingLevel::Low,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = calls.clone();
        let mut runtime = SubagentRuntime {
            paths: AppPaths::at(std::env::temp_dir().join("1z-subagent-review-test")),
            workspace: std::env::temp_dir(),
            session_id: "s1".into(),
            turn_request_id: "r1".into(),
            parent_binding,
            turn_config: AppConfig::default(),
            resolver: Arc::new(move |cfg| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                if cfg.default_model.as_deref() == Some("m-review") {
                    Ok(review_binding.clone())
                } else {
                    Err("model not available".to_string())
                }
            }),
            parent_budget: 100_000,
            concurrency: Arc::new(tokio::sync::Semaphore::new(SUBAGENT_CONCURRENCY)),
        };

        // Default (unset): review inherits the parent binding without invoking the resolver.
        let resolved = resolve_child_binding(&runtime, SubagentKind::Review, SubagentModel::Inherit);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(resolved.model.id, "m-parent");
        assert_eq!(resolved.thinking_level, rpi_ai::ThinkingLevel::Medium);

        // Configured review model: resolves via resolver and respects its default thinking level;
        // takes precedence even if the model argument is `fast`, while `explore` is unaffected.
        runtime.turn_config.subagent.review.model = Some("m-review".into());
        let resolved = resolve_child_binding(&runtime, SubagentKind::Review, SubagentModel::Inherit);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(resolved.model.id, "m-review");
        assert_eq!(resolved.thinking_level, rpi_ai::ThinkingLevel::Low);

        let resolved_fast =
            resolve_child_binding(&runtime, SubagentKind::Review, SubagentModel::Fast);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(resolved_fast.model.id, "m-review");

        let explore = resolve_child_binding(&runtime, SubagentKind::Explore, SubagentModel::Inherit);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(explore.model.id, "m-parent");

        // Explicit review thinking level overrides the resolved model's default when supported.
        runtime.turn_config.subagent.review.thinking_level = Some("high".into());
        let resolved = resolve_child_binding(&runtime, SubagentKind::Review, SubagentModel::Inherit);
        assert_eq!(resolved.model.id, "m-review");
        assert_eq!(resolved.thinking_level, rpi_ai::ThinkingLevel::High);

        // Unavailable / missing review model falls back cleanly to the parent binding unchanged.
        runtime.turn_config.subagent.review.model = Some("missing-provider/ghost".into());
        let fallback = resolve_child_binding(&runtime, SubagentKind::Review, SubagentModel::Inherit);
        assert_eq!(fallback.model.id, "m-parent");
        assert_eq!(fallback.thinking_level, rpi_ai::ThinkingLevel::Medium);

        // Thinking-level-only override (no model set) keeps the parent model with the configured level.
        runtime.turn_config.subagent.review.model = None;
        runtime.turn_config.subagent.review.thinking_level = Some("high".into());
        let tuned = resolve_child_binding(&runtime, SubagentKind::Review, SubagentModel::Inherit);
        assert_eq!(tuned.model.id, "m-parent");
        assert_eq!(tuned.thinking_level, rpi_ai::ThinkingLevel::High);
    }
}
