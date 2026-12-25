# 工作模式 Spec

1z 提供两种工作模式。模式决定系统提示词模板与内置工具集。核心定义在 `onez-core/src/mode.rs`，模板在 `prompts/modes/`。

## 1. 模式定义

| 模式 ID | 名称 | 系统提示词 | 内置工具 | MCP | 提示词附加段落 | 典型场景 |
|---|---|---|---|---|---|---|
| `collab` | 人机协作（默认） | `prompts/modes/collab.md` | 全部内置工具 + `subagent` | 连接 | `{{role}}` | 日常开发与复杂多步任务 |
| `blank` | 空白 | 无 | 除 `subagent` 外的全部内置工具 | 连接 | 无 | 测试裸模能力 |

- 模式 ID 在会话、配置与协议中序列化为小写字符串。
- 菜单顺序固定为：人机协作、空白（`WorkMode::MENU_ORDER`）。
- “全部内置工具”指 `read`、`write`、`edit`、shell（Windows 有 fastsh 时为 `fastsh`，否则 `bash` + `powershell`；其他平台为 `bash`）、`todo_write`、`AskUserQuestion`、`memory_read` / `memory_write` / `memory_delete` / `memory_list`；只读子智能体 `subagent` 仅在 `collab` 启用（`WorkMode::uses_subagent`）。
- `blank` 保留除 `subagent` 外的完整工具集与 MCP，使它与 `collab` 的差别是系统提示词与不注册带引导提示词的 `subagent`。
- 会话一旦开始对话（已有消息或正在运行），工作模式即锁定，与工作区行为一致（`can_switch_to` 仅允许 `self == target`）。
- `blank` 不使用系统提示词（`uses_prompt` 为 false）；仅 `collab` 注册只读子智能体（`uses_subagent` 为 true）。

## 2. 提示词

### 2.1 模板与优先级

- 内置模板以 `include_str!` 编译进二进制：`collab.md`；`blank` 没有模板。
- 模板查找顺序：`~/.1z/modes/<id>.md` →（仅 `collab`）`~/.1z/system.md` → 仓库 `prompts/modes/<id>.md`（从可执行文件与当前目录向上查找）→ 内置模板。空文件跳过。
- 每轮重新读取，编辑保存后下一轮生效。
- 未知占位符原样保留；空段落留出的多余空行会被折叠。

### 2.2 组装入口

- `agent::PromptOptions { mode, role, mcp_servers, goal, disabled_skills, session_id }` 是运行时与界面预览共用的入口，`assemble_system_prompt_with` 按它组装完整提示词。
- `PromptParts` 最后一项为 `mode: ModePrompt { mode, role }`；`ModePrompt::default()` 等价于人机协作且未配置职责。
- `blank` 直接返回空字符串，不读技能、记忆、项目指令与模板。请求中不携带 system 消息（空字符串不生成 system 角色消息）。

### 2.3 占位符

| 占位符 | blank | collab |
|---|---|---|
| `role` | - | 是 |
| `mcp` | - | 是 |
| `environment` / `goal` / `project_instructions` / `skills` | - | 是 |
| `memory` | - | 是 |

### 2.4 职责 `{{role}}`

职责来源：`<workspace>/.1z/role.md`（存在且非空时优先）→ 设置页“我的职责”（`AppConfig.role`）。

- 有职责：渲染 `## User role` 段落，职责文本放在 `<user_role>` 标签内。
- 未配置：渲染兜底文案，要求模型从工作区推断用户职责，并在首次影响决策时说明假设。

## 3. 工具集

### 3.1 运行期组装

`agent::build_tools(paths, workspace, notify, session_id, mode, subagent_runtime, questions)` 按模式返回工具：

- `collab`：`read`、`write`、`edit`、shell、`todo_write`、`AskUserQuestion`、四个记忆工具、`subagent`；再连接已启用的 MCP 工具。`subagent_runtime` 为 `Some` 时使用真实运行时，`None` 时返回仅含相同 schema 的 `schema_only` 实例供 token 估算。
- `blank`：与 `collab` 相同但**不注册** `subagent`（仍连接已启用的 MCP 工具）。
- `active_tool_names_for(mode)` 给出当前模式实际的工具名列表，用于提示词预览与 token 估算。

### 3.2 结构化提问 `AskUserQuestion`

