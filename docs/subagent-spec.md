# 只读 Subagent 设计与实现方案（Phase 1）

> 状态：已实现（Phase 1）。`docs/modes-spec.md`、`README.md` 已同步更新。

## 1. 目标与边界

### 本期目标
- 在 `collab`（人机协作）模式下提供内置 `subagent` 工具，使主智能体可以把**大范围代码探索**和**独立只读审查**委派给一次性隔离上下文的子智能体，避免探索噪音灌满主会话上下文。
- 支持同一轮并行派发多个子智能体（复用 `rpi-agent` 的 `execute_tool_calls_parallel`）。
- 停止 / 中断父任务时自动级联取消运行中的子智能体。
- 通过 `AgentTool::execute` 的 `on_update` 把子任务执行步骤流式推送到现有工具行与重连快照，**不改动 `PROTOCOL_VERSION`（保持 v4）与 SQLite 表结构**。
- 将子智能体的 Token 与模型调用次数计入右侧「轨迹」总统计，同时**不污染主会话的上下文进度条**。

### 明确不做（Non-Goals）
- 不支持写文件 / 编辑 / 修改记忆 / 改任务清单 / 连接 MCP。
- 不支持子智能体递归调用 `subagent`（严格单层深度 = 1）。
- 不进入 `ptc`（保持单 shell 工具）与 `blank`（保持无提示词裸模评测，避免内部子提示词污染）。
- 不做跨轮恢复（resume）、后台异步脱离父轮次运行或 Git Worktree 隔离。

---

## 2. 模式规则与文档调整

1. **`crates/onez-core/src/mode.rs`**
   - 给 `WorkMode` 增加能力判定方法：

```rust
/// Whether the read-only subagent tool is registered in this mode.
pub fn uses_subagent(self) -> bool {
    self == WorkMode::Collab
}
```

2. **`docs/modes-spec.md`**
   - 明确 `subagent` 仅在 `collab` 启用。
   - `blank` 工具集调整为「除 `subagent` 外的全部内置工具 + MCP」（`subagent` 内部包含引导提示词，不应混入裸模测试）。
   - `ptc` 保持单 shell 工具不变。

3. **既有测试同步**
   - `crates/onez-core/src/agent/tests/modes.rs` 当前断言 `assert_eq!(active_tool_names_for(WorkMode::Blank), active_tool_names());`。
   - 改为校验：`Collab` 包含 `subagent`，`Blank` 和 `Ptc` 不包含 `subagent`，且 `Blank` 与 `Collab` 去掉 `subagent` 后的工具名列表一致。

---

## 3. 工具定义与入参 Schema

新建模块 `crates/onez-core/src/subagent.rs`，导出 `pub const SUBAGENT_TOOL: &str = "subagent";`、`SubagentTool` 与 `SubagentRuntime`，并在 `crates/onez-core/src/lib.rs` 中声明。

### 参数 Schema

```json
{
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
      "description": "'fast' uses the Easy preset / lower thinking level (default for explore); 'inherit' uses the parent session model (default for review)."
    }
  },
  "required": ["description", "prompt"],
  "additionalProperties": false
}
```

### 字段语义
- `kind`：
  - `explore`（默认）：跨目录查找实现、追踪调用链、读大量文件 / 日志并提炼结论与精确文件路径 / 行号。
  - `review`：独立审阅工作区改动（`git status` / `git diff` + 关键上下文文件），按严重度输出具体缺陷与风险，不带父会话修改偏见；当工作区存在非空的 `<workspace>/.1z/review.md` 时自动注入为 `## Project Review Rules` 段落（支持内置 `general` / `game-lua` 及 `~/.1z/subagents/review-templates/*.md` 模板一键加载）。
- `model`：
  - 省略时按 `kind` 推导：`explore` 默认 `fast`，`review` 默认 `inherit`。

---

## 4. 核心架构与实现要点

### 4.1 解耦运行时与 Schema 估算

**约束**：`crates/onez-core/src/agent/context.rs` 中的 `builtin_tool_schema_tokens_for` 会在没有网络、没有模型 `RunBinding` 的同步上下文（UI 预览、预算估算）里调用 `build_tools`。

