# 工作模式 Spec

1z 提供三种工作模式。模式决定系统提示词模板、内置工具集、是否连接 MCP，以及是否在运行前给工作区打快照。核心定义在 `onez-core/src/mode.rs`，检查点在 `onez-core/src/checkpoint.rs`，模板在 `prompts/modes/`。

## 1. 模式定义

| 模式 ID | 名称 | 系统提示词 | 内置工具 | MCP | 提示词附加段落 | 典型场景 |
|---|---|---|---|---|---|---|
| `collab` | 人机协作（默认） | `prompts/modes/collab.md` | 全部内置工具 + `subagent` | 连接 | `{{role}}` | 日常开发与复杂多步任务 |
| `ptc` | PTC | `prompts/modes/ptc.md` | 仅一个 shell 工具 | 不连接 | 记忆目录（只读）、可选 `{{checkpoint}}` | 测试模型自建工具 |
| `blank` | 空白 | 无 | 除 `subagent` 外的全部内置工具 | 连接 | 无 | 测试裸模能力 |

- 模式 ID 在会话、配置与协议中序列化为小写字符串。
- 菜单顺序固定为：人机协作、PTC、空白（`WorkMode::MENU_ORDER`）。
- “全部内置工具”指 `read`、`write`、`edit`、shell（Windows 有 fastsh 时为 `fastsh`，否则 `bash` + `powershell`；其他平台为 `bash`）、`todo_write`、`AskUserQuestion`、`memory_read` / `memory_write` / `memory_delete` / `memory_list`；只读子智能体 `subagent` 仅在 `collab` 启用（`WorkMode::uses_subagent`）。
- `blank` 保留除 `subagent` 外的完整工具集与 MCP，使它与 `collab` 的差别是系统提示词与不注册带引导提示词的 `subagent`。
- 会话一旦开始对话（已有消息或正在运行），工作模式即锁定，与工作区行为一致（`can_switch_to` 仅允许 `self == target`）。
- `blank` 不使用系统提示词（`uses_prompt` 为 false）；`ptc` 不连接 MCP（`uses_mcp` 为 false）；仅 `ptc` 在运行前打工作区快照（`takes_checkpoint` 为 true）；仅 `collab` 注册只读子智能体（`uses_subagent` 为 true）。

## 2. 提示词

### 2.1 模板与优先级

- 内置模板以 `include_str!` 编译进二进制：`collab.md`、`ptc.md`；`blank` 没有模板。
- 模板查找顺序：`~/.1z/modes/<id>.md` →（仅 `collab`）`~/.1z/system.md` → 仓库 `prompts/modes/<id>.md`（从可执行文件与当前目录向上查找）→ 内置模板。空文件跳过。
- 每轮重新读取，编辑保存后下一轮生效。
- 未知占位符原样保留；空段落留出的多余空行会被折叠。

### 2.2 组装入口

- `agent::PromptOptions { mode, role, checkpoint, mcp_servers, goal, disabled_skills, session_id }` 是运行时与界面预览共用的入口，`assemble_system_prompt_with` 按它组装完整提示词。
- `PromptParts` 最后一项为 `mode: ModePrompt { mode, role, checkpoint, user_memory_dir }`；`ModePrompt::default()` 等价于人机协作且未配置职责。
- `blank` 直接返回空字符串，不读技能、记忆、项目指令与模板。请求中不携带 system 消息（空字符串不生成 system 角色消息）。
- `ptc` 不传入 MCP 服务列表，`{{mcp}}` 段落为空。

### 2.3 占位符

| 占位符 | blank | collab | ptc |
|---|---|---|---|
| `role` | - | 是 | - |
| `checkpoint` | - | - | 可选自定义模板 |
| `mcp` | - | 是 | 不使用 |
| `environment` / `goal` / `project_instructions` / `skills` | - | 是 | 是 |
| `memory` | - | 是 | 是（只读版，见 2.6） |

### 2.4 职责 `{{role}}`

职责来源：`<workspace>/.1z/role.md`（存在且非空时优先）→ 设置页“我的职责”（`AppConfig.role`）。

- 有职责：渲染 `## User role` 段落，职责文本放在 `<user_role>` 标签内。
- 未配置：渲染兜底文案，要求模型从工作区推断用户职责，并在首次影响决策时说明假设。

### 2.5 快照段落 `{{checkpoint}}`

自定义 PTC 模板中的 `{{checkpoint}}` 占位符由 `agent::checkpoint_prompt_section` 生成，结果类型为 `CheckpointSection`。

