# 1z 开发指南

1z 是 Rust 原生桌面编码智能体。桌面和 CLI 可以同时操作同一会话。用户界面和项目文档使用简体中文，Rust 标识符和代码注释沿用英文。用用户当前使用的语言汇报。

## 接手任务

1. 先确认本轮目标、可观察的完成条件和受影响的客户端。运行 `git status --short --branch`、`git log -5 --oneline`，查看相关差异，保留已有改动。
2. 按下表定位实现和就近测试。产品行为见 [README.md](README.md)，模式规则见 [docs/modes-spec.md](docs/modes-spec.md)，跨模块流程、排查步骤和待办见 [docs/development.md](docs/development.md)。遇到文档和实现冲突，用测试或最小复现核实。
3. 修缺陷时优先写能在旧实现上失败的回归测试。让改动聚焦本次目标，避免夹带全库重排版或依赖升级。涉及运行行为时检查失败、中止和重连路径。

## 从哪里开始

下表中的内核和桌面路径分别相对 `crates/onez-core/src/` 和 `crates/onez-desktop/src/`。同名目录是入口文件的私有子模块。新增逻辑按职责放入对应子模块，跨模块访问优先使用现有接口。保留入口处的公开导出。

| 任务 | 首先查看 |
| --- | --- |
| 发送、排队、停止 | 内核 `agent.rs` 的 `AgentService`，再看 `agent/{runner,queue}.rs` |
| 多客户端、会话落盘、重连 | 内核 `daemon/{protocol,client,lifecycle}.rs`、`daemon/server/{transport,requests,coordinator}.rs` 和 `session.rs` |
| 模式、提示词、工具 | 内核 `mode.rs`、`prompt.rs`、`agent/{context,tools}.rs`、`tools.rs`、`ask_user.rs`、`mcp.rs` 与仓库根目录 `prompts/modes/` |
| 模型、预算与摘要 | 内核 `config.rs`、`compact.rs`、`request_trace.rs`，桌面 `app/models.rs` |
| 模型目录、凭证与解析 | 内核 `provider.rs` 与 `provider/` |
| 智能体执行引擎 | 内核 `engine.rs` 与 `engine/` |
| 桌面状态、发送与事件 | `app.rs` 的 `OnezApp`，再查 `app/{state,sessions,runs,events,modes,commands}.rs` |
| 界面与设置 | 桌面 `app/shell.rs`、`sidebar.rs`、`chat/`、`inspector/`、`views/` |
| 命令行与后台进程入口 | `crates/onez-cli/src/main.rs`、`crates/onez-daemon/src/main.rs` |

## 需要保持的行为

- **开发期无需考虑向后兼容**：重构或移除功能时，不要为旧配置、旧会话数据、旧协议或废弃字段保留兼容层、回退映射或迁移代码；直接删除或修改到位（涉及本机 `~/.1z/` 已有数据时可直接清理或更新）。
- 同一会话的写请求与后台事件经过 `daemon/lifecycle.rs`。拒绝的启动请求不能改写消息、配置或运行快照。删除时仍要结束订阅者的等待，迟到事件不能重建数据。持锁期间不要等待模型、另一个事件或网络响应。
- SQLite 中的消息映射按顺序关联共享正文。写路径用 `try_load` 区分记录缺失和读取失败。压缩只改变发给模型的上下文，保留完整可见历史、分叉引用和图片。
- RPC 变更同步检查两个客户端、序列化往返与重连快照，协议结构变化时递增 `PROTOCOL_VERSION`。
- 影子 Git 仅用于 PTC 快照。模型请求中的工具调用与结果必须在同一批次成对，中断续聊不能重放工具。测试使用临时工作区和 `AppPaths::at`，避免操作用户实际会话、配置、凭证或工作树。不要为了测试停止用户正在运行的 daemon。

## 验证与交接

Release 构建使用默认 `target/release`。如果项目进程占用该目录中的产物，先强制结束对应进程，再在默认目录重试构建。

Rust 1.88+。Cargo 路径依赖为 `../deps/pi-rust` 和 `../cpui`，先核对根 `Cargo.toml`。在仓库根目录按改动选择命令，依赖已缓存时可加 `--offline`。

```sh
cargo test --locked -p onez-core --lib daemon::
cargo test --locked -p onez-desktop --test interaction
cargo test --locked --workspace --no-fail-fast
cargo clippy --locked --workspace --all-targets --no-deps
git diff --check
```

交付前检查工作区和新增文件。说明行为变化、实跑命令、结果与未验证项。若工作跨会话，记录未完成的最小步骤、验证方法和阻塞条件。保持本文件精简，详细设计写入相应的 `docs/` 文档。不要把临时日志、密钥或固定测试总数写进项目指令。