**改造方案**：
- 定义运行时上下文（放在 `crates/onez-core/src/subagent.rs`）：

```rust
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
```

- `SubagentTool` 持有 `runtime: Option<SubagentRuntime>`：
  - `SubagentTool::schema_only()` 用于 `builtin_tool_schema_tokens_for` 与纯 schema 检查，返回与运行期**完全一致的 `Tool` schema**；若被误调用 `execute`，直接返回错误。
  - `SubagentTool::new(runtime: SubagentRuntime)` 用于 `runner.rs` 真实运行。
  - 为便于单测覆盖步数 / 超时上限，可提供 `SubagentLimits`（含默认值 `Default`）并在 `SubagentTool` 上提供 `with_limits` 构造辅助。
- `crates/onez-core/src/agent/tools.rs`：
  - `active_tool_names_for(mode)`：在 `mode.uses_subagent()` 时追加 `SUBAGENT_TOOL`。
  - `build_tools(..., mode, subagent_runtime: Option<SubagentRuntime>)`：在 `mode.uses_subagent()` 时注册 `SubagentTool`（`Some(rt)` 走 `new`，`None` 走 `schema_only`）。
- `crates/onez-core/src/agent/runner.rs`：
  - 每轮创建一个 `Arc::new(tokio::sync::Semaphore::new(4))`（单轮最多 4 个子智能体并发执行，防止触发 API 限流或耗尽资源）。
  - 注意 `budget` 计算在 `build_tools` 之后还是之前：`runner.rs` 中可提前计算 `model_key` 与 `budget`（仅依赖 `resolved.model` 与 `turn_config`），再构造 `SubagentRuntime` 传入 `build_tools`。

### 4.2 模型解析（必须兼容 `FauxProvider` 测试）

**禁止**在 `SubagentTool` 内直接调用 `AppConfig::resolve()`，否则基于 `AgentService::with_resolver` 注入的 `FauxProvider` 端到端测试会失败。

解析规则：
1. `kind == Review` 且 `turn_config.subagent.review` 非空（桌面「设置 → 模型 → 代码审查子智能体」或 `~/.1z/config.json` 的 `subagent.review`）：
   - 若 `parent_binding.provider.id() == "faux"`：直接复用 `parent_binding`，确保 `FauxScript` 响应队列确定性。
   - 若 `subagent.review.model` 非空：从 `turn_config` 派生临时 `AppConfig` 并调用 `derived.select_model(model_key)`，经 `(runtime.resolver)(&derived)` 解析；若解析失败（如服务商/模型不存在或缺少凭证），记录诊断日志并自动回退到 `runtime.parent_binding`。
   - 若 `subagent.review.thinking_level` 非空且在目标模型 `supported_thinking_levels()` 内，则覆盖思考强度；否则沿用该模型的默认/已保存思考强度（仅配思考强度未配模型时作用于父模型）。
2. `model == Inherit`（含未配置 `subagent.review` 时的 `review`）：直接复用 `runtime.parent_binding`。
3. `model == Fast`：
   - 若 `parent_binding.provider.id() == "faux"`：直接复用 `parent_binding`（可把 `thinking_level` 降为 `preset_thinking_level(&levels, PresetLevel::Easy)`），确保 `FauxScript` 响应队列确定性。
   - 否则从 `turn_config` 派生一份临时 `AppConfig`：
     - 若 `turn_config.presets.easy.model` 非空，则调用 `derived.select_model(model_key)`；
     - 调用 `(runtime.resolver)(&derived)`；若解析失败（例如 Easy 预设对应的服务商未配置凭据），静默回退到 `runtime.parent_binding`；
     - 思考强度优先使用 `turn_config.presets.easy.thinking_level`（须在该模型 `supported_thinking_levels()` 内），否则取 `crate::config::preset_thinking_level(&levels, PresetLevel::Easy)`。

### 4.3 子智能体工具集与强制只读保护

子智能体内部工具集仅包含：
- `read`（复用 `create_read_tool` + `OriginalImageProcessor`）
- 平台 shell 工具（Windows 优先 `fastsh`，其次 `bash` / `powershell`；其他平台 `bash`）
- `web_search`（仅 `kind == Explore` 时注册；`review` 不注册）