- `None`：模式不要求快照，占位符为空。
- `Pending`：界面提示词预览中会话尚无快照时使用，说明运行开始时将生成快照。
- `Unavailable`：运行中没拿到快照时使用，提示模型本次没有快照。
- `Snapshot { commit, stat_command, diff_command }`：运行中的真实快照。段落包含快照提交 id、查看变更文件与完整 diff 的两条可直接执行的 git 命令，以及通过会话内“回退本次运行”按钮还原工作区的说明。

### 2.6 PTC 的记忆段落

PTC 没有记忆工具，记忆以磁盘上的 Markdown 文件呈现：段落说明记忆只读、可用 shell 读取，并给出用户记忆目录与项目记忆目录的绝对路径；索引截断或省略时提示用 shell 列出目录浏览。

## 3. 工具集

### 3.1 运行期组装

`agent::build_tools(paths, workspace, notify, session_id, mode, subagent_runtime)` 按模式返回工具：

- `ptc`：只返回一个 shell 工具。Windows 上优先 `fastsh`（已安装时），否则 Git Bash 的 `bash`，都没有时为 `powershell`；非 Windows 为 `bash`。名称由 `ptc_shell_tool_name` 给出，与提示词、token 预估共用。
- `collab`：`read`、`write`、`edit`、shell、`todo_write`、`AskUserQuestion`、四个记忆工具、`subagent`；再连接已启用的 MCP 工具。`subagent_runtime` 为 `Some` 时使用真实运行时，`None` 时返回仅含相同 schema 的 `schema_only` 实例供 token 估算。
- `blank`：与 `collab` 相同但**不注册** `subagent`（仍连接已启用的 MCP 工具）。
- PTC 不连接任何 MCP 服务，`DisabledMcps` 等会话设置不生效。
- `active_tool_names_for(mode)` 给出当前模式实际的工具名列表，用于提示词预览与 token 估算。

### 3.2 结构化提问 `AskUserQuestion`

- 实现在 `onez-core/src/ask_user.rs`（`AskUserQuestionTool` + `AskUserBroker`），注册于 `collab` 与 `blank`（PTC 只给 shell），`execution_mode` 为 `Sequential`。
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
- `ptc`：注入技能清单、项目指令与会话目标；记忆只提供文件路径与索引。

## 4. 运行时

### 4.1 工作区快照

`checkpoint` 模块用影子 git 仓库保存工作区快照，不接触用户自己的仓库、索引、分支与 stash：

- 每个工作区一个裸仓库：`<1z home>/checkpoints/<目录名>-<路径哈希>.git`；git 调用统一带 `--git-dir` 与 `--work-tree`，暂存区为影子仓库自己的索引。
- 快照是整棵工作区的无父提交，由 `refs/1z/auto/<session-id>` 固定；同一会话的新快照覆盖旧引用。
- 覆盖范围：`git add -A` 会纳入的文件，遵循工作区 `.gitignore`；排除 `.1z/` 与单文件大于 20MB 的文件（`MAX_FILE_BYTES`），嵌套 git 仓库只记录提交指针；被排除的文件在回退时既不还原也不删除。
- 影子仓库关闭换行转换、属性过滤器与自动 `gc`，恢复出的文件与快照字节一致。
- 保留最近 20 个快照引用（`KEEP_CHECKPOINTS`），超出时删除最旧引用并 `git gc --prune=now`。
- `checkpoint::changes` 每次先刷新影子索引再 `diff --cached --name-status`，返回按路径排序的 `CheckpointFile { path, change: Added | Modified | Deleted }`；`file_at` 读取快照中的文件内容；`rollback` 恢复被修改与删除的文件并移除新增文件；`review_commands` 生成写进 `{{checkpoint}}` 的两条审查命令。

创建时机：

- 仅 `ptc` 在每次运行开始前创建，覆盖上一次快照。
- 创建失败不阻断运行，`mode_state.checkpoint` 保持 `None`，提示词使用 `Unavailable` 段落。

### 4.2 会话目标与中断恢复

- `/goal <目标>` 保存到 `Session.goal`，在非 `blank` 模式下注入 `{{goal}}` 段落；本轮正常结束且目标未在运行期间被修改时自动清除并广播 `SessionGoalCleared`；运行被中止或出错时保留目标。
- 流式空闲超时最多自动重试 2 次。
- 模型输入在 [compact.rs](../crates/onez-core/src/compact.rs) 按相邻批次匹配工具调用与结果。中断、裁剪、分叉和重连后都只发送匹配项，孤立结果不会跨用户消息配对，不重放工具，不为缺失结果编造输出。

### 4.3 回退

`RollbackCheckpoint` 与桌面端“回退本次运行”调用 `checkpoint::rollback`：

