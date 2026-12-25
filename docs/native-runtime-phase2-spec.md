# 1z 原生底层运行时实施规范 — Phase 2：替换 `rpi-tools` 与移除 `rpi-agent`

> 状态：已实施（依赖 Phase 1 已完成）
>
> 目标工作树：`E:\aigc\1z-native-runtime`（分支 `feat/native-runtime`）
>
> 总览与 Phase 1 规范见 [`native-runtime-spec.md`](native-runtime-spec.md)，后续阶段见 [`native-runtime-phase3-spec.md`](native-runtime-phase3-spec.md)。

---

## 1. 阶段目标与范围

### 1.1 目标
将 5 个内置文件与 Shell 工具（`read`、`write`、`edit`、`bash`、`powershell`）及其底层支撑（工作区环境、路径规范化、按规范路径串行化的写锁队列、流式截断与落盘、跨平台编码解码、进程树清理、编辑匹配与 diff 预览、图片签名识别与内联缩放）原生内聚到 `crates/onez-core/src/tools/` 与 `crates/onez-core/src/image.rs`。

完成后彻底删除：
- `crates/onez-core/src/agent/tool_adapter.rs`
- 工作区对 `rpi-tools` 与 `rpi-agent` 的全部依赖

阶段结束后，`../deps/pi-rust` 仅余 `rpi-ai` 一个依赖（留待 Phase 3 移除）。

### 1.2 代码编写硬性约束
1. **代码只按最终形态书写**：新代码与代码注释只描述当前模块自身的职责与不变量，**禁止**出现历史改动说明、迁移备注、外部仓库对照注释（如“Mirrors TS ...”）、废弃字段占位或注释掉的旧代码。
2. **开发期不做向后兼容层**：不保留未使用的远程 `FileIORouter`、`WriterLease`、`InMemoryExecutionEnv`、RPC 图片校验或未注册工具（`grep` / `find` / `ls`）。
3. **语言与目录规范**：用户可见错误文案、本文档与代码注释使用简体中文；Rust 标识符保持英文；遵守 `AGENTS.md` 的“入口文件 + 同名私有子目录”结构，并在入口处统一导出公开接口。
4. **安全与并发规范**：持同步锁期间禁止 `.await`；文件写锁按规范路径串行化且不泄漏表项；被取消或 drop 的 Shell 调用必须可靠回收整个子进程树。

### 1.3 本期明确不做（Non-Goals）
- 不替换 `rpi-ai` 类型与 HTTP/SSE 协议实现（留待 Phase 3）。
- 不新增或删改对外暴露的工具名与工作模式工具装配规则（`active_tool_names_for` 保持完全一致）。
- 不改变 `SnapshotTool`（`crates/onez-core/src/diff.rs`）的快照落盘路径与 `line_changes` 语义。

---

## 2. `Cargo.toml` 改动清单

以下新增 crate 均已锁定在当前工作区的 `Cargo.lock` 中，支持 `--offline` 验证。

### 2.1 根目录 `Cargo.toml`
- 从 `[workspace.dependencies]` 删除 `rpi-agent` 与 `rpi-tools`。
- 为 `tokio` 增加 `"fs"` feature：
  ```toml
  tokio = { version = "1", features = ["rt-multi-thread", "time", "sync", "macros", "process", "io-util", "fs"] }
  ```
- 新增工作区依赖：
  ```toml
  dirs = "5"
  encoding_rs = "0.8"
  codepage = "0.1"
  memchr = "2"
  unicode-normalization = "0.1"
  ```

### 2.2 `crates/onez-core/Cargo.toml`
- 删除 `rpi-agent.workspace = true` 与 `rpi-tools.workspace = true`。
- 新增通用依赖：
  ```toml
  dirs.workspace = true
  encoding_rs.workspace = true
  codepage.workspace = true
  memchr.workspace = true
  unicode-normalization.workspace = true
  ```
- 新增平台条件依赖：
  ```toml
  [target.'cfg(windows)'.dependencies]
  win32job = "2"
  windows-sys = { version = "0.59", features = [
      "Win32_Foundation",
      "Win32_System_Console",
      "Win32_System_Diagnostics_ToolHelp",
      "Win32_System_Threading",
  ] }

  [target.'cfg(unix)'.dependencies]
  nix = { version = "0.29", features = ["process", "signal"] }
  ```
- **工具参数 Schema 策略**：5 个内置工具的参数 Schema 统一使用 `serde_json::json!({...})` 显式声明（与 `FastshTool`、`TodoWriteTool`、`memory_*`、`AskUserQuestionTool`、`SubagentTool` 保持一致），无需引入 `schemars`。
- **图片缩放策略**：直接使用 `crates/onez-core/Cargo.toml` 已有的 `image = "0.25"`（含 `bmp`/`gif`/`jpeg`/`png`/`webp`），无需引入 `fast_image_resize`。

### 2.3 `Cargo.lock` 刷新
依赖边调整后先运行一次 `cargo check --workspace` 更新 `Cargo.lock`，再使用 `--locked` 运行全部验证命令。

---

## 3. 目标模块结构

将当前单文件 `crates/onez-core/src/tools.rs` 拆分为入口文件与私有子目录，同时将图片格式嗅探与内联缩放合并到 `crates/onez-core/src/image.rs`：