**绝不注册**：`write`、`edit`、`todo_write`、`memory_*`、任何 MCP 工具、`subagent` 自身。

#### Shell 只读硬拦截（在子 `AgentBuilder::before_tool_call` 中实现）

不要只靠提示词约束只读。对 `fastsh` / `bash` / `powershell` 的 `command` 参数实现独立纯函数 `pub fn validate_readonly_shell_command(command: &str) -> Result<(), String>`：

- **拒绝**：
  - 引号外的输出重定向：`>`、`>>`、`1>`、`2>`、`&>`；命令 `tee`；
  - 命令替换或子 shell（如 `$(...)`、反引号）中存在写命令（或直接拒绝命令替换以简化安全边界）；
  - 写/删类命令：`rm`、`del`、`rmdir`、`mv`、`cp`、`mkdir`、`touch`、`chmod`、`chown`、`dd`、`truncate`、`ln`、`mklink`；
  - 原地编辑标志：`sed -i` / `sed --in-place`、`perl -i`、`find` 携带 `-delete` / `-exec` / `-execdir` / `-ok`；
  - 写操作型 `git` 子命令（采用白名单：仅放行 `status`、`diff`、`log`、`show`、`blame`、`branch`（禁止 `-d`/`-D`/`-m`/`-M`/`-c`/`-C`）、`rev-parse`、`ls-files`、`grep`、`describe`、`shortlog`、`merge-base`、`cat-file`、`ls-tree`）；
  - 任意构建/包管理/脚本执行器：`cargo`（`build`/`test`/`fmt`/`fix`/`clean`/`add` 等）、`npm`/`pnpm`/`yarn`/`pip`、`python`/`python3`/`node`/`pwsh`/`powershell`/`bash`/`sh`。
- **放行**：
  - 按引号外的 `|`、`&&`、`||`、`;` 拆分后的每段首命令在只读白名单内：`rg`、`fd`、`ls`、`dir`、`cat`、`type`、`head`、`tail`、`wc`、`stat`、`file`、`tree`、`diff`、`jq`、`awk`、`sed`（无 `-i`）、`sort`、`uniq`、`cut`、`tr`、`grep`、`find`（无写标志）、`outline`、`slice`、`pwd`、`which`、`where`、`echo`、以及上述白名单 `git` 子命令。
- 被拦截时返回：

```rust
BeforeToolCallResult {
    block: true,
    reason: Some(format!("只读子智能体禁止该命令：{reason}。请改用只读查询或 read 工具。")),
    terminate: false,
    args: None,
}
```

### 4.4 轮次上限、超时、上下文预算、取消级联与本地运行日志

默认限制常量（集中在 `subagent.rs` 顶部）：
- `MAX_SUBAGENT_TURNS: usize = 500`（子智能体模型回复轮次上限；不限制工具调用次数）
- `DEFAULT_SUBAGENT_TIMEOUT: Duration = Duration::from_secs(20 * 60)`（20 分钟兜底超时）
- `MAX_SUBAGENT_OUTPUT_CHARS: usize = 16_000`（返回给父智能体的最大字符数）
- `SUBAGENT_UPDATE_THROTTLE: Duration = Duration::from_millis(500)`

每次子智能体调用结束（无论 `ok` / `timeout` / `cancelled` / `model_error` / `failed`）都会以线程安全的追加模式写入一行 JSON 到 `<1z home>/subagent-runs.jsonl`（即 `~/.1z/subagent-runs.jsonl`，测试由 `AppPaths::at` 隔离），记录 `turns`、`tool_calls`、`tool_failures`、`input_tokens`、`output_tokens`、`elapsed_ms`、`model_ms`、`kind`、`model`、`description`、`workspace`、`session_id`、`outcome`、`hit_limit`、`truncated`、`timestamp`、`date`，用于基于长期真实数据校准上限。