- 以 `mode_state.checkpoint` 为基准，恢复被修改或删除的文件，删除快照之后新建的文件，返回涉及的文件列表。
- 会话正在运行时拒绝回退。
- 回退后置 `rolled_back = true`。
- `rolled_back` 在下一条用户消息发送时被取出：消息前追加 `（系统提示：上一次运行对工作区文件的改动已被用户回退到运行开始前的状态。）`，让模型知道文件已回到快照状态，随后清除标记。

### 4.4 PTC 的变更视图

PTC 的改动全部经由 shell，没有逐次 `write` / `edit` 快照。PTC 会话的“变更”面板展示最近一次运行快照与当前工作区的差异（`inspector::collect_snapshot_changes`）：

- 差异全部归到最新一轮；文件按路径排序，最多列出 200 个（`SNAPSHOT_CHANGES_MAX_FILES`）。
- 新建文件若位于 `.1z/tmp` 下或被工作区 `.gitignore` 忽略，按过程产物默认隐藏；已有文件的修改不视为过程产物。
- 二进制文件或超过 1MB 的文件只列出文件名与变更类型，不加载内容，因而没有 Diff 与单文件回滚。
- 文本差异使用快照中的旧内容与磁盘上的新内容计算行数，并在独立的 Diff 窗口显示左右/内联差异；“回滚本轮改动”与“回滚此文件”写回快照中的旧内容并删除新增文件。
- 回退或快照变化后缓存失效，重新计算。

## 5. 界面

### 5.1 模式选择器与顶栏

- 位置：输入框工具栏，历史提问与模型选择器之间，显示当前模式名称。
- 菜单标题“工作模式”，按 `MENU_ORDER` 列出三项，每项显示名称与一行说明（`WorkMode::description`）：
  - 人机协作：模型主力干活，职责外或需外部依赖时停下确认
  - PTC：只给一个 shell，由模型自己写代码造工具
  - 空白：不带系统提示词，测试裸模能力
- 非默认模式（`PTC`、`空白`）在顶栏会话标题旁以小标签显示。

### 5.2 锁定与切换规则

- **对话开始后锁定**（`OnezApp::mode_locked()`）：会话已有消息或正在运行时，模式按钮禁用（不显示下拉箭头、不可点击），悬停提示 `对话已开始，工作模式已锁定；请新建任务后再切换`，与工作区锁定保持一致。
- **未发送消息前**：任意模式之间可直接切换。已落盘的空会话通过 `SetSessionMode` RPC 保存并回读；仅存在于窗口中的新会话改本地状态，模式随第一次 `StartRun` 的 `mode` 字段生效；同时更新 `AppConfig.last_mode`。
- **服务端校验**：运行中的会话拒绝 `SetSessionMode`，已有消息且目标与当前模式不同时返回错误。

### 5.3 设置页

“设置 → 工作模式”包含一张“工作模式”卡片：

- 新会话的工作模式：下拉选择三种模式，保存到 `AppConfig.last_mode`。
- 我的职责：多行输入（3 行，最多 6 行），保存到 `AppConfig.role`；有内容时显示重置按钮；当前工作区 `.1z/role.md` 存在时提示该文件优先。

### 5.4 提示词预览

“会话信息 → 配置 → 系统提示词”按当前会话模式与 `PromptOptions` 组装：

- 标题行右侧有“复制全文”；下方一行显示模式与估算 tokens（如“人机协作模式 · 约 2.2K tokens”）。
- `blank` 显示“（无系统提示词）”以及说明“空白模式不发送系统提示词：技能、记忆、项目指令与会话目标都不进入上下文，模型只看到工具定义和对话本身。”
- `ptc` 在提示词上方提示“PTC 模式不连接 MCP 服务，模型只有一个 shell 工具。”。
- 缓存键包含模式、职责与快照 id；任一变化时重新组装。

### 5.5 回退入口

- 输入框上方显示快照横幅“本次运行开始前的工作区已保存为快照”，右侧为“回退本次运行”按钮（悬停提示“把工作区还原到本次运行开始前的状态”）。显示条件：非运行中、会话有 `checkpoint` 且 `rolled_back` 为 false。
- 点击后弹出“回退本次运行？”对话框：列出与快照存在差异的文件，按变更类型标记“删除”（新增文件）、“还原”（修改）、“恢复”（删除），并给出动作摘要与说明“这段时间里你自己对这些文件的改动也会一并还原。”。没有差异时显示“工作区与运行前的快照一致，没有需要回退的改动。”；读取失败时显示“无法读取运行前的快照：…”。按钮为“取消”“回退”。最多列出 12 行。
- 确认后提示“已回退到运行前的快照，涉及 N 个文件”；失败提示“回退失败：…”。运行中点击回退提示“任务运行中不能回退”。