- 实现在 `onez-core/src/ask_user.rs`（`AskUserQuestionTool` + `AskUserBroker`），注册于 `collab` 与 `blank`，`execution_mode` 为 `Sequential`。
- 参数 `{ questions: [{ question, header, options: [{ label, description }], multiSelect? }] }`：1–4 题、每题 2–4 个选项，校验 `header` 唯一、选项 `label` 唯一且不与内置的自定义入口冲突（`Other` / `其他` 保留）。
- 调用 `execute` 时向 `AskUserBroker` 注册一次性 oneshot 等待器，发出 `UiEvent::QuestionRequested`；daemon `coordinator` 把 `PendingQuestionRequest` 写入 `RunSnapshot.pending_question` 并广播 `UiEventWire`，因此前端断线重连仍能恢复问题卡片。
- 前端通过 `Request::AnswerQuestion { session_id, question_id, answers }` 或 `Request::SkipQuestion` 应答；`lifecycle` 要求会话处于 `Running` 且非删除中，否则直接拒绝，不会重建已删除会话。`AgentService::abort` / 运行结束 / 删除会话 / `AgentService` Drop 都会取消未完成的等待器。
- 等待期间被取消令牌触发或主动取消时，工具清理 pending 并发出 `QuestionResolved(Cancelled)` 后返回 `AgentError::Abort`（结束本轮）；用户跳过返回说明由模型自行决定；正常作答按问题逐条格式化选择结果与自定义补充返回给模型。等待耗时记录在 `SessionTrace.wait_user_ms`。
- 提示词触发场景写在 `prompts/modes/collab.md` 的 `## Tools` 列表中（随内置模板 `include_str!` 生效；若用户用 `~/.1z/modes/collab.md` 或 `~/.1z/system.md` 覆盖了模板，则以用户模板为准）。

### 3.3 只读子智能体 `subagent`

- 仅在 `collab` 启用，模型可把大范围代码探索（`kind: "explore"`，默认）或独立审阅（`kind: "review"`）委派给一次性隔离上下文的子智能体；同一轮可并行派发多个，单轮并发上限 4（`SUBAGENT_CONCURRENCY`）。
- `kind: "review"` 优先使用 `~/.1z/config.json` 中 `subagent.review`（桌面「设置 → 模型 → 代码审查子智能体」）配置的固定模型与思考强度；未配置或模型/凭证不可用时自动回退到父会话当前模型。
- 子智能体只注册 `read` 和平台 shell 工具；绝不注册 `write`、`edit`、`todo_write`、记忆工具、MCP 或 `subagent` 自身（严格单层）。
- 子任务提示词按 `~/.1z/subagents/<kind>.md` → 仓库 `prompts/subagents/<kind>.md` → 内置模板加载，支持 `{{workspace}}` / `{{shell_tool}}` / `{{date}}` 占位符；`review` 还会读取当前工作区的 `<workspace>/.1z/review.md` 注入到 `{{review_rules}}`（缺失占位符时追加末尾），内置 `general` / `game-lua` 规则模板并支持 `~/.1z/subagents/review-templates/*.md` 自定义模板，可在右侧「配置」页一键加载或编辑。
- shell 只读硬拦截（`validate_readonly_shell_command`）拒绝输出重定向、命令替换/子 shell、写删命令、原地编辑、构建/脚本执行器与非白名单命令。
- 子任务仅限制轮次上限（500，不限制工具调用次数），并受兜底超时（20m / 1200s）与子上下文预算（不超过 200K）约束；轮次上限软停允许最后一轮总结，父任务中止/超时会级联取消并中止子任务；每次调用结果以 JSONL 追加记录到 `~/.1z/subagent-runs.jsonl`（含 `turns`、`tool_calls`、Token、耗时与 `outcome`）。
- 执行步骤经 `on_update` 节流推送为工具行进度并随 `ToolExecutionUpdate` 同步到重连快照；子任务 `usage` 与结构化 `details`（`kind` / `model` / `model_calls` / `model_ms` / `tool_calls` / `tool_failures` / `elapsed_ms` / `truncated` / `hit_limit`）写入 `ToolResultMessage`，计入轨迹统计但不计入主会话上下文进度条。
- 桌面端工具行显示「子智能体」与 `[探索]` / `[审查]` 摘要，展开输出上限放宽至 8000 字符。

### 3.4 技能、记忆与项目指令

- `blank`：不加载。
- `collab`：按现有规则注入技能清单、两级记忆索引、项目指令文件与会话目标；会话禁用技能仍然生效。

## 4. 运行时

### 4.1 会话目标与中断恢复

- `/goal <目标>` 保存到 `Session.goal`，在非 `blank` 模式下注入 `{{goal}}` 段落；本轮正常结束且目标未在运行期间被修改时自动清除并广播 `SessionGoalCleared`；运行被中止或出错时保留目标。
- 流式空闲超时最多自动重试 2 次。
- 模型输入在 [compact.rs](../crates/onez-core/src/compact.rs) 按相邻批次匹配工具调用与结果。中断、裁剪、分叉和重连后都只发送匹配项，孤立结果不会跨用户消息配对，不重放工具，不为缺失结果编造输出。

## 5. 界面

### 5.1 模式选择器与顶栏

- 位置：输入框工具栏，历史提问与模型选择器之间，显示当前模式名称。
- 菜单标题“工作模式”，按 `MENU_ORDER` 列出两项，每项显示名称与一行说明（`WorkMode::description`）：
  - 人机协作：模型主力干活，职责外或需外部依赖时停下确认
  - 空白：不带系统提示词，测试裸模能力