实现机制（**无需修改 `pi-rust`**）：
1. **轮次软停 + 硬停**：
   - 在子 `Agent` 的 `before_tool_call` 钩子中按 `ctx.context.messages` 里已完成的 `AgentMessage::Assistant` 数量确定当前 1-based 轮次 `turn_count`。
   - 当 `turn_count + 1 >= max_turns` 时：
     - `before_tool_call` 记录 `soft_stopped_turn` 并返回 `block: true, terminate: false, reason: Some("已达到轮次上限，请立即基于已收集的信息输出最终精简结论，不要再调用工具。")`，引导子模型用最后一轮完成总结，避免丢失前面收集的发现。
   - 若到达 `turn_count >= max_turns` 或软停后的下一轮仍尝试调工具，返回 `block: true, terminate: true` 强制结束。
2. **父级取消 & 超时桥接**：
   - 在 `SubagentTool::execute(&self, _call_id, args, signal: CancellationToken, on_update)` 内：
     - 等待并发信号量时使用 `tokio::select!` 同时监听 `concurrency.acquire_owned()` 与 `signal.cancelled()`，确保排队等待期间也能立即取消。
     - 构造子 `Agent` 后，用 `tokio::select!` 并发驱动：
       - `prompt = child_agent.prompt_message(user_msg)`
       - `event = child_rx.recv()`（累加 usage、记录步骤、节流调用 `on_update`）
       - `signal.cancelled()` → 调用 `child_agent.abort()`，给最多 2s 排空后返回 `Err(AgentError::Abort)`（或结构化 cancelled 错误）。
       - `tokio::time::sleep(timeout)` → 调用 `child_agent.abort()`，提取最后一条已有助手输出或已收集步骤摘要，附带已消耗 `usage` 与 `details["failure_kind"] = "timeout"` 返回错误结果。
3. **子上下文预算**：
   - `child_budget` 取非零值中的最小值：`min(child_model.context_window, runtime.parent_budget, 200_000)`。
   - 子 `AgentBuilder` 传入 `.convert_to_llm(crate::compact::convert_to_llm_with_budget(child_budget, child_overhead, replay_thinking))`，避免读取大文件撑爆子模型上下文。
4. **网关请求头链路追踪**：
   - 子 `Agent` 的 `async_stream_fn` 必须调用：

```rust
crate::request_trace::apply_request_headers(
    &mut opts,
    &runtime.session_id,
    &runtime.turn_request_id,
    &model.id,
);
```

   - 子智能体的模型调用会自动归并到同一会话（`X-Conversation-ID` / `X-Session-Id`）和同一用户轮次（`X-Conversation-Request-ID` / `X-QA-Id`），单次调用仍生成独立 `X-Conversation-Message-ID` / `X-Model-Request-Id`。

### 4.5 流式进度（`on_update`）与最终结果

1. **流式进度格式**：
   - 消费 `child_rx` 的 `ToolExecutionStart` / `ToolExecutionEnd` / `MessageEnd`，按 `SUBAGENT_UPDATE_THROTTLE` 节流推送 `on_update(AgentToolResult::text(progress))`（保留最近 ~6 条步骤摘要）：

```text
[探索 · 第 3 步 · 5 次工具 · 4.2s]
✓ read crates/onez-core/src/agent/runner.rs
✓ fastsh rg "build_tools" crates/
▶ read crates/onez-core/src/agent/tools.rs
```

   - 该进度沿 `ToolExecutionUpdate` → `WireAgentEvent::ToolExecutionUpdate` → `RunSnapshot.tools[id].output` 自动同步到桌面端与断线重连快照，**不改协议**。

2. **最终 `AgentToolResult` 结构**：
   - `content`：提取子 `Agent` 最后一条非空 `AssistantMessage` 的文本；若为空则说明子任务未产出结论；超过 `MAX_SUBAGENT_OUTPUT_CHARS` 时截断并追加 `[输出已截断，仅保留前 16000 字符]`。
   - `usage`：累加子智能体所有 `AssistantMessage` 的 `Usage`（`input`、`output`、`cache_read`、`cache_write`、`total_tokens`），写入 `AgentToolResult.usage = Some(total_usage)`。
   - `details`：写入结构化元数据（经 `create_tool_result_message` 自动持久化到 `ToolResultMessage.details` / SQLite `message_payloads`）：

