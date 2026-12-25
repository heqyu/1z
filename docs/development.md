# 接续开发 1z

项目指令在根目录 [AGENTS.md](../AGENTS.md)。这里记录跨模块实现、测试方法和可独立验收的后续工作。任务范围由用户本轮目标决定。

## 在新环境中启动

根目录 [Cargo.toml](../Cargo.toml) 指定 Rust 1.88+、2021 edition 和两个本地工作区。先确认以下相对路径存在。只有 Cargo 注册表依赖已缓存时才加 `--offline`。

```text
父目录/
├── 1z/Cargo.toml
└── cpui/crates/{cpui,cpui-render,cpui-test}/
```

```sh
cargo metadata --locked --no-deps --format-version 1
cargo build --locked --workspace
cargo test --locked --workspace --no-fail-fast
```

CLI 和桌面端在同一目录找 `1z-daemon`。只构建前端可能继续连接旧 daemon。联调后台改动时，用独立的绝对路径设置 `1Z_HOME`，再启动同一构建目录的客户端。以下 PowerShell 示例只检查临时 daemon 的连接和退出，不会向模型发送消息。

```powershell
$previousHome = ${env:1Z_HOME}
$previousDaemon = ${env:1Z_DAEMON_BIN}
$isolated = Join-Path ([IO.Path]::GetTempPath()) ("1z-check-" + [guid]::NewGuid())
$cli = (Resolve-Path 'target/debug/1z-cli.exe').Path
$daemon = (Resolve-Path 'target/debug/1z-daemon.exe').Path
try {
    ${env:1Z_HOME} = $isolated
    ${env:1Z_DAEMON_BIN} = $daemon
    & $cli ping
    if ($LASTEXITCODE -ne 0) { throw "临时 daemon 连接失败" }
    & $cli list
    if ($LASTEXITCODE -ne 0) { throw "读取临时会话失败" }
} finally {
    try {
        if (${env:1Z_HOME} -eq $isolated) { & $cli stop }
    } finally {
        ${env:1Z_HOME} = $previousHome
        ${env:1Z_DAEMON_BIN} = $previousDaemon
    }
}
```

如果出现 Windows 套接字错误 10013，先检查测试环境是否允许访问 `127.0.0.1`。目录链接测试依赖符号链接或 junction 权限。MCP 测试中的本机假服务需要 Python。区分跳过、环境拦截和实际断言失败，记录仍未验证的场景。

## 模块分工

入口文件负责组装和对外导出。同名目录存放具体实现。桌面子模块通过各自的 `impl OnezApp` 共享应用状态。新增内部函数时先用私有可见性，父模块或兄弟模块需要时再用 `pub(super)`。