```text
crates/onez-core/src/
├── image.rs                       # 新增图片签名嗅探与内联缩放，移除 rpi_tools 依赖
├── tools.rs                       # 公开门面与统一导出
└── tools/
    ├── error.rs                   # FileError / FileErrorCode / ExecutionError / ExecutionErrorCode
    ├── path.rs                    # 路径规范化、~ / file:// 展开、read 排版变体解析
    ├── mutation_queue.rs          # 按规范路径串行化的写锁注册表（引用计数自动回收）
    ├── truncate.rs                # 头截断 / 尾截断 / UTF-8 尾部裁剪 / 体积格式化
    ├── output_decode.rs           # 增量流解码器（UTF-8 优先 + Windows 控制台代码页回退）
    ├── env.rs                     # WorkspaceEnv：文件读写、流式分块读、Shell 探测、进程树执行与清理
    ├── shell_capture.rs           # Shell 流式采集、ANSI/控制符净化、滚动尾窗、超限临时文件落盘
    ├── edit_diff.rs               # BOM/CRLF 保留、精确与模糊匹配、批量冲突检测、上下文提示与 diff 预览
    ├── read.rs                    # ReadTool（文本分页 + 大文件有界预览 + 图片读取）
    ├── write.rs                   # WriteTool（建父目录 + 写锁保护 + diff 预览）
    ├── edit.rs                    # EditTool（参数规整 + 写锁保护 + 原子批量替换）
    ├── bash.rs                    # BashTool（2s 节流进度更新 + 结构化失败结果）
    ├── powershell.rs              # PowerShellTool（Windows 专用：脚本落盘 + UTF-16LE EncodedCommand）
    ├── powershell_status.ps1      # 注入退出码捕获逻辑的辅助脚本
    ├── fastsh.rs                  # 从原 tools.rs 迁入的 FastshTool 与探测函数
    ├── todo.rs                    # 从原 tools.rs 迁入的 TodoWriteTool
    └── memory.rs                  # 从原 tools.rs 迁入的 memory_* 工具集
```

删除文件：
- `crates/onez-core/src/agent/tool_adapter.rs`

### 3.1 `crates/onez-core/src/tools.rs` 公开导出
保留原公开导出并补充内置工具入口：

```rust
pub use bash::{
    create_bash_tool, BashFailureKind, BashToolDetails, BashToolOptions,
    DEFAULT_BASH_TIMEOUT_SECONDS,
};
pub use edit::create_edit_tool;
pub use env::WorkspaceEnv;
pub use fastsh::{fastsh_available, find_fastsh, FastshTool, FASTSH_TOOL};
pub use memory::{
    memory_tools, MEMORY_DELETE_TOOL, MEMORY_LIST_TOOL, MEMORY_READ_TOOL, MEMORY_WRITE_TOOL,
};
pub use powershell::create_powershell_tool;
pub use read::{create_read_tool, ReadToolOptions};
pub use todo::{TodoWriteTool, TODO_WRITE_TOOL};
pub use truncate::{
    format_size, truncate_head, truncate_tail, TruncationLimit, TruncationOptions,
    TruncationResult, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};
pub use write::create_write_tool;
```

---

## 4. 基础设施子模块设计

### 4.1 错误类型（`tools/error.rs`）

定义文件与执行两类结构化错误，不依赖外部错误 crate 即可清晰区分常见场景：

- `FileErrorCode`：`NotFound`、`PermissionDenied`、`IsDirectory`、`Invalid`、`Aborted`、`Io`。
- `FileError { code: FileErrorCode, message: String, path: Option<String> }`：实现 `Display`、`std::error::Error`，提供 `aborted()`、`from_io(err, path)` 与 `code.as_str()`。
- `ExecutionErrorCode`：`ShellUnavailable`、`Timeout`、`Aborted`、`SpawnFailed`、`Io`。
- `ExecutionError { code: ExecutionErrorCode, message: String }`：实现 `Display`、`std::error::Error`。

### 4.2 路径规范化与解析（`tools/path.rs`）

1. **`normalize_tool_path(path: &str) -> String`**
   - 将所有 Unicode 空白字符（`U+00A0`、`U+2002..=U+200A`、`U+202F`、`U+205F`、`U+3000`）替换为普通 ASCII 空格 `' '`。
   - 若以 `@` 开头则剥离首个 `@`（模型常将 `@path/to/file` 直接作为工具参数传入）。

2. **`resolve_workspace_path(cwd: &Path, raw: &str) -> PathBuf`**
   - 先做 `normalize_tool_path`。
   - 处理 `file://` URL：解析成功且可转为本地路径时使用转换结果；解析失败保留原字面量。
   - 处理 `~`：支持 `"~"`、`"~/..."` 以及 Windows 下的 `"~\\..."`，通过 `dirs::home_dir()` 展开；不展开 `~user` 或环境变量。
   - 绝对路径直接词法清理（折叠 `.` / `..` 但不穿透符号链接）；相对路径以 `cwd.join(path)` 后词法清理。

3. **`resolve_read_path(cwd: &Path, raw: &str) -> PathBuf`**
   - 先得到基础路径 `resolved = resolve_workspace_path(cwd, raw)`。
   - 按顺序生成去重候选列表（应对 macOS 截图文件名、智能引号与 NFD 组合音标）：
     1. `resolved`
     2. 将空格紧跟 `AM.` / `PM.`（不区分大小写）替换为窄不换行空格 `U+202F` + 原大小写 `AM.`/`PM.`
     3. `resolved` 的 Unicode NFD 分解（`unicode_normalization::UnicodeNormalization::nfd`）
     4. 将 ASCII 单引号 `'` 替换为右单引号 `U+2019`
     5. NFD 分解后再将 `'` 替换为 `U+2019`
   - 顺序探测首个存在（`tokio::fs::try_exists`）的候选并返回；均不存在时返回 `resolved`，交由后续读操作报 `NotFound`。

### 4.3 按规范路径串行化的写锁队列（`tools/mutation_queue.rs`）