```json
{
  "kind": "explore",
  "model": "provider/model-id",
  "model_calls": 4,
  "model_ms": 3820,
  "tool_calls": 7,
  "tool_failures": 0,
  "elapsed_ms": 5140,
  "truncated": false,
  "hit_limit": false
}
```

   - **安全性已核实**：`session.rs::context_tokens_with_overhead_for` 仅基于 `AssistantMessage.usage.context_tokens()` 与 `ToolResult.content` 估算主上下文占用，不会把 `ToolResultMessage.usage` 计入主会话上下文进度条；`compact.rs` 也只把 `ToolResult.content` 投影给模型。

---

## 5. 提示词模板设计

复用 `crates/onez-core/src/prompt.rs::repo_template_path` 实现三级加载优先级：
`~/.1z/subagents/<kind>.md` → 仓库 `prompts/subagents/<kind>.md` → `include_str!` 内置副本（空文件跳过）。

支持最小占位符：`{{workspace}}`、`{{shell_tool}}`、`{{date}}`。

### 5.1 `prompts/subagents/explore.md`（参考草稿）

```markdown
You are a read-only exploration subagent for 1z.
Your job is to inspect the workspace thoroughly and return a concise, verified answer to the parent agent. You cannot modify files and have no access to the parent conversation history.

## Environment
- Workspace: {{workspace}}
- Shell tool: {{shell_tool}} (read-only commands only)
- Date: {{date}}

## Rules
- Issue independent read/search calls in parallel whenever possible.
- Never invent file paths, line numbers, symbol names, or command output. Only report what you directly observed.
- Do not attempt to modify files or run build/write commands.
- Stop investigating once you have enough verified evidence to answer the prompt accurately.

## Output format
- Lead with a direct answer in 1-3 sentences.
- List the exact relevant files, line ranges, and key symbols.
- Keep the response compact and high-signal; quote only the minimal lines needed, never dump whole files.
- Reply in the same language as the task prompt.
```

### 5.2 `prompts/subagents/review.md`（参考草稿）

```markdown
You are an independent read-only code review subagent for 1z.
Your job is to inspect the workspace changes and surrounding code objectively without the author's bias, and report real bugs, regressions, edge cases, or design risks.

## Environment
- Workspace: {{workspace}}
- Shell tool: {{shell_tool}} (read-only commands only)
- Date: {{date}}

## Rules
- Start by inspecting `git status` and `git diff` (or the files named in the prompt), then read surrounding context as needed.
- Focus on correctness, concurrency/cancellation, error handling, invariants, and missing tests rather than style nitpicks.
- Never invent issues or fabricate line numbers. Verify every finding against actual file contents.
- Do not attempt to modify files.

## Output format
- Group findings by severity: Blocker / Risk / Suggestion.
- For each finding include: `path:line`, concise explanation of the failure mode, and a concrete fix direction.
- If no substantive issues are found, state that clearly and briefly note what was checked and any unverified areas.
- Reply in the same language as the task prompt.
```

### 5.3 `prompts/modes/collab.md` 新增指引

在 `## Tools` 段追加以下约束，防止模型把简单查找过度委派给子智能体：

```markdown
- Use `subagent` selectively for read-only delegation that benefits from an isolated context: open-ended cross-directory exploration, tracing unfamiliar call chains across many files, inspecting large logs, running independent parallel investigations, or an unbiased diff review (`kind: "review"`).
- Do NOT use `subagent` when you already know the target file(s) or can answer with 1-3 direct `read`/search calls; handle small lookups directly for speed.
- Every `subagent` call starts with an empty conversation: make `prompt` self-contained with the exact question, relevant paths/symbols, and expected return format.
```

---

## 6. 轨迹统计与桌面端适配

### 6.1 轨迹统计（`crates/onez-core/src/trace.rs`）

1. 扩展 `TranscriptTotals`：
   - 保留现有 `input_tokens`、`output_tokens`、`tool_calls`、`tool_failures`；
   - 增加 `subagent_model_calls: u64`、`subagent_output_tokens: u64`、`subagent_model_ms: u64`。