| 入口 | 修改位置 |
| --- | --- |
| [agent.rs](../crates/onez-core/src/agent.rs) | `runner.rs` 驱动每一轮，`queue.rs` 维护待注入的 steer 消息与中断，`context.rs` 组装提示词并估算开销，`agent/tools.rs` 装配工具，通用工具实现见内核顶层 `tools.rs` 与 `tools/`；`AskUserQuestion` 见顶层 `ask_user.rs`（Broker 负责 oneshot 等待与取消，应答走 `Request::AnswerQuestion` / `SkipQuestion`）。 |
| [tools.rs](../crates/onez-core/src/tools.rs) | `env.rs` 是工作区执行环境（文件读写、Shell 探测、进程树执行与回收），`path.rs` 解析路径，`mutation_queue.rs` 按规范路径串行化写改，`truncate.rs` 与 `output_decode.rs` 处理截断与流式解码，`shell_capture.rs` 采集并净化 Shell 输出，`edit_diff.rs` 负责编辑匹配与 diff 预览；`read.rs` / `write.rs` / `edit.rs` / `bash.rs` / `powershell.rs` / `fastsh.rs` / `todo.rs` / `memory.rs` 各自实现一个工具。 |
| [llm.rs](../crates/onez-core/src/llm.rs) | 协议层。`types.rs` / `model.rs` 定义消息、事件与模型兼容配置，`error.rs` / `retry.rs` / `request.rs` 负责错误分类与可重放请求，`event_stream.rs` 实现单生产者单消费者事件流，`http.rs` / `sse.rs` / `json_parse.rs` / `schema.rs` / `strict_schema.rs` / `cost.rs` 提供代理解析、SSE 解码、JSON 容错、参数校验与计费。四条协议实现分在 `providers/{anthropic.rs,openai_completions.rs,openai_responses.rs}`，`providers/faux.rs` 是测试替身；Anthropic 的请求构型与事件映射在 `providers/anthropic/{build_params,mapper}.rs`。 |
| [provider.rs](../crates/onez-core/src/provider.rs) | `config.rs` 定义服务商与模型配置及协议判定，`values.rs` 展开环境变量模板，`credentials.rs` 解析凭证与 OAuth 刷新，`binding.rs` 持有私有端点、请求头与凭证，`resolve.rs` 构建目录、匹配模型与创建 provider。 |
| [engine.rs](../crates/onez-core/src/engine.rs) | `loop_runner.rs` 实现轮次循环与工具调度，`agent.rs` 提供可 Clone 的 `Agent` 句柄和状态归约，`events.rs` 定义事件与发射器，`hooks.rs` 定义转换器与钩子，`stream.rs` 打开流并处理取消，其余文件定义消息、类型、队列与工具接口。 |
| [daemon/server.rs](../crates/onez-core/src/daemon/server.rs) | 入口创建服务与订阅中心。连接握手和订阅在 `transport.rs`，请求在 `requests.rs`，后台事件、轨迹与持久化在 `coordinator.rs`。 |
| [app.rs](../crates/onez-desktop/src/app.rs) | `state.rs` 定义界面状态，`shell.rs` 管窗口与快捷键。`sessions.rs` 管切换和草稿，`runs.rs` 管发送、Steer 与分叉，`events.rs` 接收更新。模型、模式、工作区、附件和指令分别见 `models.rs`、`modes.rs`、`workspace.rs`、`images.rs`、`commands.rs`。 |
| [chat.rs](../crates/onez-desktop/src/chat.rs) | 输入框和补全在 `composer.rs`，模型和预算控件在 `controls.rs`，等待作答的问题卡片在 `question.rs`。会话分组、回答、工具卡片与待注入的 steer 气泡分别在 `transcript.rs`、`turn.rs`、`process.rs`。 |
| [inspector.rs](../crates/onez-desktop/src/inspector.rs) | `collect.rs` 计算文件变更，`change_list.rs` 从缓存筛选和分组，`changes.rs` 负责变更列表和回滚，`diff_view.rs` 实现独立的 Diff 窗口（左右/内联、折叠未变更、变更跳转、F7 下一处/重开、左右等宽并同步横向滚动）。概览、轨迹、配置、图片和外部编辑器分别在 `overview.rs`、`timeline.rs`、`config.rs`、`image.rs`、`editor.rs`。 |
| [views.rs](../crates/onez-desktop/src/views.rs) | `skills.rs` 和 `memory_page.rs` 管技能与记忆，`preferences.rs` 管偏好和工作模式，`providers.rs` 管模型服务商，`services.rs` 管 MCP 和后台服务，`dialogs.rs` 管通用确认框。 |

## 追踪一条消息

1. 从桌面 [app/runs.rs](../crates/onez-desktop/src/app/runs.rs) 的 `start_agent_run_inner` 或 CLI 的 `run_turn` 进入 `DaemonClient::start_run_in_mode`。客户端先订阅，收到初始快照后再发送命令。短期订阅用 `subscribe_scoped` 保持句柄到本轮结束。
2. [requests.rs](../crates/onez-core/src/daemon/server/requests.rs) 的 `dispatch` 通过 [lifecycle.rs](../crates/onez-core/src/daemon/lifecycle.rs) 协调同一会话的写请求和事件。通过检查后，`execute_request` 读取历史，校验模式，保存配置和可选回退位置，启动服务并把活跃状态放入 Hub。
3. [runner.rs](../crates/onez-core/src/agent/runner.rs) 的 `run_loop` 逐轮装配模型、提示词和工具。一个 run 可以含多个 turn，一个 turn 可以有多次模型请求。请求标识见 `request_trace.rs`。改变工具或系统提示词时也要检查 token 估算与设置页预览。
4. [coordinator.rs](../crates/onez-core/src/daemon/server/coordinator.rs) 的 `coordinate` 处理事件。`MessageEnd` 增量追加，`TurnSettled` 与 `RunFinished` 检查消息和映射条数，必要时用完整历史补写。Hub 更新快照并发布消息。桌面 [app/events.rs](../crates/onez-desktop/src/app/events.rs) 用 `apply_snapshot` 重连，后续增量进入 `handle_event`。

### 会话并发规则