## 6. 配置与会话持久化

### 6.1 `AppConfig`（`~/.1z/config.json`）

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `role` | String | 空 | 我的职责，用于 `{{role}}` |
| `last_mode` | WorkMode | `collab` | 新会话使用的模式，同时记录最近一次选择的模式 |

字段均带 `serde(default)`，缺失时取默认值。

### 6.2 会话（`sessions` 表）

- `mode`：会话工作模式，缺失按 `collab`。
- `mode_state`（`ModeState`，默认值不落库）：

| 字段 | 说明 |
|---|---|
| `checkpoint` | PTC 运行前快照提交 id |
| `rolled_back` | 工作区已回退，下一条用户消息附带回退提示 |

- `TurnTrace.mode`：每轮轨迹记录所在模式，旧轮次为 `None`。

## 7. daemon 协议与 CLI

### 7.1 协议（`PROTOCOL_VERSION = 3`）

- `StartRun.mode: Option<WorkMode>`：`Some` 时先应用模式（`apply_session_mode`），`None` 沿用会话自身模式。应用模式执行 5.2 的校验。
- `SetSessionMode { session_id, workspace, mode }` 在运行、压缩期间或会话已有消息且模式变化时拒绝切换，成功后返回 `SessionUpdated`。
- `RollbackCheckpoint { session_id }` 在运行或压缩期间拒绝回退，成功执行 4.3 后返回 `SessionUpdated`。
- 事件 `ModeStateChanged { session_id, state }`：运行中产生新快照导致 `ModeState` 变化时广播，订阅端据此刷新回退入口与变更面板基准。

### 7.2 CLI

- `1z-cli run [--workspace <dir>] [--session <id>] [--mode <id>] <prompt...>`：`--mode` / `-m` 指定本次运行的模式，省略时沿用会话模式，新会话为 `collab`。
- `1z-cli chat [--workspace <dir>] [--session <id>] [--mode <id>]`：
  - `/mode` 查看当前模式与说明；`/mode <id>` 选择模式（`collab | ptc | blank`）。已有对话且尝试切换到其他模式时提示先用 `/new` 新建会话。
  - `/id` 同时显示当前工作模式。
  - `/help` 列出 `/mode` 命令与三种模式。

## 8. 测试覆盖

- `onez-core/src/mode.rs`：模式 ID 往返、锁定切换规则、`uses_subagent` 仅 `collab` 为真、职责文件优先于设置、`ModeState` 紧凑序列化。
- `onez-core/src/subagent.rs`：只读 shell 校验白名单与拦截、模板加载优先级与占位符、超长输出截断、schema 一致性。
- `onez-core/src/prompt.rs`：三种模式的提示词组装（blank 为空、职责有/无、PTC 记忆中不出现 MCP 与记忆工具、模板的用户覆盖优先）。
- `onez-core/src/checkpoint.rs`：影子仓库按工作区隔离且互不相同、排除模式的锚定与转义、回退还原修改/删除并移除新增文件、用户自己的仓库不被改动、未知快照被拒绝。
- `onez-core/src/agent/tests/modes.rs`：模式间工具差异（`collab` 含 `subagent`，`blank` / `ptc` 不含）、`blank` 无系统提示词、`ptc` 单工具与快照请求形状、`builtin_tool_schema_tokens_for` 计入 `subagent`。
- `onez-core/src/agent/tests/subagent.rs`：基于 `faux` 的探索闭环与进度更新、只读与防递归、审查工具集、并行派发结果配对、步数上限软停、超时结构化错误、父任务中止级联、轨迹统计与上下文隔离。
- `onez-core/src/trace.rs`：`ToolResultMessage.usage` / `details.model_calls` 计入总用量与模型调用，`avg_output_tps` 仅按主会话输出与主模型耗时计算。
- `onez-core/src/daemon/mod.rs`：空会话任意切换模式、已有消息后锁定模式、快照回退与回退提示注入。
- `onez-desktop/tests/modes.rs` & `tests/interaction.rs`：对话开始后模式按钮锁定、回退入口条件、设置页与配置面板（三种模式）、PTC 变更与回退对话框的离屏渲染。
- `onez-desktop/src/inspector/collect.rs`：快照与当前工作区的差异（修改、删除、新增、二进制）。

## 9. 已知限制

- 运行开始前的快照通过 `spawn_blocking` 创建。PTC 变更计算和回退预览仍可能在大仓库中引起界面卡顿。
- PTC 变更最多列出 200 个文件；二进制或大于 1MB 的文件不提供 Diff 与单文件回滚。
- CLI 的模式参数仍缺少独立端到端测试。