2. 在 `transcript_totals(messages)` 中处理 `AgentMessage::ToolResult(result)`：
   - 若 `result.usage` 为 `Some(usage)`：把 `(usage.input + usage.cache_read + usage.cache_write).max(0)` 累加到 `input_tokens`，把 `usage.output.max(0)` 累加到 `output_tokens` 和 `subagent_output_tokens`；
   - 若 `result.details` 包含整数 `model_calls` / `model_ms`，累加到 `subagent_model_calls` / `subagent_model_ms`。
3. 在 `summarize_session` 与 `summarize_turns` 中：
   - `model_calls` = 主会话助手消息数 + `totals.subagent_model_calls`；
   - `input_tokens` / `output_tokens` 直接复用包含子智能体后的 `totals`；
   - **【防踩坑】`avg_output_tps` 计算**：
     - 主会话 `trace.model_ms` 不包含子智能体模型耗时（子智能体耗时落在 `trace.tool_ms` 中）。
     - 计算 `avg_output_tps` 时，应使用主会话助手的输出 tokens 除以 `trace.model_ms`（`main_output_tokens = output_tokens.saturating_sub(totals.subagent_output_tokens)`），**切勿**把包含子智能体的总 `output_tokens` 直接除以主会话 `trace.model_ms`，否则输出速率会虚高。

### 6.2 桌面端展示（`crates/onez-desktop/src/app.rs` & `chat/process.rs`）

1. `crates/onez-desktop/src/app.rs`：
   - `tool_label("subagent") => "子智能体"`
   - `tool_icon("subagent") => IconName::ListTree`
   - `tool_summary("subagent", args)`：
     - **【防踩坑】** `tool_summary` 当前在函数开头（`match name` 之前）会直接提前返回 `args.get("description")`。需要把 `"subagent"` 放在提前返回之前（或分支内部），拼成 `"[探索] <description>"` / `"[审查] <description>"`（缺省 `description` 时截取 `prompt` 前 56 字符）。
2. `crates/onez-desktop/src/chat/process.rs`：
   - 展开工具输出时，对 `call.name == "subagent"` 将截断上限从 `3600` 放宽到 `8000` 字符，避免完整探索/审查结论在详情区被截得太短。

---

## 7. 修改文件清单

| 文件 | 改动内容 |
| --- | --- |
| `prompts/subagents/explore.md` | 新增探索子智能体内置提示词模板 |
| `prompts/subagents/review.md` | 新增审查子智能体内置提示词模板 |
| `prompts/modes/collab.md` | 在 `## Tools` 补充 `subagent` 委派门槛与使用规则 |
| `crates/onez-core/src/mode.rs` | 新增 `WorkMode::uses_subagent` 与单元测试 |
| `crates/onez-core/src/subagent.rs` | 新增：`SubagentTool`、`SubagentRuntime`、`SubagentLimits`、只读 shell 校验器、模板加载、步数/超时/取消/流式进度、usage 与 details 汇总 |
| `crates/onez-core/src/lib.rs` | 声明并按需导出 `subagent` 模块 |
| `crates/onez-core/src/agent/tools.rs` | `active_tool_names_for` 与 `build_tools` 接入 `SubagentTool`（支持 `Option<SubagentRuntime>`） |
| `crates/onez-core/src/agent/runner.rs` | 提前计算 `budget`，每轮构造 `SubagentRuntime`（含并发信号量与 `turn_request_id`）传给 `build_tools` |
| `crates/onez-core/src/agent/context.rs` | `builtin_tool_schema_tokens_for` 传 `None` 使用 `schema_only` 估算真实 schema token |
| `crates/onez-core/src/trace.rs` | 汇总 `ToolResultMessage.usage` 与 `details.model_calls`，并保持 `avg_output_tps` 计算准确 |
| `crates/onez-desktop/src/app.rs` | 补齐 `tool_label` / `tool_icon` / `tool_summary` 对 `subagent` 的映射 |
| `crates/onez-desktop/src/chat/process.rs` | 放宽 `subagent` 展开输出截断上限至 `8000` 字符 |
| `docs/modes-spec.md` & `README.md` | 更新模式工具集表格与功能文档 |

---

## 8. 验收标准与测试清单