防止并发（或同一路径通过符号链接 / 相对路径别名）写改操作交错损坏文件：

- `MutationQueueRegistry`：内部持 `std::sync::Mutex<HashMap<String, QueueEntry>>`，`QueueEntry { mutex: Arc<tokio::sync::Mutex<()>>, users: usize }`。
- `QueueLease` 在构造时将 `users += 1`，`Drop` 时 `users -= 1` 并在归零时移除键，确保长时间运行的 daemon 不会积累泄漏表项，且异步任务在等待锁期间被 drop 时也能正确回收。
- **`mutation_queue_key(abs: &Path) -> String`**：
  - 优先 `std::fs::canonicalize(abs)`。
  - 若目标尚不存在（`NotFound`），沿 `abs.ancestors().skip(1)` 向上查找最近的可 `canonicalize` 祖先目录，再拼接剩余相对尾段，保证新建文件与后续覆盖命中同一个队列键；无法规范化时退回 `abs` 字符串。
- 持锁执行规则：
  - 等待锁时若取消信号触发，进入回调后立即检查 `cancel.is_cancelled()` 并返回 `FileError::aborted()`，锁始终持有至回调结束再释放。

### 4.4 截断与体积格式化（`tools/truncate.rs`）

与现有 `FastshTool` 及内置工具保持完全一致的截断边界和序列化字段：

- 常量：`DEFAULT_MAX_LINES = 2000`、`DEFAULT_MAX_BYTES = 50 * 1024`。
- `TruncationLimit`：`Lines` / `Bytes`（`#[serde(rename_all = "lowercase")]`）。
- `TruncationOptions { pub max_lines: Option<usize>, pub max_bytes: Option<usize> }`。
- `TruncationResult`（`Serialize`，字段名 snake_case 与现有一致）：
  - `content: String`
  - `truncated: bool`
  - `truncated_by: Option<TruncationLimit>`
  - `total_lines: usize`
  - `total_bytes: usize`
  - `output_lines: usize`
  - `output_bytes: usize`
  - `last_line_partial: bool`
  - `first_line_exceeds_limit: bool`
  - `max_lines: usize`
  - `max_bytes: usize`
- **行切分规则**：仅按 `\n` 切分（不用 `str::lines()`），若原串以 `\n` 结尾则丢弃末尾空元素，空输入返回 0 行。
- **`truncate_head(content, opts)`**（用于 `read`）：
  - 永不返回截断的半行；若首行自身超过 `max_bytes`，返回空串并置 `first_line_exceeds_limit = true, truncated = true, truncated_by = Some(Bytes)`。
  - 逐行累计字节数（非首行计入 `+1` 字节 `\n` 分隔符），先触及哪个上限就将 `truncated_by` 记为该上限。
- **`truncate_tail(content, opts)`**（用于 `bash` / `powershell` / `fastsh`）：
  - 从最后一行向前收集；若最后一行单独超过 `max_bytes`，通过 `trim_to_last_utf8_bytes` 取其尾部合法 UTF-8 切片并置 `last_line_partial = true, truncated_by = Some(Bytes)`。
- **`trim_to_last_utf8_bytes(text: &str, max_bytes: usize) -> &str`**：从 `text.len().saturating_sub(max_bytes)` 向后推进到合法 UTF-8 字符边界。
- **`format_size(bytes: usize) -> String`**：`<1024` 输出 `"{n}B"`，`<1MiB` 输出 `"({n:.1})KB"`，否则 `"({n:.1})MB"`。

### 4.5 增量流解码器（`tools/output_decode.rs`）

处理子进程任意分包字节流（避免多字节 UTF-8 被截成 `U+FFFD`）与 Windows 非 UTF-8 控制台输出（如简体中文系统的 GBK）：

- `StreamDecoder`：每个输出流（stdout / stderr）独立持有一个实例。
- 常量：`PENDING_LIMIT = 64 * 1024`。
- 解码策略：
  - 非 Windows（默认回退为 `encoding_rs::UTF_8`）：无编码歧义，直接用 `UTF_8.new_decoder_without_bom_handling()` 流式解码并保留尾部不完整多字节序列。
  - Windows（回退延迟解析，首次需要时调用 `GetConsoleOutputCP()`，若返回 0 则退回 `GetACP()`，经 `codepage::to_encoding` 映射，失败则回退 `UTF_8`）：
    - 在遇到首个非 ASCII 字节前，ASCII 前缀立即输出。
    - 遇到非 ASCII 字节后将字节缓存在 `pending`，直到遇到 `\n` / `\r`、流结束，或 `pending.len() > PENDING_LIMIT` 且尾部 UTF-8 有效性已可判定（最多多读 3 字节补全被截断字符）。
    - 提交判定：若整段 `pending` 是合法 UTF-8，则用 UTF-8 解码；否则用系统控制台编码解码；同一命令输出中允许 UTF-8 行与 GBK 行共存。
  - `finish(&mut self) -> String`：流结束时冲刷剩余缓冲。
- 额外提供一次性辅助函数 `decode_output(bytes: &[u8]) -> String`（供 `where` 探测等短命令使用）。

### 4.6 工作区执行环境（`tools/env.rs`）

`WorkspaceEnv` 是直接面向本地 OS 的执行环境（无需抽象出未使用的内存或远端 trait 层次）：

```rust
pub struct WorkspaceEnv {
    cwd: PathBuf,
    mutation_queue: MutationQueueRegistry,
    active_pids: Arc<Mutex<HashSet<u32>>>,
}
```

