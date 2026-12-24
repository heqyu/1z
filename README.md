# 1z · 桌面智能体 IDE（pi-rust × CPUI）

1z 是一个用 Rust 编写的原生桌面编码智能体应用：内核基于 [pi-rust](https://github.com/bigfish1913/pi-rust)（`rpi-agent` / `rpi-ai` / `rpi-tools` / `rpi-runtime`），界面使用 [CPUI](../cpui)（纯 CPU 渲染的立即模式原生 UI 框架，无 WebView、无 GPU 依赖）。界面与交互向 CodeBuddy / Cursor / 反重力等主流 Agent IDE 对齐，并针对「快」做了取舍：按帧差量重绘、后台 Tokio 运行时流式推送，空闲时不占 CPU。

![欢迎页](docs/screenshots/01_welcome_light.png)

| 会话与正式回答 | 执行过程默认折叠 |
|---|---|
| ![会话](docs/screenshots/03_chat_light.png) | ![执行过程折叠](docs/screenshots/03b_tool_cards_light.png) |

| 展开执行过程：思考与终端折叠为列表 | 运行中：Steer 追加消息与停止 |
|---|---|
| ![展开执行过程](docs/screenshots/03c_process_expanded_light.png) | ![运行中](docs/screenshots/05_running_queue_light.png) |

| 技能管理 | 记忆（用户级 + 项目级） |
|---|---|
| ![技能](docs/screenshots/07_skills_light.png) | ![记忆](docs/screenshots/08_memory_light.png) |

| 提示词组装结果（右侧面板） |
|---|
| ![提示词组装](docs/screenshots/14_prompt_light.png) |

| 对话轨迹：耗时统计与事件时间线 |
|---|
| ![对话轨迹](docs/screenshots/15_trace_light.png) |

| 图片附件输入 | 会话中的图片消息 |
|---|---|
| ![图片附件](docs/screenshots/16_image_light.png) | ![图片消息](docs/screenshots/17_image_chat_light.png) |

| 深色主题 |
|---|
| ![深色](docs/screenshots/04_chat_dark.png) |

| 工作模式设置 | PTC 快照回退确认 |
|---|---|
| ![工作模式设置](docs/screenshots/18_settings_modes_light.png) | ![回退确认](docs/screenshots/22_rollback_dialog_light.png) |

| PTC：按运行快照查看变更 | 空白模式：无系统提示词 |
|---|---|
| ![PTC 变更](docs/screenshots/23_ptc_changes_light.png) | ![空白模式提示词](docs/screenshots/24_blank_prompt_light.png) |

## 功能

- **前后端分离（守护进程架构）**：Agent 运行、待注入消息与运行中的会话落盘都在独立常驻进程 `1z-daemon` 中，桌面端与 CLI 通过本机 TCP 上的 JSON 协议连接（地址与 token 写在 `~/.1z/daemon.json`，日志在 `~/.1z/daemon.log`）。关闭或重启前端不会中断正在执行的对话，执行过程与最终结果由 daemon 持续写入会话文件；前端重新打开会自动连回 daemon，收到运行快照（流式中的回复、工具状态、待注入的 steer 消息）并继续接收事件。`1z.exe` 连接不到 daemon 时会自动拉起同目录的 `1z-daemon.exe`。若 daemon 在运行中被强制终止（崩溃 / 被杀进程），下次启动时会先自动修复所有未完成的会话：把缺少对应工具结果的 assistant `tool_call` 替换为带中断说明的「已停止」回复并丢弃部分 / 孤立的工具结果，给末尾只有用户提问或只有工具结果而没有最终回复的轮次补上中断说明，并把因工具记录不匹配而失败的 400 错误替换为可继续操作的中断说明，保证后续请求不会因 `tool calls and tool results do not match` 被模型服务商拒绝，会话可以直接继续说下去；前端打开会话时也会对未运行中的会话做同样的内存修复以立即正确展示。
- **工作区与会话**：左侧栏宽度可拖动（220–520px，并随窗口宽度为右侧区域保留至少 640px；也可聚焦后用方向键微调），宽度会记入配置并在下次启动恢复；对话区与输入框铺满中间区域，不再限制为居中窄列。左侧栏可在「空间 / 时间 / 标签」三种分组方式间切换：按时间时分为今天 / 昨天 / 近 7 天 / 更早并显示所属工作区；按标签时按预设纯色标签（红 / 橙 / 黄 / 绿 / 青 / 蓝 / 紫）分组并以纯色圆点标记会话，未标记的会话归入「未标记」；列表滚动时当前分组标题吸顶固定（按空间分组下点击吸顶标题可折叠该组）；自动恢复上次会话；**对话开始后（已有消息或运行中）工作区锁定**，输入框下方的工作区按钮禁用，不能切换 / 移除当前工作区（可继续把其他工作区加入列表，但不会切换），新建任务后解锁；右键可复制会话 ID（「复制对话 ID」）、删除会话（连同「标签」子菜单标记 / 取消纯色标签，重命名或直接删除，无需二次确认）/ 移除工作区；每个会话（含唯一一个未发送的新对话）分别保存输入框草稿、待发送图片与正在修改的消息，切换会话不会丢失；会话自动持久化到本机。
- **任务预设（Easy / Middle / High）**：侧栏新建任务区拆成三个预设按钮，分别应用不同的模型、上下文预算与思考强度，并直接开始新任务。预设保存在用户设置 `~/.1z/config.json` 的 `presets` 字段（`easy` / `middle` / `high` 各自可填 `model`、`context_window`、`thinking_level`，可在设置页用「打开设置文件」编辑，重启后生效）；未填写的字段按档位从当前模型推导（Easy 轻量上下文/低思考，Middle 中等预算，High 模型完整上下文/最高思考），悬停按钮可查看当前生效的模型 · 上下文 · 思考强度。
- **流式对话（默认折叠执行与思考过程）**：每轮回复只直接展示**正式回答**；思考内容、中间说明与工具调用都收在回答上方的一行状态条里（`执行中 12s` / `已完成 43s` / `已停止` / `执行失败`，运行时带旋转指示并每 0.5s 刷新计时；折叠时状态条下方还保留一行当前动作，显示正在执行的工具与参数摘要；思考阶段直接滚动展示最新的实际思考文本，生成阶段显示 `正在生成回复…`，等待/重试时显示 `正在等待模型响应…` / `请求失败，等待重试…`）。点击状态条即可**展开查看过程**：该轮的思考与终端/工具调用按时间顺序各自折叠成一行（图标 +「深度思考」或工具标题/命令摘要 + 状态 + 展开箭头，中间说明按位置直接展示）；点击单行单独展开，查看这条的思考内容或参数与原始输出（失败输出标红，过长自动截断/在限定高度内滚动），再次点击收起该行；收起整轮会重置内部折叠状态。**展示过程选项**（输入框下方「展示过程」按钮或「设置 → 通用」开关，持久化到 `config.show_process`）：开启后运行中的回合自动展开为上述完整过程视图，完成后自动折叠回状态条（运行中手动收起也会在完成后保持折叠）。**对话区 Sticky Scroll**：进程展开时，滚动长对话会将该回合的过程状态条吸顶固定在对话区顶部，点击吸顶状态条可以收起过程；过程处于折叠状态时不会吸顶。回答下方提供复制、重新生成（从该提问分叉重试）、分叉等图标按钮，右侧显示本轮 Tokens 合计（K / M 单位）与相对时间。自研 Markdown 渲染器（`onez-core::markdown` + `onez-desktop::markdown_view`）支持标题（克制的字号层级）、段落、粗体 / 斜体、链接（可点击：文件链接用「设置 → 通用」里配置的外部编辑器打开，相对路径按工作区解析，并把 `#L12` / `#L12C5` / `#L12-L30` 或 `:12` / `:12:5` / `:10-20` 位置传给编辑器——Winc / Sublime / Zed 直接吃 `path:line[:column]`，VS Code 系加 `-g`，vim / emacs 用 `+行号`，不认识的编辑器只开文件；模板里也可写 `{line}` / `{column}` / `{end_line}` / `{goto}` 自己拼；`http(s):` / `mailto:` 链接交给系统浏览器，文件不存在时给出提示）、圆角行内代码、有序 / 无序列表、引用、分割线、Markdown 表格（表头底色、列对齐、按内容分配列宽）以及带语言标签、复制按钮与等宽排版的围栏代码块；错误信息直观展示。
- **运行中的 Steer 追加与停止**：
  - **直接追加（Steer），不中断输出**：运行中在输入框输入内容后按 `Enter`（或点击「发送」），直接调用 pi-rust `Agent::steer` 注入当前回合；前端立即在流式回复下方以「待注入」用户气泡展示，当前回复或工具批次结束后、下一次模型请求前由 agent 自动注入并转为正式记录（不会重复显示，支持连续发送多条并按顺序注入）。
  - **停止生成**：`Esc` 或「停止」按钮，中止当前输出并丢弃尚未注入的 steer 消息。
- **历史提问**：输入框工具栏的时钟按钮打开「历史提问 (N)」浮层，按时间顺序列出当前会话的全部用户提问（含图片消息的图片数量标记）；顶部搜索框可按关键字过滤，当前提问高亮显示；点击任意条目，对话区自动滚动回对应的用户消息。
- **消息操作与分叉**：用户消息下方提供「复制」「修改」——复制完整文本；修改会把这条消息载入输入框（发送后从该消息处创建新分支并重新发送，原会话保持不变）。AI 回复下方提供复制回答、重新生成与「分叉」——点击「分叉」会保留截止到该条回复的全部对话并创建新分支（标题带「· 分叉」，记录 `parent_id`）。
- **图片输入与读取**：输入框工具栏新增「添加图片」按钮（弹出系统图片选择框，可多选），也支持直接 `Ctrl+V` 粘贴截图（剪贴板为图片时自动作为附件）和把图片文件拖进窗口；附件以图片链接形式显示在输入框上方（与对话区一致：悬停查看预览与详情、点击在右侧查看原图），可逐个移除，单次最多 8 张（PNG / JPEG / GIF / WebP / BMP，单文件上限 32 MB）。附件在发送前统一归一化（应用 EXIF 方向、超过 2000px 或过大时自动缩放 / 转码），支持只发图片不填文字；发送后以 `UserContent::Blocks` 保存到会话 JSON，并在用户气泡中显示图片缩略图（历史提问浮层标出图片数量），「修改」消息时会带回原图片。运行中暂不支持发送图片，会提示等待当前回复结束。内置 `read` 工具接入图片处理（`OriginalImageProcessor`：保留原图字节供预览，超出大小限制或 BMP 等非通用格式时才缩放 / 转码为 PNG），读取图片文件时把图片作为工具结果附件返回给模型，展开执行过程中的工具行即可看到图片预览。使用视觉模型时请在「设置 → 编辑服务商」的模型行勾选「图片」（对应模型配置 `input` 包含 `image`）；已配置图片能力的模型可直接发送图片与读取图片文件。
- **技能（Skill，用户级 + 项目级）**：
  - 兼容 `.agents` 规范的 `SKILL.md`（YAML frontmatter：`name`、`description`、可选 `disable-model-invocation`），技能目录带参考文件时会保留在技能包内。
  - 项目级：`<workspace>/.agents/skills`；用户级：`~/.agents/skills`。同名时项目级覆盖用户级。技能目录与 `SKILL.md` 可以是符号链接 / 目录联接（例如共享插件目录中的技能包），扫描时会跟随链接加载。
  - 「技能」页通过目录链接复用已有技能文件夹：点击「添加技能」、「链接项目技能」或「链接用户技能」会弹出系统文件夹选择框，选择技能目录（直接包含 `SKILL.md`，或包含多个技能文件夹的父目录）后在对应的 `<workspace>/.agents/skills` / `~/.agents/skills` 下创建目录链接（Unix 符号链接；Windows 优先符号链接，无开发者模式权限时自动回退为目录联接 junction）。页面是左右两栏：左侧按项目 / 用户列出紧凑技能名，可搜索并按范围筛选，每行可开关该技能是否进入当前会话的系统提示词；右侧展示描述、`SKILL.md` 正文、调用方式和路径。链接后源目录与 1z 共用同一份文件，在任一处修改都会即时同步；详情显示「已链接」标签与 `链接路径 → 源目录`，编辑会直接写回源目录中的 `SKILL.md`，删除只移除链接、不会删除源目录。名称冲突或目标已存在时拒绝覆盖；重复链接同一源目录会提示已存在。不再提供手动新建空白技能的表单入口（仍可编辑现有技能）。
  - 用户级内置模板技能 `session-lookup`（`templates/user/.agents/skills/session-lookup`，复制或链接到 `~/.agents/skills` 后即可使用）：根据对话 ID（侧栏右键「复制对话 ID」获得）只读查询 `~/.1z/sessions.db` / `1Z_HOME/sessions.db`，梳理其他对话聊了什么、得出了什么结论与遗留事项；附带只读脚本 `scripts/query_session.py`（支持 `--list`、`--last-turns`、`--include-tools`、`--include-thinking`、`--max-chars` 等参数）。
  - 在输入框键入 `/` 会在输入框上方浮出分组补全面板（覆盖在对话区域之上，不挤压对话区）：按「最近使用」（最近调用过的技能，按 `recent_skills` 持久化）与「Skills」分组展示，每行包含 `/` 图标、固定宽度技能名与单行截断描述，默认预览 4 个并提供「显示更多 Skills 还有 N 个 Skills」；点击后展开全部技能并变为限定高度的可滚动区域；`↑` `↓` 选择，`Enter`/`Tab` 接受，鼠标点击也可；发送时自动展开为 pi-rust 风格的 `<skill>` 调用块。
- **记忆（Memory，CodeBuddy「Code Body」格式，用户级 + 项目级）**：
  - 存储结构对齐 CodeBuddy 记忆系统，但工程记忆保存在工程目录内：用户级 `~/.1z/memory/`、项目级 `<workspace>/.1z/memory/`（不使用 `~/.codebuddy/projects/<project-key>/memory/`）。每个目录包含 `MEMORY.md` 索引（每行 `- [Title](file.md) — description`）以及带 `name` / `description` / `type` frontmatter 的 `*.md` 主题文件；`MEMORY.md` 中不指向主题文件的其它行原样保留。
  - 系统提示词只说明存在持久记忆系统并要求智能体遵循它，同时注入两级 `MEMORY.md` 索引作为按需加载入口（总长度上限 8000 字符，超出部分截断并提示用 `memory_list` / `memory_read` 浏览），避免常驻上下文随记忆增多而膨胀。
  - 内置四个记忆工具：`memory_read`（读取 `MEMORY.md` 索引或某个主题文件全文）、`memory_write`（创建/更新主题文件并同步其索引行，可用 `indexLine` 自定义索引行，未提供时由 frontmatter 与正文首行推导）、`memory_delete`（删除主题文件并移除索引行）、`memory_list`（列出主题文件及其 frontmatter 摘要）；`scope` 可选 `project`（默认，工程目录内）或 `user`（`~/.1z/memory/`）。写入采用临时文件 + rename 原子替换；每次变更后界面即时刷新。
  - 「记忆」页是左右两栏：顶部可切换「用户记忆 / 项目记忆 / 指令」。左侧以紧凑行列出主题标题和类型，可搜索；右侧展示描述与正文，支持打开文件和删除（删除前确认）。底部可快速添加（生成主题文件并写入索引），并可展开查看 `MEMORY.md` 索引。「指令」列出用户级 `~/.agents/AGENTS.md` 与项目级指令文件 `<workspace>/AGENTS.md`，只读展示正文并可在编辑器中打开。
- **终端工具（Windows 优先 fastsh）**：智能体执行命令统一为一个终端工具。Windows 上检测到本机已安装 [fastsh](https://github.com/)（`1Z_FASTSH_PATH`、`%LOCALAPPDATA%\fastsh\fastsh.exe`、`%USERPROFILE%\.local\bin\fastsh.exe` 或 `PATH`）时，注册 `fastsh` 工具并通过 `fastsh run --cwd <工作区> -q --timeout-ms <ms> <命令>` 执行 POSIX/bash 命令：`rg`、`fd`、`awk`、`jq`、`sed`、`diff`、`wc`、`ls`、`echo` 等内置命令在 fastsh 进程内直接运行，无需每次拉起 bash / PowerShell 子进程；其余命令作为隔离外部进程执行。工具会流式展示输出（合并 stdout/stderr）、识别非零退出码（结构化上报 `command_failed` / `timeout` / `cancelled`）、限制默认 120s 超时并按末尾 2000 行 / 50KB 截断，停止或中断时连同子进程树一起终止。未安装 fastsh 时回退到原有的 `bash` + `powershell` 工具；非 Windows 平台保持 `bash`。
- **联网搜索**：当前没有内置联网搜索工具（`web_search` 已从代码库移除）；模型只能依靠工作区内容与 MCP 工具。
- **结构化提问（`AskUserQuestion` 工具）**：在人机协作与空白模式下可用（PTC 仅单个 shell，不注册），工具执行模式为 `Sequential`（不与其他工具并行阻塞）。当模型遇到离散选项需要用户拍板、需求存在影响实现方向且无法自行查证的歧义、多条路径尝试后受阻需要用户选择前进方向、或涉及删除/推送/共享配置等需确认后果时，可调用 `AskUserQuestion` 一次性提出 1–4 个问题（每题 2–4 个带说明的选项、`header` 短标签、`multiSelect` 多选），系统提示词（`prompts/modes/collab.md` 的 `## Tools`）明确列出上述触发场景并约束小决定自行默认、能用工具查到的事实不要问。问题通过 daemon 的 `QuestionRequested` / `QuestionResolved` 事件与 `RunSnapshot.pending_question` 同步到所有前端，支持断线重连恢复待答卡片；客户端应答通过 `Request::AnswerQuestion` / `Request::SkipQuestion`（协议版本升至 7）。桌面端在输入框上方展示问题卡片（点选、多选、自定义输入、提交、跳过），等待作答期间锁定普通输入与 steer、侧边栏会话状态显示「等待中」，点「停止」或按 `Esc` 仍可中止整轮；CLI 在终端逐题提示输入序号、逗号分隔多选、自定义文字、`s` 跳过整批或直接回车跳过本题（stdin 关闭时自动跳过避免挂起）。用户跳过则模型自行决定并说明；用户中止则工具返回 `Abort` 结束运行。等待用户作答的耗时累计到会话轨迹的 `SessionTrace.wait_user_ms`。
- **任务清单与进度展示（`todo_write` 工具）**：多步或复杂任务中，智能体可调用 `todo_write`（对齐 Claude Code `TodoWrite` 体验：全量更新任务列表，支持 `pending` / `in_progress` / `completed` / `cancelled` 与 `activeForm` 进行中描述）。任务清单随会话持久化到 `sessions.db`（分叉与回退自动同步到对应时间点的清单状态），通过 daemon 的 `TodosUpdated` 事件实时推送到桌面端与 CLI，并在右侧「概览」顶部以进度条、状态标签和可折叠清单实时展示任务进度。
- **MCP（复用 CodeBuddy 配置 + 会话级禁用）**：仅支持全局 MCP 配置，直接复用 CodeBuddy 的共享 `mcp.json`、不新建 1z 自己的文件：按 CodeBuddy 优先级取第一个存在的 `~/.codebuddy/.mcp.json` → `~/.codebuddy/mcp.json` → `~/.codebuddy.json`，都不存在时默认使用 `~/.codebuddy/mcp.json`。配置文件支持 JSONC（`//`、`/* */` 注释与尾随逗号），格式为 `{"mcpServers": {名称: {...}}}`，支持 stdio（`command` / `args` / `env`）、Streamable HTTP 与旧版 HTTP+SSE（`url` / `headers` / `timeout` / `transportType`，缺省 `transportType` 自动先试 Streamable HTTP 再回退 SSE），以及 `disabled` 开关；「设置 → MCP 服务」只读展示解析结果与传输类型，右上角「配置 MCP」按钮直接用系统默认文本编辑器打开该文件（不存在时创建空配置），保存后下一轮自动生效。每轮运行会连接全局未禁用且未被当前会话禁用的服务（Streamable HTTP 走 `Mcp-Session-Id` 会话头与 JSON/SSE 响应，旧版 SSE 走 `endpoint` 事件 + 消息 POST），完成 `initialize` 握手并 `tools/list`，把远程工具以 `mcp__<服务>__<工具>` 暴露给智能体，调用时转发 `tools/call`（文本结果截断至 24K 字符，`isError` 作为失败输出展示），工具卡片显示 `MCP · <工具>` 与 `服务 · 参数摘要`。在右侧「配置 → MCP 服务」里可按当前会话逐项开关；禁用列表随会话保存且分叉继承，修改后从下一轮生效。启动、握手或请求失败的服务会被跳过；未知传输类型标记为「不支持」并跳过，不影响内置工具。CodeBuddy 配置里的 `fastsh` MCP（`fastsh.exe mcp`）与 1z 内置的 `fastsh` 终端工具能力重复，会自动标记为「已内置」并跳过（不改动配置文件，也不出现在会话开关中），避免向模型重复注册终端工具。
- **多模型服务商**：复用 `rpi-runtime` 的模型目录与凭证解析。已移除内置 Anthropic / OpenAI 服务商，只展示用户在「设置 → 模型」中配置的服务商；支持添加任意 OpenAI 兼容（Chat Completions）、OpenAI Responses、Anthropic Messages 协议的服务商。服务商弹窗里逐个模型配置 **上下文窗口**（如 `128K` / `1M` / `1048576`）、**思考强度**（逗号分隔，如 `off,high`、`off,low,medium,high`，或厂商自定义档位如 `no_think`；留空表示该模型不支持思考）与 **图片输入**（勾选「图片」即模型定义 `input` 包含 `image`，对话图片与 `read` 工具图片才会发送给模型），也可在 `~/.1z/config.json` 中补充 `thinkingLevelMap` / `compat` 等高级项。
- **思考强度跟随模型配置**：输入框工具栏的思考强度菜单只列出当前模型声明支持的档位（不支持的模型直接隐藏），默认取模型支持的中/高档位；用户选择会记住，且**按会话隔离**——每个会话在 `Session.model_config` 中保存自己的模型、思考强度与上下文预算，修改 A 会话的配置不会影响 B 会话（新会话创建时复制当前全局默认值作为起点，之后各自独立）；没有打开会话时修改的是新任务的全局默认值（`config.json` 的 `default_provider` / `default_model` / `thinking_by_model` / `context_window_by_model`）。不同厂商、不同模型的档位与上下文长度以各自配置为准（例如 Hy4 flash：1M 上下文，默认 `high`，支持 `high` / `off`）。运行前按会话自己的模型与思考强度构造请求。
- **上下文窗口可调（按模型、按会话）**：同一个模型可以在「模型配置的上下文窗口」以内选择更小的上下文预算（最低 32K，例如 1M 模型提供 `300K` / `600K` / `1M` 三档，512K 模型提供 `150K` / `300K` / `512K`），选择按会话保存到 `Session.model_config`（`context_window_by_model`），切换到其他会话或重启后各自保持。入口在输入框工具栏：思考强度旁显示当前上下文预算的下拉菜单（列出模型档位），以及圆形进度环（悬停显示上下文构成：系统提示词 / 工具及子智能体 / 对话消息 / 连接器及 MCP / 技能，点击弹出上下文预算滑杆）；选择模型原生上限时清除覆盖项，模型配置改小时自动按新上限封顶。该预算不是模型 API 参数，而是客户端预算：用于上下文进度百分比（`已用 / 预算`、70% / 90% 变色）和下一步请求裁剪——每轮发送前按当前生效上下文 + 系统提示词 / 工具定义估算，超出预算时从模型请求中丢弃最早的完整轮次（保留最近一次压缩摘要作为锚点、始终保留最新一轮，工具调用与其结果成组保留），界面与 `sessions.db` 中的完整历史不变；所有历史仍按完整记录统计 Token 与轨迹。需要摘要式压缩时仍可手动执行 `/compact`。
- **上下文进度与自动压缩**：输入框工具栏以圆形进度环展示当前上下文占比（70% / 90% 以上变色），数字 `上下文 xx%` 同时作为无障碍名称；悬停进度环弹出上下文用量卡片，显示百分比、已使用 / 窗口 tokens、分段占比条与五类构成（系统提示词、工具及子智能体、对话消息、连接器及 MCP、技能）的估算 tokens。右侧「概览」顶部展示当前模型、上下文长度与思考强度（运行中 / 空闲状态；空闲时在输入框工具栏修改），上下文构成卡片用同一组数据展示更细的分类（工具输出、对话与思考、工具定义、技能与项目指令、系统提示词、连接器及 MCP）。窗口长度取当前模型配置的上下文窗口，若用户设置了更小的上下文预算则取该预算；已用 token 优先取最近一次有效响应的真实 usage，其后的新消息 / 工具结果按文本长度估算，流式输出时包含当前回复；尚无可用 usage（新会话或刚完成 `/compact`）时按当前生效上下文估算并计入系统提示词与工具定义（中文等 CJK 字符按约 1 token/字估算），避免压缩后严重低估。所有 token 数量统一以 K / M 单位显示（如 `422.9K / 1M`、`Tokens: 381.7K`；接近 1M 的数值会正确进位为 `1M` 而不是 `1024K`）。**自动压缩机制**：估算的下一轮请求占用达到上下文预算的 **90%** 时自动调用当前模型生成结构化摘要并追加为检查点（`compact::should_auto_compact`）；在每轮发送前（运行中）与回合结束后 / 切换模型或上下文预算导致当前会话超过阈值时（空闲时）触发，期间输入框上方显示「正在自动压缩上下文（上下文超过 90% 阈值）…」横幅并弹出提示，完成后提示 `已自动压缩上下文（超过 90% 阈值）：X → Y tokens` 并追加可展开的「上下文已压缩」摘要卡片；摘要失败时提示用户并回退到按预算裁剪较早完整轮次，不中断当前任务。
- **斜杠指令（/goal、/compact）**：输入框键入 `/` 时，补全面板按「指令」「最近使用」「Skills」分组列出内置指令与技能，`↑` `↓` 选择、`Enter`/`Tab` 接受；发送以 `/指令名` 开头的消息时优先按内置指令本地处理，不会发给模型（指令名与技能同名时指令优先），运行中也可使用 `/goal`，`/compact` 需等待任务结束。`/goal <目标>` 通过 daemon 保存到会话，可在输入框上方和右侧「配置 → 会话目标」查看，并会注入系统提示词的 `{{goal}}` 段落，成功结束后自动清除目标。运行被中止或出错时保留目标，`/goal` 查看当前目标，`/goal clear` 手动清除。`/compact [额外要求]` 在 daemon 中异步调用当前模型把较早的有效上下文总结为结构化检查点摘要（目标 / 约束 / 进展 / 决策 / 下一步 / 关键上下文），完成后在对话末尾追加一条可展开的「上下文已压缩」摘要卡片：**之前的提问与回答仍完整保留在界面和会话文件中**。后续模型请求依次携带最新摘要、保留的近期原始问答和新消息。优先保留最近一轮完整问答，预算充足时保留两轮。工具输出过大时，将工具批次纳入摘要，优先保留原始问题和最终回答。只剩近期问答且已符合保留预算时，无需生成新摘要。输入框下方的上下文进度也按压缩后的有效上下文计算；压缩期间输入框上方显示「正在压缩上下文…」，并暂时阻止发送新消息。右侧「轨迹」的 Token / 工具调用统计继续按完整会话历史累计。
- **工作模式**：每个会话在开始对话前通过输入框工具栏的模式菜单选择工作模式，新会话使用「设置 → 工作模式 → 新会话的工作模式」（`config.json` 的 `last_mode`）。**对话开始后（已有消息或运行中）工作模式锁定**（与工作区一致，模式按钮禁用），需要换模式时新建任务再切换。提供三种工作模式：**人机协作**（默认）使用完整提示词结构与工具集，并把「我的职责」（`role`，工作区 `.1z/role.md` 优先于设置页）注入系统提示词的 `## User role` 段落：模型只做职责内的事，遇到职责外工作或外部依赖时先完成不受阻的部分并放置明确标记的占位实现，再在末尾按对象写协作说明（背景、需要的交付物与规格、验收标准）；**PTC** 只提供一个 shell 工具（Windows 优先 fastsh，其次 Git Bash，最后 PowerShell），不连接 MCP，模型编写脚本自建工具完成任务，运行前用影子 Git 仓库给工作区打快照（`~/.1z/checkpoints/`，不触碰用户仓库的索引、分支与 stash），变更面板展示最近一次运行快照与当前工作区的差异，输入框上方提供「回退本次运行」按钮，确认后恢复被修改和删除的文件并移除新增文件，下一条用户消息会附带系统提示告知模型已回退；**空白**不发送系统提示词，用于测试裸模能力，工具集为人机协作去掉 `subagent` 后的其余内置工具。仅人机协作注册只读 `subagent` 工具（见下文）。
- **只读子智能体（`subagent` 工具，仅人机协作）**：主智能体可把大范围代码探索（`kind: "explore"`，默认）或独立代码审查（`kind: "review"`）委派给一次性、隔离上下文的子智能体，避免探索噪音灌满主会话上下文；同一轮可并行派发多个（单轮并发上限 4）。子智能体只拥有 `read` 与只读 shell，绝不注册 `write` / `edit` / `todo_write` / 记忆 / MCP / `subagent` 自身；shell 命令经只读白名单硬拦截（拒绝输出重定向、命令替换、写删命令、原地编辑、构建/脚本执行器与非白名单 git 子命令）。执行步骤通过工具结果的流式更新节流推送到折叠工具行与断线重连快照（不修改协议与 SQLite 表结构）；子任务仅限制轮次上限（500，不限制工具调用次数），并受兜底超时（20m）与子上下文预算（≤200K）约束，父任务停止或超时会级联取消；每次运行结束后把轮次、工具调用数、Token、耗时与结果追加记录到 `~/.1z/subagent-runs.jsonl` 便于长期统计；默认 `explore` 走 Easy 预设或较低思考强度、`review` 优先使用「设置 → 模型 → 代码审查子智能体」（`config.json` 的 `subagent.review`）配置的固定模型与思考强度，未配置或不可用时自动回退父会话模型（FauxProvider 测试直接复用父绑定）。子任务的 Token 与模型调用次数计入右侧「轨迹」总统计，但不会计入主会话上下文进度条。子智能体提示词模板位于 `prompts/subagents/<kind>.md`，支持 `~/.1z/subagents/<kind>.md` 覆盖与 `{{workspace}}` / `{{shell_tool}}` / `{{date}}` 占位符。
- **配置与提示词组装结果查看**：右侧「会话信息 → 配置」集中展示会话目标、当前模型（推理强度、上下文窗口与「调整」）、技能（按会话开关，关闭后不进入会话上下文）、MCP 服务（按会话开关且可覆盖全局停用，实时探测连通状态并展示可用工具列表）、项目指令（可在系统编辑器中打开）、记忆、系统提示词与会话上下文；系统提示词与运行路径共用 `onez_core::agent::assemble_system_prompt_with`（按当前会话的工作模式组装静态部分），按段落（基础提示 / Working style / Reply style / Tools 等）折叠展示，会话上下文单独以「会话上下文」卡片展示（会话已开始时读取已保存的快照，否则预览新会话内容），均可逐段展开或一键复制全文，并显示估算 tokens（K/M 单位）。**提示词分两层**：系统提示词固定为静态内容（模板正文、职责、用户级 `~/.agents/AGENTS.md`、工具调用规则），所有会话一致；与工程相关的状态在会话开始时生成一次，作为首条 user 消息（`sessionContext` 自定义消息，模型侧投影为普通用户消息）随对话保存：工程路径、平台、会话隔离的 `Temp dir`（`.1z/tmp/<session-id>/`）、git 初始状态（分支 / HEAD / 工作区状态 / 当前用户最近 10 条提交）、项目级 `AGENTS.md` 指令、记忆索引与可用技能。项目指令与用户级指令冲突时项目级优先，并在会话上下文中明确说明。每条用户提问都包在 `<user_query kind="user|steer">…</user_query>` 中：`user` 表示用户的原始提问，`steer` 表示运行中追加的纠正消息（steer message）。每次运行还会把受模式影响的会话目标（`<goal>`）与 PTC 运行快照命令放在用户轮次之前随该轮发送，不再写入静态系统提示词。系统提示词要求回答简短直接，修改代码后不要复述代码或 diff（只概述改动与验证结果，diff 由右侧「变更」面板查看），并鼓励在同一轮并行发起相互独立的工具调用。提示词模板按模式位于仓库 `prompts/modes/<mode>.md`（`collab.md` / `ptc.md`，Markdown，工具调用规则直接写在模板中、逐工具细节由原生工具 schema 提供；动态占位符 `{{mcp}}`、`{{environment}}`、`{{memory}}`、`{{project_instructions}}`、`{{skills}}` 在静态模板中渲染为空，内容改由会话上下文提供；`{{goal}}` 与 `{{checkpoint}}` 随用户轮次渲染；人机协作另有 `{{role}}`），可用 `~/.1z/modes/<mode>.md`（人机协作还可用 `~/.1z/system.md`）覆盖；每轮重新读取模板，编辑保存后下一轮即生效，无需重新编译或重启（找不到文件时回退内置副本）。空白模式没有模板，请求中不携带系统提示词，也不生成会话上下文。
- **对话轨迹（耗时与用量统计）**：右侧「会话信息 → 轨迹」顶部以卡片展示总时长、开始时间、轮次、模型 / 工具 / 其他耗时堆叠条，以及首字延迟、输出速率、模型调用、输入、输出、工具调用等统计（模型调用按助手回复计数，工具调用按实际工具调用计数）；下方可按「全部 / 思考 / 工具 / 失败」筛选并搜索，按轮次列出实际的思考文本与工具调用事件（失败标红，轮次标题显示该轮工具调用次数「N 次调用」），点击事件可展开思考正文或工具输出并复制，按最新轮次在前逆序展示，默认只展开最近一轮、其余轮次收起，点击轮次标题可单独展开 / 折叠，以及一键全部展开 / 收起事件。总时长、轮次、工具调用与 Token 由对话记录推导，旧会话也能还原；模型 / 工具耗时与响应延迟由 `1z-daemon` 的会话协调线程在运行期间按事件记录（模型耗时按助手消息从发起到结束累计，工具耗时取并行工具区间的并集，首次回复 / 模型首字按轮次 / 请求采样后取中位数），随 `SessionTrace` 持久化到会话 JSON，并通过 `TraceUpdated` 事件实时推送到前端；旧会话未记录耗时则显示 `—` 并给出说明。
- **外观**：暖色浅色 / 深色主题，顶栏一键切换；默认窗口 1600×820，可自由缩放，关闭时记住窗口大小并在下次启动恢复（超过屏幕工作区时自动收缩到可用范围）；拖动缩放窗口时右侧会话信息面板始终贴靠窗口右边缘并随窗口收缩（面板最窄 260px、对话区至少保留 420px，直到窗口最小宽度 980px），对话区超长内容会被裁剪，不会把面板挤出窗口。
- **概览、变更、轨迹与配置（右侧会话信息）**：面板与对话区之间的分隔线可左右拖动（260–760px，并随窗口宽度为对话区保留至少 420px；也可聚焦后用方向键微调），宽度会记入配置并在下次启动恢复。顶部标签为「概览 / 变更 N / 轨迹 N 失败 / 配置」：**概览**以卡片展示任务进度（存在 `todo_write` 清单时置顶显示进度条与步骤状态）、上下文构成（分段条 + 各类 tokens）、耗时（模型 / 工具 / 其他堆叠条与工具调用 / 失败 / 输出速率 / 输入 / 输出统计）、变更（最近轮次 / 整体的文件数与 ±行数，过程产物默认隐藏）与配置摘要（技能 / MCP / 记忆 / 项目指令），并可一键跳到压缩、变更、轨迹与配置；**变更**顶部可切换「按轮次 / 整体」，头部显示文件数、±行数与「回滚本轮改动」，以紧凑平铺列表展示成功写入的文件（轮次标题使用独立底色条与间距区分、可点击折叠并在滚动时吸顶；文件列表独立滚动并为滚动条预留右侧空间；单击行内联预览、双击在编辑器中打开，悬停显示回滚与打开图标，行内展示文件名、相对目录、±行数与 A/M/D），失败的写入不再展示；回滚仅作用于最新一轮的改动（旧轮次视为已通过，不显示回滚入口）；新建的过程产物默认过滤隐藏（依据会话来源、项目 `.gitignore`、`.1z/tmp` 约定、用户提及与其他改动文件引用，而非目录或后缀），并在列表上方提供一键显示；**单击文件行在独立的 Diff 窗口中查看该文件的差异**（不再在右侧面板内联预览；双击仍然直接用「Diff 打开程序」打开外部程序）：Diff 窗口可切换「左右 / 内联」布局，可「折叠未变更 / 展开全部」（折叠时每处变更保留上下 3 行上下文，折叠条可点击展开；也可直接点击列表底部的「折叠未变更」/「展开全部」按钮），工具栏提供「上一处变更 / 下一处变更」按钮及 `n/m` 位置指示，快捷键 `F7` 在 Diff 窗口内跳到下一处变更、在主窗口重新打开最近查看的 Diff 文件，Diff 窗口左右布局下两栏始终平分宽度并同步横向滚动，并提供「在编辑器打开」（按「设置 → 通用 → Diff 打开程序」启动外部程序，支持 `{old}` / `{new}` / `{diff}` 占位符）与「回滚此文件」（用快照中的旧内容恢复文件，新增文件则删除）；**轨迹**顶部显示耗时堆叠条与首字延迟 / 输出速率 / 输入 / 输出统计，下方可按全部 / 思考 / 工具 / 失败筛选并搜索，按轮次列出实际思考与工具调用事件，点击轮次标题可折叠整轮，点击事件展开思考正文或工具输出并支持复制与「全部展开」；**配置**包含上文所述的会话目标、技能、MCP、项目指令、记忆与可折叠系统提示词（模型与上下文窗口/思考强度统一由任务页输入框工具栏调整）。
- **快捷键与设置**：全局快捷键可在「设置 → 快捷键」配置（默认 `Ctrl+,` 打开设置、`Ctrl+N` 按 Middle 预设新建对话、`Alt+1` / `Alt+2` / `Alt+3` 分别按 Easy / Middle / High 预设新建对话；支持 `Ctrl+` / `Mod+` 组合与 `+` 或 `-` 分隔，留空禁用）。设置页顶部提供「打开设置文件」按钮，使用配置的编辑器程序打开 `~/.1z/config.json`（命令模板新增 `{file}` 占位符）；「后台服务」卡片同时提供「重启后台服务」与「重启客户端」按钮，重启客户端会确认后关闭当前窗口并自动拉起新的客户端进程。
- **零遥测**：配置、记忆、技能落在本机纯文本文件，会话与消息使用本机 SQLite 数据库（WAL）；除模型请求外无网络访问。

## 快速开始

需要 Rust 1.88+。Workspace 通过路径依赖引用 `../deps/pi-rust/` 和 `../cpui/`。目录布局及隔离运行方法见[接续开发指南](docs/development.md)。

```bash
# 在 E:\aigc\1z 下：一次构建桌面端、守护进程与 CLI
cargo build --release
./target/release/1z.exe          # 首次会提示自动拉起同目录的 1z-daemon.exe
```

只修改前端时可以只重建 `onez-desktop`：先关闭 `1z.exe`（正在执行的任务仍在 `1z-daemon.exe` 中继续），执行 `cargo build --release -p onez-desktop`，再启动 `1z.exe` 即可连回同一个守护进程，运行中的任务与待注入消息不受影响。

命令行前端（与桌面端共用同一个守护进程）：

```bash
./target/release/1z-cli run --workspace E:\aigc\1z "解释一下这个工程"   # 新建会话并执行
./target/release/1z-cli run --session <id> "继续"                       # 继续已有会话
./target/release/1z-cli run --workspace E:\aigc\1z --mode ptc "整理这个工程的 README"   # 指定工作模式执行
./target/release/1z-cli chat [--workspace <dir>] [--session <id>]     # 交互式对话（/new /id /mode /help /exit）
./target/release/1z-cli chat --workspace E:\aigc\1z --mode ptc        # 以 PTC 模式开始交互式对话
./target/release/1z-cli list                                         # 列出会话
./target/release/1z-cli abort <id>                                   # 停止该会话当前运行
./target/release/1z-cli stop                                         # 请求守护进程退出
./target/release/1z-cli ping                                         # 检查 daemon 是否在线
```

首次启动会以当前目录作为工作区，生成 `~/.1z/`（可用 `1Z_HOME` 覆盖）。配置模型有两种方式：

1. **界面内配置**：左下角「设置 → 模型服务商 → 添加服务商」。以 DeepSeek 为例：
   - 服务商 ID：`deepseek`，接口协议：`OpenAI 兼容（Chat Completions）`
   - Base URL：`https://api.deepseek.com`
   - API Key：你的 Key
   - 模型：例如 `deepseek-chat`（上下文窗口 `128K`，思考强度 `off,low,medium,high`）与 `deepseek-reasoner`（`1M`，`low,high,max`）。上下文窗口与思考强度因厂商和模型而异，请按模型实际能力填写
2. **直接编辑** `~/.1z/config.json`（`models.providers` 与 `rpi` 的 `models.json` 结构一致）。

把 `templates/` 中的示例复制到你的项目或用户目录即可体验技能与记忆：

```bash
# 项目级：技能 → <项目>/.agents/skills，项目记忆 → <项目>/.1z/memory/，指令 → AGENTS.md
cp -r templates/workspace/.agents templates/workspace/.1z templates/workspace/AGENTS.md  <你的项目>/
# 用户级：技能 → ~/.agents/skills，用户记忆 → ~/.1z/memory/
mkdir -p ~/.agents ~/.1z && cp -r templates/user/.agents/skills ~/.agents/
cp -r templates/user/memory ~/.1z/memory
```

## 快捷键与输入框行为

| 操作 | 效果 |
|---|---|
| `Enter`（空闲） | 发送消息；若输入是 `/技能名 参数` 则展开调用对应技能 |
| `Enter`（运行中，输入框非空） | **直接通过 Steer 追加到当前对话，不中断输出** |
| `Shift+Enter` | 输入框内换行 |
| `Ctrl+V`（剪贴板为图片） | 把截图 / 图片作为附件添加到输入框上方（纯文本剪贴板仍正常粘贴文字） |
| 「添加图片」/ 拖入图片文件 | 选择或拖入 PNG / JPEG / GIF / WebP / BMP 图片作为附件，可移除；纯图片也能直接发送 |
| `Esc`（运行中且无弹窗） | 停止生成并丢弃待注入消息 |
| `/` | 在输入框上方弹出分组技能补全面板（最近使用 / Skills，可展开更多）；`↑` `↓` 移动，`Enter` / `Tab` 接受，鼠标点击也可 |
| `Ctrl+,`（默认，可在设置中修改） | 进入设置页 |
| `Ctrl+N`（默认，Windows/Linux；macOS 为 `Cmd+N`，可在设置中修改） | 按 Middle 预设新建对话 |
| `Alt+1` / `Alt+2` / `Alt+3`（默认，可在设置中修改） | 分别按 Easy / Middle / High 预设新建对话 |
| 用户消息「复制」/「修改」 | 复制文本；修改会载入输入框，发送后从该消息创建新分支并重新生成 |
| AI 回复「分叉」 | 保留截至该回复的对话并创建新分支 |

## 数据与目录

```
~/.1z/                         # 应用主目录（1Z_HOME 可覆盖）
├── config.json                # 界面偏好、默认模型、服务商与 API Key
├── memory/                    # 用户级记忆（MEMORY.md 索引 + 带 frontmatter 的主题文件）
├── system.md                  # 可选：覆盖人机协作模式的系统提示词模板（~/.1z/modes/collab.md 优先）
├── modes/<mode>.md            # 可选：按模式覆盖系统提示词模板（collab / ptc）
├── subagents/<kind>.md        # 可选：覆盖只读子智能体模板（explore / review）
├── rename.md                  # 可选：覆盖新会话自动重命名提示词模板（优先于仓库 prompts/rename.md）
├── daemon.json                # 运行中 daemon 的监听端口、token、pid 与协议版本（自动生成）
├── daemon.lock                # daemon 单实例锁（自动生成）
├── daemon.log                 # daemon 日志（由前端自动拉起时追加写入）
├── sessions.db                # SQLite 会话库（sessions 元数据、message_payloads 消息正文、session_messages 映射；WAL）
├── subagent-runs.jsonl        # 只读子智能体运行日志（每次调用的轮次、工具调用数、Token、耗时与结果，JSONL）
├── subagents/review-templates/# 可选：用户自定义或覆盖的代码审查规则模板（*.md）
├── checkpoints/               # PTC 工作区快照
└── diffs/
    ├── snapshots/<会话>/<调用>/ # write / edit 的 old.txt、new.txt、meta.json
    └── open/<会话>/<文件>/      # 点击「打开 Diff」生成的 old.txt、new.txt、change.diff

~/.agents/
├── AGENTS.md                  # 用户级指令（可选，只读注入系统提示词）
└── skills/<name>/SKILL.md     # 用户级技能（.agents 规范）

<workspace>/
├── .agents/skills/<name>/SKILL.md # 项目级技能
├── .1z/memory/                # 项目级记忆（工程目录内：MEMORY.md 索引 + 主题文件）
├── .1z/role.md                # 可选：工作区职责说明（人机协作模式的 {{role}}，优先于设置页）
├── .1z/review.md              # 可选：项目级代码审查规则（注入 review 子智能体提示词，可在右侧「配置」页从模板加载）
├── AGENTS.md                  # 项目指令（只读注入会话上下文）
└── .git/                      # 用于在输入框下方显示当前分支（只读 .git/HEAD）
```

各来源的加载优先级：

- 技能：`<ws>/.agents/skills` → `~/.agents/skills`，同名先加载者胜出（项目覆盖用户）。
- 系统提示词模板：`~/.1z/modes/<mode>.md`（可选覆盖）→（仅人机协作）`~/.1z/system.md` → 仓库根目录 `prompts/modes/<mode>.md`（从可执行文件 / 当前目录向上查找）→ 内置副本；空白模式没有模板；占位符之外的文字可自由编辑，未知占位符原样保留。
- 自动重命名模板：`~/.1z/rename.md`（可选覆盖）→ 仓库根目录 `prompts/rename.md` → 内置副本；`{{prompt}}`（或 `{{message}}`）占位符替换为第一条用户消息，未写占位符时追加在末尾。
- 子智能体模板：`~/.1z/subagents/<kind>.md`（可选覆盖）→ 仓库根目录 `prompts/subagents/<kind>.md` → 内置副本（空文件跳过）；支持 `{{workspace}}` / `{{shell_tool}}` / `{{date}}`（`review` 额外支持 `{{review_rules}}`，自动注入 `<workspace>/.1z/review.md`，未写占位符时追加在末尾）。审查规则模板内置 `general` 与 `game-lua`，可在 `~/.1z/subagents/review-templates/*.md` 自定义扩展或在桌面右侧「配置 → 代码审查规则」一键加载到当前项目。
- 每轮对话开始前都会重新读取提示词模板并组装静态系统提示词，因此在界面或磁盘上修改后下一轮立即生效；工程状态、项目指令、记忆与技能在会话开始时固定为「会话上下文」消息，后续轮次复用该快照（不随磁盘上的文件变化）。

## 架构

```
prompts/
├── modes/        按工作模式的系统提示词 Markdown 模板（collab.md / ptc.md，运行时读取，编辑后下一轮生效）
├── subagents/    只读子智能体提示词模板（explore.md / review.md，运行时读取，空文件跳过）
└── rename.md     新会话自动重命名提示词 Markdown 模板（运行时读取，编辑后下一个新会话生效）

crates/
├── onez-core/      无界面内核（可独立作为库使用）
│   ├── config.rs    AppConfig(~/.1z/config.json)（含按模型思考强度与上下文预算、用户级任务预设 presets、快捷键、职责 role 与 last_mode）、服务商表单、模型目录、rpi-runtime 解析、上下文预算档位
│   ├── mode.rs     工作模式定义（blank / collab / ptc）、ModeState、职责解析与回退提示语
│   ├── checkpoint.rs 工作区快照影子 git 仓库（创建、变更列表、文件回读、回退、审查命令）
│   ├── diff.rs      write / edit 文件快照（old/new/meta）、行数统计、unified patch 与 Diff 程序命令拼装
│   ├── paths.rs    数据目录（~/.1z 应用主目录）与 .agents 技能根目录解析
│   ├── skills.rs   .agents/skills 下 SKILL.md 加载/创建/更新/删除、已有技能文件夹目录链接（link_skill_dir / 删除仅移除链接）、系统提示词清单、/技能 展开与回显
│   ├── memory.rs    CodeBuddy 风格记忆（MEMORY.md 索引 + frontmatter 主题文件）、原子写入、索引同步、记忆目录解析、项目指令文件发现
│   ├── prompt.rs    按模式加载提示词模板（Markdown + 占位符）、静态系统提示词组装与会话上下文 / <user_query> 包装（环境 / git 基线 / 项目指令 / 记忆 / MCP / 技能）
│   ├── title.rs     新会话自动重命名：rename.md 模板加载与占位符填充、模型标题生成与清洗、是否允许覆盖的判定
│   ├── commands.rs  内置斜杠指令注册与解析（/goal、/compact），供补全与发送路径共用
│   ├── compact.rs   /compact 摘要提示词、模型摘要调用、compactionSummary 消息、LLM 边界投影与按上下文预算裁剪请求（fit_messages_to_budget）
│   ├── subagent.rs  只读子智能体工具（SubagentTool / SubagentRuntime / SubagentLimits、只读 shell 校验、模板加载、步数/超时/取消与进度推送、usage 与 details 汇总）
│   ├── image.rs     图片输入：附件加载与归一化（缩放 / 转码）、base64 解码、UI 预览 PNG、带图片的用户消息 Blocks 构造
│   ├── session.rs   会话模型与 SQLite 增量持久化（元数据、消息 payload 共享、session_messages 映射、fork 引用共享、删除清理孤儿）、SessionTrace 耗时/累计用量与逐轮 TurnTrace/TraceEvent
│   ├── trace.rs     对话轨迹汇总（TraceSummary 会话统计、summarize_turns 逐轮拆分与事件推导、紧凑时长格式化）
│   ├── todo.rs      会话任务清单模型（TodoItem / TodoStatus）、参数解析、进度格式化与消息历史恢复
│   ├── tools.rs     自定义 AgentTool：memory_read / memory_write / memory_delete / memory_list（user/project 作用域）、todo_write、fastsh
│   ├── markdown.rs  轻量 Markdown 块级/行内解析器
│   ├── daemon/      协议、客户端、会话并发控制与服务启动
│   │   └── server/  连接和订阅（transport）、RPC 请求（requests）、会话落盘与事件广播（coordinator）
│   ├── agent.rs     AgentService、运行请求、UiEvent 与公开接口
│   └── agent/       运行循环、Steer 注入与停止控制、提示词与预算、工具装配和运行测试
├── onez-daemon/    常驻后台进程（bin `1z-daemon`）：持有 AgentService 与会话持久化，脱离前端生命周期
├── onez-cli/       命令行前端（bin `1z-cli`）：复用同一 daemon 协议
└── onez-desktop/   基于 CPUI 的桌面端（bin `1z`）
    ├── app.rs       OnezApp、初始化与 daemon 连接
    ├── app/         会话、模型、工作区、工作模式、发送与分叉、指令、事件、图片、链接打开、界面状态和窗口布局
    ├── chat.rs      聊天页面布局、欢迎页与会话标题
    ├── chat/        对话记录、工具卡片、附件与输入框、模型与预算控件、指令补全及模式菜单
    ├── sidebar.rs   三档任务预设按钮、紧凑导航块、按空间 / 时间 / 标签会话列表（标签纯色圆点、吸顶分组标题）
    ├── views.rs / views/           设置导航、技能、记忆、偏好、服务商、MCP 与确认弹窗
    ├── inspector.rs / inspector/   右侧面板、变更收集、内联 Diff、回滚、轨迹、配置、图片与编辑器
    ├── markdown_view.rs  Markdown → CPUI 组件（链接可点击，返回目标交给 app/links.rs 打开）
    └── theme.rs / widgets.rs  暖色浅/深主题、界面/对话/代码字体栈与通用小部件（代码与行内代码统一使用 JetBrains Mono / Maple Mono NF CN / Cascadia / Consolas 等宽字体栈）
```

一次运行的路径：

```
onez-desktop（OnezApp）或 1z-cli
   └─ DaemonClient（本机 TCP JSON-RPC：命令连接 + 事件订阅连接）
        └─ 1z-daemon 进程
             ├─ 每轮从磁盘重载模型配置
             ├─ AgentService (onez-core, Tokio 后台线程)
             │    ├─ rpi_runtime::RuntimeConfig::resolve  → ResolvedModel(provider, model, thinking)
             │    ├─ 每轮重载提示词模板 → assemble_system_prompt_with（静态）；会话首轮生成会话上下文（sessionContext 消息）
             │    ├─ 组装工具：人机协作模式为 rpi-tools(read 接入 OriginalImageProcessor 读取图片 / write / edit) + fastsh（Windows 且已安装，否则 bash/powershell）+ todo_write + memory_read / memory_write / memory_delete / memory_list + 只读 subagent，并连接 MCP；空白模式相同但不注册 subagent；PTC 只给一个 shell 工具
             │    ├─ PTC 模式在运行前创建工作区快照
             │    ├─ 按当前模型的上下文预算裁剪发送给模型的历史（保留摘要锚点与最近轮次；可见历史不变）
             │    └─ rpi_agent::AgentBuilder → Agent::prompt_message(UserMessage：文本 + 图片 Blocks) → 流式 AssistantMessageEvent
             └─ 会话协调线程：把 MessageEnd / TurnSettled / RunFinished 增量写入 sessions.db（新消息只追加 payload 与映射，不重写历史）
                  ├─ 按事件累计 SessionTrace 与逐轮 TurnTrace/TraceEvent（模型 / 工具 / 等待耗时、首字与首次回复采样、每轮模型响应与工具执行事件）并广播 TraceUpdated
                  └─ 更新运行快照并广播 UiEventWire（订阅端断线重连可拿快照；前端 Waker 唤醒重绘）
```

- **独立后台进程**：运行、待注入消息和对话落盘全部在 `1z-daemon` 内完成。前端关闭/重建后，daemon 中的 run 继续执行；重开前端时通过 `Subscribe` 获取 `DaemonSnapshot`（运行中的 streaming 回复、工具状态、待注入 steer 消息与活跃会话的最新记录）。`~/.1z/daemon.json` 保存端口与 token，供多个前端/CLI 复用同一 daemon；单实例锁防止重复启动。「设置 → 后台服务」显示守护进程状态（PID / 端口）并提供「重启后台服务」按钮：确认后等待旧进程优雅退出，拉起新的 `1z-daemon` 并自动重新连接、恢复已保存的会话与运行快照（重启会中断正在运行的任务）。
- **Steer 追加与停止**：运行中发送消息统一走 `AgentService::steer_message`（对应 daemon `SteerMessage` RPC），直接写入 pi-rust 的 `Agent::steer` 队列，并由 `agent/queue.rs` 的 `QueueState` 兜底覆盖「Agent 尚未构建」「`agent_loop` 刚结束尚未清空句柄」两个竞态窗口，确保任何时机发送的 steer 既不丢失也不重复；前端在收到 `UiEvent::Steered` 时立即在流式回复下方渲染「待注入」气泡，待 agent 实际注入发出 `MessageEnd(User)` 后无缝转为正式消息。「停止」调用 `Agent::abort()` 中止当前回复并以 `StopReason::Aborted` 写入历史，同时丢弃尚未注入的 steer；下一次请求只发送成对的工具调用和结果，旧会话遇到工具配对错误也可在原会话继续。
- **Fork**：daemon 的 `ForkSession` RPC 由 `SessionStore::fork_before_user` / `fork_at_assistant` / `fork_edited_user` 在 SQLite 中复制 `session_messages` 映射引用并共享消息 payload（不复制历史正文），生成新 id、`parent_id` 指向源会话；前端切换会话后直接以这段历史启动新运行。
- **斜杠指令**：`SetSessionGoal` RPC 持久化 `Session.goal` 并更新运行中句柄；`run_loop` 在本轮正常结束、目标仍是本轮注入的那一个时，在 `RunFinished` 之前发出 `SessionGoalCleared`，daemon 协调线程据此清空 `Session.goal` 并落盘、广播给订阅端（中止或出错的运行不清理）；`CompactSession` RPC 在 `AgentService` 后台任务中调用当前模型生成摘要，通过 `Compacted` 事件让协调线程把摘要标记追加到会话记录并广播给订阅端。Agent 的 `convert_to_llm`（`compact::project_to_provider`）按最新的 `compactionSummary` 投影摘要、标记保留的原始轮次和新消息。SQLite 仍只追加一条摘要标记，保留的问答复用已有消息。
- **上下文预算**：`Session.model_config.context_window_by_model` 保存每个会话内各模型（`provider/model`）选择的上下文预算（未打开会话时为全局 `AppConfig.context_window_by_model`），`effective_context_window` 按 `[32K, 模型配置窗口]` 封顶，`context_window_presets` 生成如 1M → 300K / 600K / 1M 的档位；前端工具栏滑杆与设置页共用 `SessionModelConfig::set_context_window` 并通过 `SetSessionModelConfig` RPC 写入会话记录（`sessions.model_config`），运行中的 daemon 也会收到同一份会话配置供下一轮使用。`run_loop` 每轮以会话的模型配置覆盖全局配置后再解析模型，并用 `estimate_static_overhead_tokens` 估算系统提示词 / 工具定义，再调用 `compact::fit_messages_to_budget` 从模型请求中丢弃最早的完整轮次以适配预算；Agent 只运行裁剪后的历史，本轮新增消息再拼回完整可见历史，因此会话文件、界面与轨迹统计均不丢消息。该机制完全在客户端完成，不依赖模型 API 提供上下文参数，也不改变模型计费。
- **图片输入与读取**：桌面端把选择 / 粘贴 / 拖入的图片经 `onez_core::image::image_content_from_bytes`（复用 `rpi-tools` 的 `prepare_inline_image` 归一化与限制）转成 `ImageContent`，发送时由 `DaemonClient::start_run` 的 `images` 字段随 `StartRun` 传到 daemon；`run_loop` 用 `rpi_agent::Agent::prompt_message` 发送含 `Content::Image` 的 `UserContent::Blocks`，会话协调线程在 `MessageEnd(User)` 时原样落盘，前端在用户气泡中解码 `preview_png` 并缓存缩略图 `Bitmap`。`read` 工具配置 `ReadToolOptions.image_processor = OriginalImageProcessor`，工具结果的图片块随 pi-rust 请求发给模型（模型定义需包含 `image` 输入模态），展开后的工具行同样渲染图片预览。服务商表单的「图片」勾选对应 `ModelDefinition.input = ["text", "image"]`。

## 开发与测试

使用编码智能体接手项目时，先读 [AGENTS.md](AGENTS.md)。[接续开发指南](docs/development.md) 提供执行链路、并发规则、分模块测试命令和后续任务的验收条件。

同一会话的写请求和后台事件由 `daemon/lifecycle.rs` 协调。若会话正在运行，另一个客户端的启动请求会在修改配置或截断历史前被拒绝。删除运行中的会话会中止任务并清除快照，订阅者仍会收到结束通知。

```bash
cargo test --locked --workspace # 核心逻辑、工作模式、交互、离屏渲染和 daemon IPC
cargo clippy --workspace --all-targets
cargo run -p onez-desktop --example screenshots -- target/screenshots   # 离屏渲染全部页面到 PNG
```

测试覆盖要点：

- `onez-core`：`onez-core` 全部单元测试（含 `/goal`、`/compact` 指令解析、摘要提示词与投影、会话目标注入提示词、保留可见历史的同时仅向模型投影最近摘要及之后的上下文、压缩后上下文估算（CJK 感知且计入系统提示词 / 工具开销）、按模型上下文预算档位与封顶持久化、按会话模型配置隔离与持久化（模型 / 思考强度 / 上下文预算）、按预算裁剪模型请求且保留摘要锚点与最近轮次、图片附件归一化 / 预览 PNG / 带图片用户消息 Blocks、服务商表单「图片」勾选持久化为 `input: ["text","image"]`、技能文件夹目录链接（单技能 / 多技能父目录、重复链接、冲突拒绝、编辑写回源文件、读取源文件更新、删除仅移除链接）），以及基于 pi-rust `faux` 提供者的端到端运行服务测试——正常对话、运行中直接 Steer 注入当前轮（含工具批次后注入、多条顺序注入与模型解析期间注入）、`abort` 停止并丢弃待注入消息（含工具参数流式中断后同会话续聊）、解析失败上报 `RunFailed`、上下文预算裁剪模型请求时可见历史仍完整保留、提示词图片与 `read` 工具读取图片后的图片附件均进入模型上下文、`/compact` 生成摘要消息且运行中拒绝压缩；会话自己的模型配置在运行时覆盖全局配置；daemon 协议往返、客户端全部断开后后台跑完并落盘（含 `StartRun` 携带图片落盘）、运行中重连拿到 live snapshot、外部 `1z-daemon` 进程重启（`onez-daemon/tests/restart.rs`：新 PID / 新端口、旧进程退出）；CodeBuddy MCP 配置复用（路径优先级、JSONC 解析、`disabled`、未知传输标记）及 stdio / Streamable HTTP / 旧版 SSE 三种传输的握手、`tools/list`、`tools/call`（含自定义 headers、会话头与 SSE 响应）与运行中按会话禁用（需本机 Python 启动假 MCP 服务，缺失时跳过）；`fastsh` 工具测试（本机安装 fastsh 时执行）覆盖内置命令与工作目录、非零退出码、超时与取消。
- 工作模式：模式 ID 与序列化、对话开始后锁定规则、职责文件优先于设置、`ModeState` 紧凑序列化（`onez-core/src/mode.rs`）；三种模式的提示词组装与模板覆盖（`prompt.rs`）；影子仓库隔离、排除模式、回退还原与用户仓库不受影响（`checkpoint.rs`）；模式工具集与请求形状（`agent/tests/modes.rs`）；桌面端 `tests/modes.rs` 与 `tests/interaction.rs` 覆盖模式锁定、回退入口条件与设置页 / 配置面板 / PTC 变更 / 回退对话框的离屏渲染。
- `onez-desktop/tests/state.rs`：启动恢复工作区与会话、技能优先级、记忆与指令、`/` 补全、Fork、模型选择与按模型思考强度持久化、按会话隔离模型配置（A 会话修改不影响 B 会话且重启恢复）、删除会话。
- `onez-desktop/tests/interaction.rs`：通过 CPUI 测试台真实点击/输入——`Enter` 发送与 `Shift+Enter` 换行、`/` 补全接受并发送、用户消息「复制」「修改」与 AI 回复「分叉」、运行中直接 Steer 追加消息（单条与连续多条、待注入气泡无缝转正）与「停止」按钮流程（使用 `faux` 提供者的慢速流式脚本）、右侧会话级 MCP 开关持久化、设置页读取 CodeBuddy MCP 配置与「配置 MCP」入口、折叠过程与单行展开（含 `read` 工具图片预览）、模型思考强度菜单（只列模型声明档位）与上下文进度显示、输入框「上下文」滑杆调整按模型预算（进度百分比更新、持久化、选回上限清除覆盖）、「添加图片」打开图片选择框 / 附件缩略图与移除 / 纯图片发送并显示在转录与落盘 / 回显用户图片气泡、服务商弹窗勾选「图片」保存 `input` 含 `image`、技能页添加按钮弹出系统文件夹选择框（用户 / 项目作用域）、链接已有技能文件夹后显示「已链接」、源文件修改同步并仅移除链接、右侧「轨迹」标签页的汇总指标与逐轮查看（默认展开最新轮次、点击第 N 轮切换、展开消息行查看完整内容、切换到「事件」时间线查看模型响应与工具执行耗时）、被终止运行遗留的不完整会话在重启后自动修复为「已停止」并显示中断说明、设置页「后台服务」的重启确认与重新连接、`/goal` 设置/展示/清除目标、`/compact` 压缩后保留历史并追加摘要卡片、压缩后继续对话与二次压缩。
- `onez-desktop/tests/render.rs`：最小窗口（980×640）、默认窗口（1600×820）深色与 1560×960 下所有页面、弹窗、带图片的用户消息与附件栏的离屏渲染冒烟测试。
- 测试中的 `OnezApp::new` 使用进程内 daemon（同一套协议与服务端代码）以便注入 `faux` 提供者；桌面端生产入口 `OnezApp::connect` 使用独立进程的 `1z-daemon`。

## 已知限制与后续方向

- 图片输入支持粘贴截图、选择文件与拖入图片文件并随消息发送，也支持 `read` 工具读取图片文件；暂未实现 `@` 文件引用补全与语音输入。图片需要模型声明视觉输入能力（「设置 → 编辑服务商」勾选「图片」，即模型配置 `input` 包含 `image`），否则供应商可能忽略或拒绝图片内容。运行中暂不支持追加带图片的消息。
- 工具调用自动执行，暂无逐次审批弹窗；上下文窗口与思考档位按各模型实际能力配置，上下文预算可在模型上限内按模型调整（最低 32K）。
- 关闭前端不影响 daemon 中的运行，但 daemon 自身退出或崩溃时未完成的 turn 不会自动续跑（重启时只做会话修复：把缺失工具结果的 tool_call 补上中断说明、丢弃孤立工具结果，让会话可以继续说下去；上下文阈值自动压缩已实现，见上文，摘要失败时回退为只裁剪最早的完整轮次）。
- `/compact` 仍可手动触发（摘要请求与普通对话使用同一模型；自动压缩使用 `AUTO_COMPACTION_INSTRUCTIONS` 与 `auto` 元数据标记）；完成后历史消息继续保存在界面和会话中。再次压缩会结合上次摘要与已移出近期保留范围的消息，继续保留当前近期问答。
- 多个会话可以修改同一工作区。回退会还原整个快照覆盖范围内的差异，请留意其他会话或手工编辑的文件。
- CLI 提供 `run` / `chat` / `list` / `abort` / `stop` / `ping`。`chat` 为逐行交互，不支持流式增量渲染与图片输入。
- MCP 仅支持全局配置（复用 CodeBuddy 用户级 `mcp.json`，不读取项目级 `.mcp.json`）；HTTP / SSE 服务返回 401 时支持 OAuth 2.0 授权（元数据发现 + 动态客户端注册 + PKCE 浏览器登录，令牌保存于 `~/.1z/mcp-auth.json` 并自动刷新）。
- 未加载 `rpi-extensions` 的 `cdylib` 插件与远程模式。
- 自动化（定时任务）尚未实现。

## 许可与致谢

- 本项目：MIT。
- [pi-rust](https://github.com/bigfish1913/pi-rust)：MIT，提供 `rpi-ai`、`rpi-agent`、`rpi-tools`、`rpi-runtime` 及技能 / 系统提示词的设计参考。
- [CPUI](../cpui)：Apache-2.0，原生 CPU 渲染 UI 框架与测试台。