### 自动化测试

1. **纯单元测试（`crates/onez-core/src/subagent.rs`）**
   - `validate_readonly_shell_command`：
     - 放行：`rg foo crates/`、`fd .rs`、`rg foo | head -n 20`、`git status`、`git diff HEAD~1`、`git log -n 5 --oneline`、`sed -n '1,20p' a.rs`、`find crates -name '*.rs'`。
     - 拒绝：`rm -rf tmp`、`echo x > a.txt`、`cat a | tee b`、`sed -i 's/a/b/' f`、`git checkout -- .`、`git commit -m x`、`git branch -D foo`、`find . -delete`、`python -c "open('a','w')"`、`cargo test`。
   - 模板加载优先级：`~/.1z/subagents/explore.md` > 仓库 `prompts/subagents/explore.md` > 内置副本；空覆盖文件跳过。
   - 超长输出截断与截断标记。

2. **模式与上下文测试（`crates/onez-core/src/agent/tests/modes.rs`）**
   - `active_tool_names_for(WorkMode::Collab)` 含 `subagent`；`WorkMode::Ptc` 和 `WorkMode::Blank` 不含 `subagent`。
   - `builtin_tool_schema_tokens_for(..., WorkMode::Collab)` 能在无模型凭据下正常计算且高于 `WorkMode::Blank`。

3. **服务级端到端测试（新增 `crates/onez-core/src/agent/tests/subagent.rs`，使用 `FauxProvider`）**
   - **正常闭环**：父模型调用 `subagent` → 子模型调用 `read` 读取临时工作区文件 → 子模型输出摘要 → 父模型收到结果并回答；验证发出 `ToolExecutionUpdate`，且最终 `ToolResultMessage.usage` 与 `details["model_calls"]` 正确落盘。
   - **只读与防递归**：检查子模型收到的 `ctx.tools` 不含 `write` / `edit` / `subagent` / `todo_write` / `memory_*`；子模型调用 shell 执行写命令被 `before_tool_call` 拦截且工作区无文件副作用。
   - **并行子智能体**：父模型同一轮并发调用 2 个 `subagent`，验证两者均完成且结果按 `tool_call_id` 准确配对。
   - **步数上限软停**：使用小上限（如 `max_turns = 2`），验证触发上限后工具被拒绝并允许子模型输出最终汇总，不死循环。
   - **父任务中止级联**：子智能体阻塞在慢速 `FauxStep` 时调用 `service.abort(session_id)`，验证父子任务迅速终止且不残留后台任务。
   - **轨迹与上下文隔离校验**：`trace::summarize_session` 计入子智能体的 `input_tokens` / `output_tokens` / `model_calls`，`avg_output_tps` 不因叠加子智能体输出而失真；`session::context_tokens_with_overhead_for` 不被子智能体内部上下文撑大。

4. **桌面端测试（`crates/onez-desktop/tests/state.rs` 或 `interaction.rs`）**
   - 验证 `tool_label("subagent")`、`tool_icon("subagent")` 以及 `tool_summary("subagent", ...)` 在 `explore` / `review` / 无 `description` 三种参数下的输出。

### 交付前实跑命令

```sh
cargo test --locked -p onez-core --lib -- subagent:: agent::tests::subagent agent::tests::modes trace::tests
cargo test --locked -p onez-core --lib daemon::
cargo test --locked -p onez-desktop --test interaction
cargo test --locked --workspace --no-fail-fast
cargo clippy --locked --workspace --all-targets --no-deps
git diff --check
```

---

## 9. 预留的 Phase 2 演进点（本期不实现）

- 在 `AppConfig` 增加独立的 `subagent` 配置项（单独指定模型 / 超时 / 最大步数），替代默认复用 `presets.easy`。
- 若需要更细的子过程可视化，再递增 `PROTOCOL_VERSION` 到 `5`，在 `TraceEvent` 中增加嵌套子步骤列表，让右侧「轨迹」支持展开查看子智能体内部每次工具耗时。
- 若后续需要隔离测试/编译输出，按白名单新增 `kind: "verify"`（仅允许运行受控构建/测试命令），仍不开放任意并发写工作区。