- 非默认模式（`空白`）在顶栏会话标题旁以小标签显示。

### 5.2 锁定与切换规则

- **对话开始后锁定**（`OnezApp::mode_locked()`）：会话已有消息或正在运行时，模式按钮禁用（不显示下拉箭头、不可点击），悬停提示 `对话已开始，工作模式已锁定；请新建任务后再切换`，与工作区锁定保持一致。
- **未发送消息前**：任意模式之间可直接切换。已落盘的空会话通过 `SetSessionMode` RPC 保存并回读；仅存在于窗口中的新会话改本地状态，模式随第一次 `StartRun` 的 `mode` 字段生效；同时更新 `AppConfig.last_mode`。
- **服务端校验**：运行中的会话拒绝 `SetSessionMode`，已有消息且目标与当前模式不同时返回错误。

### 5.3 设置页

“设置 → 工作模式”包含一张“工作模式”卡片：

- 新会话的工作模式：下拉选择两种模式，保存到 `AppConfig.last_mode`。
- 我的职责：多行输入（3 行，最多 6 行），保存到 `AppConfig.role`；有内容时显示重置按钮；当前工作区 `.1z/role.md` 存在时提示该文件优先。

### 5.4 提示词预览

“会话信息 → 配置 → 系统提示词”按当前会话模式与 `PromptOptions` 组装：

- 标题行右侧有“复制全文”；下方一行显示模式与估算 tokens（如“人机协作模式 · 约 2.2K tokens”）。
- `blank` 显示“（无系统提示词）”以及说明“空白模式不发送系统提示词：技能、记忆、项目指令与会话目标都不进入上下文，模型只看到工具定义和对话本身。”。
- 缓存键包含模式与职责；任一变化时重新组装。

## 6. 配置与会话持久化

### 6.1 `AppConfig`（`~/.1z/config.json`）

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `role` | String | 空 | 我的职责，用于 `{{role}}` |
| `last_mode` | WorkMode | `collab` | 新会话使用的模式，同时记录最近一次选择的模式 |

字段均带 `serde(default)`，缺失时取默认值。

### 6.2 会话（`sessions` 表）

- `mode`：会话工作模式，缺失按 `collab`。
- `TurnTrace.mode`：每轮轨迹记录所在模式，旧轮次为 `None`。

## 7. daemon 协议与 CLI

### 7.1 协议

- `StartRun.mode: Option<WorkMode>`：`Some` 时先应用模式（`apply_session_mode`），`None` 沿用会话自身模式。应用模式执行 5.2 的校验。
- `SetSessionMode { session_id, workspace, mode }` 在运行、压缩期间或会话已有消息且模式变化时拒绝切换，成功后返回 `SessionUpdated`。

### 7.2 CLI

- `1z-cli run [--workspace <dir>] [--session <id>] [--mode <id>] <prompt...>`：`--mode` / `-m` 指定本次运行的模式，省略时沿用会话模式，新会话为 `collab`。
- `1z-cli chat [--workspace <dir>] [--session <id>] [--mode <id>]`：
  - `/mode` 查看当前模式与说明；`/mode <id>` 选择模式（`collab | blank`）。已有对话且尝试切换到其他模式时提示先用 `/new` 新建会话。
  - `/id` 同时显示当前工作模式。
  - `/help` 列出 `/mode` 命令与两种模式。

## 8. 测试覆盖

- `onez-core/src/mode.rs`：模式 ID 往返、锁定切换规则、`uses_subagent` 仅 `collab` 为真、职责文件优先于设置。
- `onez-core/src/subagent.rs`：只读 shell 校验白名单与拦截、模板加载优先级与占位符、超长输出截断、schema 一致性。
- `onez-core/src/prompt.rs`：两种模式的提示词组装（blank 为空、职责有/无、模板的用户覆盖优先）。
- `onez-core/src/agent/tests/modes.rs`：模式间工具差异（`collab` 含 `subagent`，`blank` 不含）、`blank` 无系统提示词、`builtin_tool_schema_tokens_for` 计入 `subagent`。
- `onez-core/src/agent/tests/subagent.rs`：基于 `faux` 的探索闭环与进度更新、只读与防递归、审查工具集、并行派发结果配对、步数上限软停、超时结构化错误、父任务中止级联、轨迹统计与上下文隔离。
- `onez-core/src/trace.rs`：`ToolResultMessage.usage` / `details.model_calls` 计入总用量与模型调用，`avg_output_tps` 仅按主会话输出与主模型耗时计算。
- `onez-core/src/daemon/mod.rs`：空会话任意切换模式、已有消息后锁定模式。
- `onez-desktop/tests/modes.rs` & `tests/interaction.rs`：对话开始后模式按钮锁定、设置页与配置面板的离屏渲染。

## 9. 已知限制

- CLI 的模式参数仍缺少独立端到端测试。