| 时序 | 应观察到的结果 |
| --- | --- |
| 两个客户端启动同一会话 | 仅一次成功。失败请求携带的 `rewind_to`、技能及 MCP 开关都不能生效，重连仍显示原任务。 |
| 运行中 Steer | 消息注入当前回合，不中断正在进行的输出与工具批次；`Steered` 事件先到，待 agent 实际发出 `MessageEnd(User)` 后转为正式记录。未构建好 `Agent` 或刚结束一轮时到达的消息由 `QueueState` 兜底，不丢失也不重复。 |
| 在模型准备或流式输出时停止 | 任务结束，待注入 steer 清空，保留尚未完成的目标。准备期间取消不应继续发送用户提示。 |
| 活跃时删除会话 | 立即移除会话和快照。丢弃晚到的写入，保留结束通知。收完终态再释放该会话的占用。 |
| 运行中自动压缩 | `Compacted` 只结束本次压缩，run 继续。单独发起的 `CompactSession` 收到该事件后才释放占用。 |
| 压缩后的近期问答 | 检查点的 `retained_turns` 按用户消息界定原始轮次。模型先收到最新摘要，再收到保留的问答及检查点之后的消息。保留的历史回复用内容估算 token，从检查点之后的回复才重新采用 provider usage。 |
| 会话上下文与用户提问 | 新会话首条消息是 `sessionContext` 自定义消息（模型侧投影为用户消息）；压缩后仍在有效上下文最前保留。用户提问与 steer 消息均包在 `<user_query kind="user\|steer">` 中，静态系统提示词不随会话变化。steer 只是运行中的补充、纠正或插入提问，不能因此结束原任务；提示词要求模型区分类型并继续未完成的工作。 |
| 标题在任务结束后才返回 | 仅允许更新仍存在的默认标题。手工标题、已删除会话和重连列表不受影响。 |

修改 RPC 时在 `protocol.rs` 检查序列化和事件双向转换，在 `lifecycle.rs` 明确并发规则，再核对两个客户端与事件协调线程。若变更需要协议升级，同时说明旧客户端收到的错误和重启步骤。不同会话可以指向同一个工作区，会话级互斥无法保护工作区级 Git 操作。

## 从最小测试开始

以下命令从仓库根运行。先跑相关测试，再用完整工作区验证跨模块影响。测试用 `FauxProvider` 模拟模型，用事件和带超时的通道对齐并发步骤。

| 改动 | 命令 |
| --- | --- |
| RPC、断线、重复启动、删除 | `cargo test --locked -p onez-core --lib daemon::` |
| 智能体运行、Steer 注入、停止 | `cargo test --locked -p onez-core --lib agent::` |
| 中断后续聊、工具配对 | `cargo test --locked -p onez-core --lib -- compact::tests::interrupted agent::tests::queue::abort_during_tool_arguments_then_resume_in_the_same_session agent::tests::modes` |
| 运行中 Steer 与停止 | `cargo test --locked -p onez-core --lib -- agent::queue::tests agent::tests::queue` |
| 检查器变更收集和外部编辑器 | `cargo test --locked -p onez-desktop --lib inspector::` |
| SQLite、分叉、摘要 | `cargo test --locked -p onez-core --lib -- session::tests compact::tests` |
| 工作模式、快照 | `cargo test --locked -p onez-core --lib -- mode::tests checkpoint::tests prompt::tests` |
| 外部进程重启 | `cargo test --locked -p onez-daemon --test restart` |
| 窗口操作与渲染 | `cargo test --locked -p onez-desktop --tests` |
| 人工检查各页面 | `cargo run --locked -p onez-desktop --example screenshots -- target/screenshots` |

[agent/tests.rs](../crates/onez-core/src/agent/tests.rs) 提供模拟模型和通用辅助函数。新增的服务级测试按场景放入 `agent/tests/{queue,context,modes,titles}.rs`。只操作队列状态的单元测试放在 [agent/queue.rs](../crates/onez-core/src/agent/queue.rs) 内。重排模块后，使用 `cargo test --locked -p onez-core --lib -- --list` 核对完整测试名，防止旧的 `--exact` 过滤器选中零项。

运行 `cargo fmt --all -- --check` 可定位格式差异。如果基线已有差异，仅整理本次涉及的片段。最后执行 `git diff --check` 并查看 `git status --short`，确认新增文件和版本控制范围。

## 后续候选任务

这些条目按风险排序，开始前先核实当前实现。完成相应任务后删除或更新条目。

1. **PTC 回退确认与实际变更一致**。从桌面 `app/modes.rs` 的 `OnezApp::begin_rollback_run`、`confirm_rollback_run`、`Request::RollbackCheckpoint` 和 `checkpoint::rollback` 跟踪。用临时工作区测试弹窗打开后再编辑同一个文件或新建文件。验收时，预览失效应重新确认，不能覆盖未展示的变化。还需覆盖同工作区另一个会话正在写文件的情况。
2. **工具执行权限**。检查内核 `agent/tools.rs` 中的 `build_tools` 和 `mcp.rs` 中执行边界。设计时明确桌面和 CLI 如何处理待确认动作。验收包括拒绝后无文件副作用、断线重连和取消等待。
3. **跨版本与异常恢复**。从 `SessionStore::recover_interrupted`、数据库初始化和 `tests/restart.rs` 开始。用旧库样本、截断工具调用和未完成的 steer 验证恢复。避免崩溃后重复执行有副作用的工具。

## 跨会话交接

对于未完成的长任务，把下列内容写入交接消息。仅在需要长期共享时更新项目文档。

```text
目标与验收条件
已改动的文件和关键符号
已经跑过的命令与结果
尚未验证的场景或已知限制
下一步最小复现或测试命令
```