#### 核心能力
1. **文件操作**：
   - `cwd(&self) -> &Path`、`resolve_path(&self, raw: &str) -> PathBuf`、`resolve_read_path(&self, raw: &str) -> PathBuf`
   - `file_info(&self, path: &Path)`：返回 `FileKind`（`File` / `Directory` / `Symlink` / `Other`）与字节大小（检查取消信号）
   - `read_binary_file(&self, path: &Path, cancel: &CancellationToken)`
   - `read_text_file(&self, path: &Path, cancel: &CancellationToken)`
   - `read_text_file_bounded(&self, path: &Path, max_bytes: usize, cancel: &CancellationToken) -> Result<Option<String>, FileError>`：供 `write` 工具读取改前快照，超过 `max_bytes` 直接返回 `Ok(None)` 跳过 diff 而不把超大文件读进内存
   - `write_file(&self, path: &Path, bytes: &[u8], cancel: &CancellationToken)`：自动 `create_dir_all(parent)` 后写入
   - `create_temp_file(prefix, suffix)` 与 `create_temp_dir(prefix)`：在 `std::env::temp_dir()` 下用 `uuid::Uuid::new_v4()` 生成独占路径，避免并发冲突
   - `with_mutation_queue(&self, path: &Path, cancel: &CancellationToken, f)`：计算 `mutation_queue_key` 并通过 `self.mutation_queue` 串行化

2. **Shell 探测（Windows 关键约束）**：
   - 环境变量覆盖：`ONEZ_BASH_PATH`（若设置但为空、文件不存在或指向 WSL stub，直接返回 `ExecutionErrorCode::ShellUnavailable`，绝不静默回退）。
   - Windows 探测顺序：
     1. `ONEZ_BASH_PATH`
     2. 常见 Git for Windows 安装根（`ProgramFiles\Git`、`ProgramFiles(x86)\Git`、`LOCALAPPDATA\Programs\Git`）下的 `bin\bash.exe` 或 `usr\bin\bash.exe`
     3. `where git.exe`（带 5s 超时与 `CREATE_NO_WINDOW`）反推 Git 安装根（覆盖装在其他盘符的便携版 Git）
     4. `where bash.exe`，**跳过所有位于 `%SystemRoot%` 下（如 `System32\bash.exe`、`SysWOW64\bash.exe`）的 WSL 启动器**
     5. 仍未找到则返回 `ShellUnavailable`，**严禁回退 `cmd.exe`**
   - Unix 探测顺序：
     1. `ONEZ_BASH_PATH`
     2. `/bin/bash` → `PATH` 上的 `bash` → `/bin/sh`
   - 缓存策略：成功探测到的默认 Bash 路径可用 `OnceLock` 缓存（当 `ONEZ_BASH_PATH` 未设置时），避免每次工具调用重复执行 `where`。

3. **子进程执行与进程树回收（核心不变量）**：
   - **非交互默认环境变量**（先写入默认，再覆盖继承环境和调用方 `env`，避免破坏用户显式配置）：
     - `GIT_TERMINAL_PROMPT=0`
     - `GCM_INTERACTIVE=Never`
     - `SSH_ASKPASS_REQUIRE=never`
     - Windows Bash 额外默认 `LANG=C.UTF-8`（若宿主未设置 `LANG`/`LC_ALL`）
   - **输入/输出管道**：`stdin = Stdio::null()`（防止子进程阻塞等输入），`stdout` / `stderr` 均为 `Stdio::piped()`，分别起任务用 `StreamDecoder` 读取并送入共享 `mpsc::Sender<String>`。
   - **Windows 进程树隔离（`win32job` + `windows-sys`）**：
     - 生成子进程时设置 `creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)`。
     - 创建 `win32job::Job`，调用 `job.assign_process(raw_handle as isize)` 将其加入作业对象并记入按 PID 索引的全局表。
     - 通过 `windows-sys` 的 `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)` + `Thread32First`/`Thread32Next` 找到 `th32OwnerProcessID == pid` 的主线程，调用 `OpenThread(THREAD_SUSPEND_RESUME, ...)` 与 `ResumeThread` 恢复执行（确保所有派生进程都在作业对象内，且句柄全部用 `OwnedHandle` RAII 关闭）。
     - 正常结束时仅 `forget(pid)` 释放句柄（不 arm `kill_on_job_close`，允许有意后台驻留的进程不被误杀）；超时、取消或 future 被 drop 时，arm `ExtendedLimitInfo::limit_kill_on_job_close()` 并释放 `Job` 立即结束整个进程树；若作业对象不可用则回退执行 `taskkill /F /T /PID <pid>`（带 `CREATE_NO_WINDOW`）。
   - **Unix 进程组隔离（`nix`）**：
     - 通过 `pre_exec` 调用 `nix::unistd::setsid()` 或 `setpgid(0, 0)` 让子进程成为独立进程组长。
     - 强杀时 `nix::sys::signal::kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL)`，失败则回退单进程 `kill(Pid::from_raw(pid as i32), Signal::SIGKILL)`。
   - **超时、取消与 Drop 守卫**：
     - `ShellProcessGuard` 在 `Drop` 中同步强杀尚未 reap 的 `pid`，确保外层 `tokio::select!` 取消或丢弃 future 时不会产生孤儿进程。
     - 进程退出后给 stdout/stderr 读任务最多 `EXIT_STDIO_GRACE_MS = 100ms` 宽限期排空尾部输出，避免后台子进程继承管道写端导致主调用永久卡死。
     - 超时上限钳制在 `MAX_TIMEOUT_MS = 2_147_483_647`（约 24.8 天），非正数或 `NaN`/`Infinity` 校验报错。

### 4.7 Shell 流式采集与落盘（`tools/shell_capture.rs`）

- 常量：`MAX_TAIL_BYTES = DEFAULT_MAX_BYTES * 2`（100 KiB）、`SPILL_BATCH_BYTES = 64 * 1024`、`NATIVE_OUTPUT_QUEUE = 16`。
- **ANSI 与控制字符净化（`sanitize_and_strip_cr`）**：
  - 完整消费 ANSI 转义序列：CSI（`ESC [` 到 `0x40..=0x7E` 终结字节）、OSC（`ESC ]` 到 `BEL` 或 `ESC \`）、字符集切换（`ESC (`/`ESC )` + 1 字符）、其余 `ESC` 吞掉后 1 字符（不能只删 `ESC` 导致 `[36m` 残留在输出中）。
  - 丢弃其余 C0 控制字符（保留 `\t`/`\n`/`\r`）及 `U+FFF9..=U+FFFB`，最后移除所有 `\r`。
- **滚动尾窗（`CaptureState`）**：
  - 精确统计 `total_bytes`、`completed_lines`、`current_line_bytes`、`last_completed_line_bytes`。
  - 内存中仅保留最后 `MAX_TAIL_BYTES` 的 UTF-8 合法尾部，超出后一次性裁剪到 `MAX_TAIL_BYTES - DEFAULT_MAX_BYTES / 2` 避免每块频繁移动。
- **超限落盘（`OutputSpill`）**：
  - 未超限时将已净化输出暂存在 `pending` 中；一旦触发 `total_lines > DEFAULT_MAX_LINES || total_bytes > DEFAULT_MAX_BYTES`，创建临时文件 `bash-<uuid>.log` 并将历史与后续批次以 64 KiB 粒度追加写入。
  - 若文件创建/写入失败，记录并降级为不落盘（不影响主输出）；命令结束后统一冲刷并返回 `full_output_path`。
  - 仅在调用方中途 drop 未 `finish()` 时清理未完成的临时文件；正常完成并对外暴露 `full_output_path` 后保留供模型后续 `read`。

### 4.8 编辑匹配与 Diff 预览（`tools/edit_diff.rs`）

这是 `edit` 工具成功率的生命线，须完整实现以下语义：

1. **BOM 与换行符保留**：
   - `strip_bom(raw: &str) -> (&str, &str)`：剥离 UTF-8 BOM `\u{FEFF}` 并在写回前原样恢复。
   - `detect_line_ending(text: &str) -> &'static str`：若首个 `\n` 前为 `\r` 则判定为 `"\r\n"`，否则 `"\n"`。匹配与替换统一在 LF 视图进行，写回前恢复原始行尾。

2. **模糊规范化（`normalize_for_fuzzy_match`）**：
   - 去除每行尾随空白（`trim_end()`）。
   - 智能单引号 `‘’‚‛` → `'`；智能双引号 `“”„‟` → `"`。
   - 各类破折号 `‐‑‒–—―−` → `-`。
   - 各类 Unicode 空白（`U+00A0`、`U+2002..=U+200A`、`U+202F`、`U+205F`、`U+3000`）→ ASCII `' '`。

3. **批量原子匹配算法（`apply_edits_with_cancel`）**：
   - 全部 `edits[i]` 针对**同一份原始文件快照**匹配，而非逐条串行套用。
   - 策略选择：先在 LF 原文查精确命中；只要任一编辑精确未命中、其模糊串非空白且在 `fuzzy_content` 中存在，则整批切换到模糊视图进行匹配与重复次数统计。
   - 每条编辑检查：
     - `old_text` 为空 → 收集 `Invalid` 错误。
     - 未命中 → 收集 `NotFound` 错误，并附带**最近似匹配上下文提示**（按行相似度在原文件中定位最接近的片段与行号，避免模型盲猜重试）。
     - 重复命中（`occurrences > 1`）→ 收集 `Invalid` 错误，并列出所有命中的行号与上下文片段。
     - 模糊命中回映到原 LF 文本的字节区间（`original_span`）：逐行/逐字符对齐，若无法映射到不切裂字符的连续原始区间则报 `Invalid`。
   - 区间重叠检测：按 `(match_index, edit_index)` 排序，任两条存在 `prev.end > cur.start` 时收集重叠错误，提示合并为单条编辑。
   - 若存在任意失败项，合并全部失败原因后原子拒绝，**不修改原文件**。
   - 若替换后文本与原文完全一致，返回错误提示无实际变更。
   - 从后向前（按 `match_index` 降序）将所有替换回填到原始 LF 文本，保证未改动区域的尾随空白与特殊符号分毫不差。

4. **Diff 预览与体积/时间熔断（`mutation_diff_details`）**：
   - 常量：`MAX_DIFF_INPUT_BYTES = 512 * 1024`（`old.len() + new.len()` 超限直接返回 `{ "diff_skipped": "content_too_large" }`）。
   - 使用 `similar::TextDiff::from_lines(&old, &new)` 生成带行号的阅读版 `diff`、标准统一补丁 `patch` 以及 `first_changed_line: Option<usize>`。
   - Diff 计算放入 `tokio::task::spawn_blocking` 并套上取消检查与超时上限（如 2s），超时或取消时返回 `{ "diff_skipped": "timeout" | "cancelled" }`，**绝不阻塞或导致已成功的写操作失败**。

---

## 5. 五个内置工具与图片处理设计

所有内置工具直接实现 `crate::engine::AgentTool`，不再经由任何适配层。`execution_mode()` 均保持默认 `ToolExecutionMode::Sequential`（保留与现有行为一致的确定性执行顺序）。

### 5.1 `ReadTool`（`tools/read.rs`）

- **工具名 / Label**：`"read"`
- **输入参数**：
  - `path: String`（必填）
  - `offset: Option<u64>`（选填，1-based 起始行号）
  - `limit: Option<u64>`（选填，最大读取行数）
- **配置选项**：
  ```rust
  #[derive(Clone, Default)]
  pub struct ReadToolOptions {
      pub auto_resize_images: bool,
  }
  ```
  `read` 工具直接调用 `crate::image::read_tool_image(bytes, mime)`（无需外部 `ReadImageProcessor` trait 桥接）。
- **大文件有界分块预览**：
  - 当目标为普通文件且大小 `> READ_CHUNK_BYTES`（64 KiB）时，先读取前 64 KiB 做图片签名嗅探：
    - 若命中图片签名，则读全量交由图片分支处理（保证动图检测如 APNG `acTL` 块可靠）。
    - 否则流式按 64 KiB 分块 UTF-8-lossy 解码选区内容，到达 `offset + limit` 后对文件剩余部分以 1 MiB 分块用 `memchr::memchr_iter(b'\n', ...)` 仅统计总行数，防止大文件 OOM。
  - 小文件或非常规文件直接读全量后按 `\n` 切分。
- **图片分支**：
  - 调用 `crate::image::detect_supported_image_mime_type(&bytes)` 检测签名（支持 JPEG、静态 PNG、GIF、WebP、BMP）。
  - 通过 `crate::image::read_tool_image(&bytes, mime)` 生成保留原图字节的 `ImageContent`（文件 `<= MAX_IMAGE_FILE_BYTES` 时直接保留原图，超限则经 `prepare_inline_image` 缩放），返回 `[Text("Read image file [<mime>]"), Image(content)]`。
- **文本分支与续读提示**：
  - `offset` 超出总行数时返回明确错误（如 `"Offset {offset} is beyond end of file ({total_lines} lines total)"`）。
  - 使用 `truncate_head` 截断，按情况追加提示：
    - `first_line_exceeds_limit`：提示第 `start_line` 行超出 `50KB` 并建议使用 `bash`/`sed` 切片。
    - 被行数或字节数截断：追加 `\n\n[Showing lines {start}-{end} of {file_lines} ({limit_desc}). Use offset={next_offset} to continue.]`。
    - 未被 `truncate_head` 截断但受 `limit` 限制且仍有剩余行：追加 `\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]`。
  - 若截断发生，`details` 携带 `{ "truncation": TruncationResult }`；否则 `details = Value::Null`。

### 5.2 `WriteTool`（`tools/write.rs`）

- **工具名 / Label**：`"write"`
- **输入参数**：`path: String`、`content: String`（均必填）
- **执行流程**：
  1. `abs = env.resolve_path(&input.path)`。
  2. 进入 `env.with_mutation_queue(&abs, &signal, ...)`：
     - 若 `content.len() <= MAX_DIFF_INPUT_BYTES`，用 `read_text_file_bounded(&abs, MAX_DIFF_INPUT_BYTES - content.len())` 捕获改前快照（`NotFound` 视为 `""`）。
     - 调用 `env.write_file(&abs, content.as_bytes(), cancel)`（自动建父目录）。
  3. 在锁外计算 `mutation_diff_details`（若已被取消则记 `diff_skipped("cancelled")`）。
  4. 返回 `AgentToolResult { content: [text("Successfully wrote to {path}")], details, .. }`。

### 5.3 `EditTool`（`tools/edit.rs`）

- **工具名 / Label**：`"edit"`
- **输入参数**：
  - `path: String`（必填）
  - `edits: Vec<{ oldText: String, newText: String }>`（必填，至少 1 条）
- **`prepare_arguments` 规整**（与现有行为保持一致）：
  - 若模型把 `edits` 错传成 JSON 字符串，尝试 `serde_json::from_str` 解析为数组。
  - 若模型误用顶层 `oldText` + `newText`（无 `edits` 字段），自动折叠为 `edits: [{ oldText, newText }]`。
- **执行流程**：
  1. 校验 `edits` 非空。
  2. `abs = env.resolve_path(&input.path)`。
  3. 进入 `env.with_mutation_queue(&abs, &signal, ...)`：
     - 检查 `file_info(&abs)`，确认类型为 `File | Symlink`（否则报 `Could not edit file: {path}. Path is not a file.`）。
     - 读取全文 → `strip_bom` → 记录行尾（CRLF / LF）→ 调用 `apply_edits_with_cancel` → 恢复行尾与 BOM → 写回文件。
  4. 在锁外按 `MAX_DIFF_INPUT_BYTES` 生成 `mutation_diff_details`（含 `diff`、`patch`、`first_changed_line`）。
  5. 返回 `AgentToolResult { content: [text("Successfully replaced {n} block(s) in {path}.")], details, .. }`。

### 5.4 `BashTool`（`tools/bash.rs`）

- **工具名 / Label**：`"bash"`
- **默认超时**：`DEFAULT_BASH_TIMEOUT_SECONDS = 120.0`
- **输入参数**：
  - `command: String`（必填）
  - `description: Option<String>`（选填，5–10 词摘要，供折叠工具行展示）
  - `timeout: Option<f64>`（选填，单位秒）
- **流式进度更新**：
  - 启动前发出一次空 `on_update`。
  - 采集过程中使用 2 秒（`BASH_UPDATE_THROTTLE_MS = 2_000`）节流推送最新截断输出与 `details`；命令结束时必定做一次最终冲刷。
- **输出文案与结构化失败**：
  - 成功且无输出时文案为 `"(no output)"`；截断时追加清晰提示（显示起止行号、总行数或体积、以及 `Full output: <full_output_path>`）。
  - `BashFailureKind`：`CommandFailed`、`Cancelled`、`Timeout`、`ToolFailed`（`#[serde(rename_all = "snake_case")]`）。
  - `BashToolDetails`：`truncation?`、`full_output_path?`、`exit_code?`、`failure_kind?`。
  - 任何非零退出、超时、取消或 Shell 启动错误均通过 `Err(AgentError::StructuredTool(Box::new(result)))` 返回，确保：
    - `ToolResultMessage.is_error == true`；
    - 输出正文附加对应状态（`Command aborted` / `Command timed out after {secs}s` / `Command exited with code {code}`）；
    - `details` 保留 `exit_code`、`failure_kind`、`truncation` 与 `full_output_path`。

### 5.5 `PowerShellTool`（`tools/powershell.rs` + `tools/powershell_status.ps1`）

- **工具名 / Label**：`"powershell"`（仅 Windows 可执行，非 Windows 调用返回 `AgentError::Tool("PowerShell tool is only available on Windows")`）。
- **输入参数**：`command: String`、`description: Option<String>`、`timeout: Option<f64>`。
- **解释器探测顺序**（纯函数便于全平台单测）：
  1. `ONEZ_POWERSHELL_PATH` 环境变量覆盖
  2. `PATH` 上的 `pwsh.exe`（PowerShell 7，兼容 scoop/winget 安装）
  3. `%ProgramFiles%\PowerShell\7\pwsh.exe`
  4. 回退 `powershell.exe`（Windows PowerShell 5.1）
- **安全脚本落盘与 `-EncodedCommand` 包装**：
  - 创建独占临时目录 `onez-ps-<uuid>`，将用户脚本原样以 **UTF-8 BOM**（`0xEF 0xBB 0xBF`）写入 `script.ps1`（确保 PowerShell 5.1 按 UTF-8 解码，同时不破坏必须位于首行的 `using` / `param` 语句）。
  - 将包装命令编码为 UTF-16LE Base64，通过 `["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", <b64>]` 调用：
    - 关闭进度流噪声（`$ProgressPreference='SilentlyContinue'`）
    - 尽力切换控制台输出为 UTF-8（`[Console]::OutputEncoding=[System.Text.Encoding]::UTF8`）
    - 运行内嵌 `powershell_status.ps1` 通过 PowerShell AST 在脚本块末尾注入退出码捕获逻辑（处理 `$?`、`$LASTEXITCODE`、5.1 的 `NativeCommandError` 误判与 `$host.SetShouldExit($LASTEXITCODE)`）
    - 点源执行 `. '<staged_path>'`
  - 无论成功、失败、超时或取消，务必删除独占临时目录（使用 Drop/清理收尾）。
  - 复用 `bash.rs` 的 `build_shell_output` 与 `StructuredTool` 失败分类逻辑，以及 2 秒节流 `on_update`。

### 5.6 图片签名检测与内联缩放合并（`crates/onez-core/src/image.rs`）

将原依赖 `rpi_tools` 的两部分逻辑内聚到 `crates/onez-core/src/image.rs`：

1. **`pub fn detect_supported_image_mime_type(bytes: &[u8]) -> Option<&'static str>`**
   - JPEG：前缀 `FF D8 FF` 且第 4 字节非 `0xF7`（排除 JPEG-XT）。
   - PNG：8 字节 PNG 签名 + 首块为长度 13 的 `IHDR` + 扫描 `IDAT` 之前的块确认不存在 `acTL`（排除 APNG，且做防整数溢出与防零步长死循环校验）。
   - GIF：前缀 `GIF` 且长度 `>= 6`。
   - WebP：偏移 0 为 `RIFF` 且偏移 8 为 `WEBP`。
   - BMP：前缀 `BM` 且校验头尺寸与有效宽高。

2. **`pub fn prepare_inline_image(bytes: &[u8]) -> Result<ImageContent, String>`**
   - 用 `image::ImageReader` 解码并读取 EXIF orientation，执行 `img.apply_orientation(orientation)`。
   - 常量：`INLINE_IMAGE_MAX_SIDE = 2000`、`INLINE_IMAGE_MAX_BASE64_BYTES = 9 * 1024 * 1024 / 2`（4.5 MiB）。
   - 若原图已为受支持静态格式（PNG/JPEG/GIF/WebP）、无须旋转、宽高均 `<= 2000` 且 base64 长度 `< 4.5 MiB`，直接返回原字节。
   - 否则等比缩放到 `<= 2000`，按 PNG / 阶梯质量 JPEG（如 85 → 70 → 55）或进一步降采样直到满足 `INLINE_IMAGE_MAX_BASE64_BYTES`。

3. **`pub fn read_tool_image(bytes: &[u8], mime_type: &str) -> Result<ImageContent, String>`**
   - 保留 `OriginalImageProcessor` 的现有语义：文件 `<= MAX_IMAGE_FILE_BYTES` 且签名受支持时直接保留原图字节供界面高清预览（模型边界再由 `model_image_content` 压成 WebP）；否则降级调用 `prepare_inline_image`。
   - 删除 `OriginalImageProcessor` 与 `rpi_tools::ReadImageProcessor` 导入，`fallback_model_image` 直接调用本地 `prepare_inline_image`。

---

## 6. 全仓调用点替换清单

1. **`crates/onez-core/src/agent/tools.rs`**：
   - 删除 `use crate::agent::adapt_builtin_tool;` 与 `use rpi_tools::{...};`。
   - 使用 `Arc::new(crate::tools::WorkspaceEnv::new(workspace.to_path_buf()))` 创建 `read`、`write`、`edit`、`bash`、`powershell`。
   - `write` 与 `edit` 直接交由 `SnapshotTool::new(...)` 包装。
   - Windows 探测是否可用 Git Bash 时，直接复用 `crate::tools::env::git_bash_available()`，消除重复探测代码。
2. **`crates/onez-core/src/agent.rs`**：
   - 删除 `mod tool_adapter;` 与 `pub(crate) use tool_adapter::adapt_builtin_tool;`。
   - 删除文件 `crates/onez-core/src/agent/tool_adapter.rs`。
3. **`crates/onez-core/src/subagent.rs`**：
   - 替换 `rpi_tools` 导入为 `crate::tools::{create_bash_tool, create_powershell_tool, create_read_tool, ReadToolOptions, WorkspaceEnv}`，移除 `adapt_builtin_tool` 调用。
4. **`crates/onez-core/src/diff.rs`**：
   - 单测中 `rpi_tools::{create_write_tool, ExecutionToolContext, OsExecutionEnv}` 改为 `crate::tools::{create_write_tool, WorkspaceEnv}`。
5. **`crates/onez-core/src/image.rs`**：
   - 移除 `use rpi_tools::...` 及 `OriginalImageProcessor`，改为调用本模块 `detect_supported_image_mime_type` / `prepare_inline_image` / `read_tool_image`。
6. **`crates/onez-core/src/tools.rs`**：
   - 将原有 `FastshTool`、`TodoWriteTool`、`memory_*` 拆入 `tools/{fastsh,todo,memory}.rs`，`fastsh.rs` 中的 `truncate_tail` 直接引用 `super::truncate::*`。

---

## 7. 测试矩阵与验收门禁

### 7.1 新增核心单元测试（均使用临时目录，不触碰真实工作区或 `~/.1z/`）
1. **`tools/path.rs`**：`@` 前缀剥离、Unicode 空白归一化、`~` 展开、`file://` 解析与无效 URL 回退、`read` 路径的 AM/PM 窄空格 / NFD / 右单引号命中回退。
2. **`tools/mutation_queue.rs`**：同路径并发任务严格串行、不存在文件的祖先规范化键匹配、不同路径可并发、等待期间被 drop/cancel 后表项计数归零且无内存泄漏。
3. **`tools/truncate.rs`**：`\n` 行数计数（含/不含尾换行）、`truncate_head` 首行超限与行列双限、`truncate_tail` 末行部分 UTF-8 裁剪、`trim_to_last_utf8_bytes` 多字节字符边界安全性。
4. **`tools/output_decode.rs`**：跨 chunk 拆分的 3/4 字节 UTF-8 字符无 `U+FFFD`、GBK 与 UTF-8 混排逐行正确解码、超过 `PENDING_LIMIT` 的无换行超长行在边界处稳定判定。
5. **`tools/edit_diff.rs`**：
   - BOM 保留与 CRLF/LF 原样恢复；
   - 精确匹配与模糊匹配（智能引号、破折号、Unicode 空白、行尾空格）且未改区域原文保持原样；
   - 批量多编辑基于原始快照而非增量套用；
   - 空 `oldText`、未找到（含最近似行上下文提示）、多处命中（含全部行号提示）、区间重叠、无实际变更均原子报错且不改文件；
   - 超大文件触发 `MAX_DIFF_INPUT_BYTES` 跳过 diff 而不失败。
6. **`tools/read.rs`**：`offset`/`limit` 分页、越界报错、大文件（>64 KiB）分块预览与总行数统计、图片签名读取返回 `ImageContent`。
7. **`tools/write.rs` & `tools/edit.rs`**：自动建父目录、`edit` 的 `prepare_arguments` 折叠顶层 `oldText`/`newText` 及字符串化 `edits`、取消信号立即返回中止错误。
8. **`tools/bash.rs` & `tools/powershell.rs`**：
   - 正常输出、无输出返回 `"(no output)"`、ANSI 颜色码完整剥离、超限输出落盘并返回 `full_output_path`；
   - 非零退出返回 `StructuredTool` 且 `failure_kind == "command_failed"` 与准确 `exit_code`；
   - 超时返回 `failure_kind == "timeout"` 并实际清理派生子进程（如 `sleep` 子进程不残留）；
   - 取消信号返回 `failure_kind == "cancelled"`；
   - Windows 专项：拒绝 WSL `System32\bash.exe` 路径；PowerShell 解释器探测顺序单测；PowerShell 首行 `param(...)`、中文 UTF-8 输出、非零 `$LASTEXITCODE` 传播与临时目录自动清理。
9. **`image.rs`**：JPEG / JPEG-XT / 静态 PNG / APNG / GIF / WebP / BMP 签名识别单测，以及超大图片 `prepare_inline_image` 缩放约束测试。

### 7.2 静态隔离检查
```sh
# 1. rpi_tools 全仓清零
rg "rpi_tools|rpi-tools" crates/ Cargo.toml
# 期望：0 命中

# 2. rpi_agent 全仓清零
rg "rpi_agent|rpi-agent" crates/ Cargo.toml
# 期望：0 命中

# 3. 临时适配文件已删除
Test-Path crates/onez-core/src/agent/tool_adapter.rs
# 期望：False
```

### 7.3 自动化验证命令
```sh
cargo test --locked -p onez-core --lib tools::
cargo test --locked -p onez-core --lib image::
cargo test --locked -p onez-core --lib diff::
cargo test --locked -p onez-core --lib agent::
cargo test --locked -p onez-core --lib daemon::
cargo test --locked -p onez-desktop --test interaction
cargo test --locked --workspace --no-fail-fast
cargo clippy --locked --workspace --all-targets --no-deps
git diff --check
```
