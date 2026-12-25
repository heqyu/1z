# 1z 原生底层运行时实施规范 — Phase 3：替换 `rpi-ai` 与彻底移除 `pi-rust`

> 状态：待实施（依赖 Phase 1 与 Phase 2 已完成）
>
> 目标工作树：`E:\aigc\1z-native-runtime`（分支 `feat/native-runtime`）
>
> 总览与 Phase 1 规范见 [`native-runtime-spec.md`](native-runtime-spec.md)，Phase 2 规范见 [`native-runtime-phase2-spec.md`](native-runtime-phase2-spec.md)。

---

## 1. 阶段目标与范围

### 1.1 目标
在 `crates/onez-core/src/llm.rs` 及私有子目录 `crates/onez-core/src/llm/` 中完整实现原生 LLM 协议层，涵盖：
- 统一消息与内容块类型（`Message`、`UserMessage`、`AssistantMessage`、`ToolResultMessage`、`Content`、`Usage`、`StopReason`、`ThinkingLevel`、`Model`、`Api`）
- 统一错误分类（`AiError`，保留 HTTP 状态与 SSE 断流可重试判定）
- 工具参数 JSON Schema 校验与宽松类型强制（`validate_tool_arguments`）及严格子集变换（`strict_tool_parameters`）
- 单生产者单消费者事件流（`AssistantMessageEventStream` + 取消联动）
- HTTP 代理规则与连接池空闲超时解析（`http.rs`）
- 跨分包 UTF-8 重组 SSE 解码器、空闲超时 watchdog、可取消指数退避重试、流式半截 JSON 参数预览修复、`64B / 40ms` delta 批刷新
- 4 条真实 HTTP 协议实现（`AnthropicMessages`、`OpenaiCompletions`、`OpenaiResponses`、`OpenaiCodexResponses`）与确定性脚本化测试替身（`FauxProvider`）

完成后彻底移除工作区对 `rpi-ai` 与 `../deps/pi-rust` 的最后一条依赖，实现 `1z` 运行时 100% 原生自包含。

### 1.2 代码编写硬性约束
1. **代码只按最终形态书写**：新代码与代码注释只描述当前模块自身的职责与不变量，**禁止**出现历史改动说明、迁移备注、外部仓库对照注释、废弃字段占位或注释掉的旧代码。
2. **开发期不做向后兼容层**：直接裁剪 `1z` 不使用的协议与概念（如 `Bedrock` / `GoogleVertex` / `GoogleGenerativeAi` / `Mistral` / `PiMessages`、远程语法约束工具 `ConstrainedSamplingConfig`、长轮询 `DeferredProvider` / `DeferredHandle`、`rpi-telemetry`、`frames` 帧日志、`ToolCall` 上无用的 `thought_signature`/`namespace`/`recorded` 字段）。
3. **存储与 IPC 线格式稳定**：SQLite 会话表与 daemon IPC 直接序列化 `UserMessage` / `AssistantMessage` / `ToolResultMessage` / `Content` / `ImageContent` / `Usage` / `StopReason` / `Api` / `ThinkingLevel`。核心字段的 JSON 名称与 `#[serde(...)]` 标签须与现有线格式保持一致，避免无故改动 `PROTOCOL_VERSION` 或清空本机历史会话。
4. **语言与目录规范**：用户可见错误文案、本文档与代码注释使用简体中文；Rust 标识符保持英文。
5. **安全与红线规范**：`SimpleStreamOptions` 的 `Debug` 实现必须脱敏 `api_key` 与敏感请求头（`authorization`、`x-api-key`、`proxy-authorization`、`cookie`、`set-cookie`、`x-goog-api-key`）；HTTP 传输错误调用 `reqwest::Error::without_url()`，不得将查询串、代理认证或请求头写入错误消息。

---

## 2. `Cargo.toml` 与仓库清理清单

以下新增 crate 均已锁定在当前工作区的 `Cargo.lock` 中，支持 `--offline` 编译验证。

### 2.1 根目录 `Cargo.toml`
- 从 `[workspace.dependencies]` 删除 `rpi-ai`，删除顶部关于 `pi-rust` 的注释。
- 为 `serde` 增加 `"rc"` feature（支持 `ImageContent.data: Arc<str>` 的序列化与反序列化）：
  ```toml
  serde = { version = "1", features = ["derive", "rc"] }
  ```
- 新增工作区依赖：
  ```toml
  bytes = "1"
  jsonschema = "0.18"
  ```
- 保留 `cpui` / `cpui-render` / `cpui-test` 本地路径依赖不变。

### 2.2 `crates/onez-core/Cargo.toml`
- 删除 `rpi-ai = { workspace = true, features = ["providers"] }`。
- 新增：
  ```toml
  bytes.workspace = true
  jsonschema.workspace = true
  ```
  （`memchr`、`reqwest`、`serde_json`、`base64`、`uuid`、`futures`、`thiserror`、`tokio`、`tokio-util`、`async-trait` 均已在 Phase 1/2 具备。）
- 更新 `[package] description` 移除 `on top of pi-rust` 字样。

### 2.3 `crates/onez-desktop/Cargo.toml`
- 从 `[dev-dependencies]` 删除 `rpi-ai.workspace = true`。
- 更新 `[package] description` 移除 `on top of pi-rust` 字样。

### 2.4 项目文档同步
- 更新根目录 `AGENTS.md` 与 `docs/development.md` 中关于 `../deps/pi-rust` 路径依赖的说明（仅保留 `../cpui`）。

### 2.5 `Cargo.lock` 刷新
移除 `rpi-ai` 后先运行一次 `cargo check --workspace` 刷新 `Cargo.lock`，确认其中不再包含任何 `rpi-*` 包记录，再使用 `--locked` 运行全部验证命令。

---

## 3. 目标模块结构

```text
crates/onez-core/src/
├── llm.rs                              # 入口与公开导出
└── llm/
    ├── types.rs                        # Api / ThinkingLevel / Schema / Tool / Content / Message / Usage / Events
    ├── model.rs                        # Model / Compat 配置 / prior_reasoning_is_replayed / clamp_thinking_level
    ├── error.rs                        # AiError 与 HTTP / SSE 重试分类器
    ├── redact.rs                       # 请求头与密钥脱敏（供 Debug 与日志使用）
    ├── event_stream.rs                 # AssistantMessageEventStream / Producer / 取消联动
    ├── provider.rs                     # Provider trait / SimpleStreamOptions / CacheRetention / set_http_header
    ├── http.rs                         # 代理规则（HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY）、User-Agent、空闲超时
    ├── json_parse.rs                   # JSON 容错修复、流式半截 JSON 预览解析、终态参数解析
    ├── schema.rs                       # validate_tool_arguments（JSON Schema 校验 + 宽松类型强制 + 编译缓存）
    ├── strict_schema.rs                # strict_tool_parameters（严格模式 JSON Schema 变换）
    ├── sse.rs                          # 跨分包 UTF-8 重组行缓冲 SSE 解码器 + 流空闲超时 watchdog
    ├── retry.rs                        # 可取消指数退避重试 + Retry-After / x-should-retry 延迟计算
    ├── request.rs                      # PreparedJsonRequest（可重放请求）与受限 HTTP 错误正文读取
    ├── cost.rs                         # 按 ModelCost 计算 UsageCost
    └── providers.rs                    # 共享推理级别映射、64B/40ms delta 批刷新常量与各协议导出
        └── providers/
            ├── anthropic.rs            # AnthropicProvider（/v1/messages）
            ├── anthropic/
            │   ├── build_params.rs     # 请求构型、cache_control 断点、thinking/adaptive、消息归一化与工具转换
            │   └── mapper.rs           # Anthropic SSE 事件到 AssistantMessageEvent 的状态机
            ├── openai_completions.rs   # OpenAiCompletionsProvider（/chat/completions）
            ├── openai_responses.rs     # OpenAiResponsesProvider（/responses 与 openai-codex-responses）
            └── faux.rs                 # FauxProvider / FauxScript / FauxStep / FauxBlock（公开，供核心与桌面测试）
```

### 3.1 `crates/onez-core/src/llm.rs` 与 `lib.rs` 导出
- `crates/onez-core/src/llm.rs` 公开子模块 `types`、`model`、`error`、`event_stream`、`provider`、`http`、`schema`、`providers`，并在顶层 re-export 常用符号：`AiError`、`Api`、`AssistantMessage`、`AssistantMessageEvent`、`AssistantMessageEventStream`、`CacheRetention`、`Content`、`Context`、`DoneReason`、`ErrorReason`、`InputModality`、`Message`、`Model`、`ModelCost`、`Provider`、`Schema`、`SimpleStreamOptions`、`StopReason`、`ThinkingBudgets`、`ThinkingLevel`、`ThinkingLevelMap`、`Tool`、`ToolCall`、`Usage`、`UserContent`、`UserMessage`、`validate_tool_arguments`。
- `crates/onez-core/src/lib.rs`：
  - 新增 `pub mod llm;`
  - `pub use llm::ThinkingLevel;`
  - `pub mod types` 改为从 `crate::llm::types` 导出原全部公共消息类型，保持 `onez-desktop`、`onez-cli`、`onez-daemon` 现有 `onez_core::types::*` 导入路径零破坏。

---

## 4. 核心契约与基础层设计

### 4.1 消息与基础类型（`llm/types.rs`）

#### 线格式关键不变量（必须严格匹配）
1. **带单元标记的内部标签内容块**：
   - `Content`：`#[serde(tag = "type")]`，四个变体：
     - `#[serde(rename = "text")] Text(TextContent)`
     - `#[serde(rename = "thinking")] Thinking(ThinkingContent)`
     - `#[serde(rename = "image")] Image(ImageContent)`
     - `#[serde(rename = "toolCall")] ToolCall(ToolCall)`
   - 每个内层结构体（`TextContent`、`ThinkingContent`、`ImageContent`、`ToolCall`）保留 `#[serde(default, rename = "type")] pub kind: <X>Type` 标记字段，确保既能单独序列化携带 `"type"`，也能在 `Content` 消费掉 `"type"` 后正确反序列化恢复。
   - `TextContent`：`kind`、`text: String`、`text_signature: Option<String>`（`camelCase`）。
   - `ThinkingContent`：`kind`、`thinking: String`、`thinking_signature: Option<String>`、`redacted: bool`（`skip_serializing_if = is_false`）。
   - `ImageContent`：`kind`、`data: Arc<str>`、`mime_type: String`（`camelCase`）。
   - `ToolCall`：`kind`、`id: String`、`name: String`、`arguments: serde_json::Value`（`camelCase`；删除未使用的 `thought_signature`/`namespace`/`recorded`，提供便捷构造 `ToolCall::new(id, name, arguments)`）。
2. **消息结构体**：
   - `UserMessage`：`role: UserRole`（`"user"`）、`content: UserContent`（`#[serde(untagged)] Text(String) | Blocks(Vec<Content>)`）、`timestamp: i64`。
   - `AssistantMessage`：`role: AssistantRole`（`"assistant"`）、`content: Vec<Content>`、`api: Api`、`provider: String`、`model: String`、`response_model: Option<String>`、`response_id: Option<String>`、`usage: Usage`、`stop_reason: StopReason`、`error_message: Option<String>`、`raw_stop_reason: Option<String>`、`end_turn: Option<bool>`、`timestamp: i64`（`camelCase`；省略空 `Option` 字段）。提供 `AssistantMessage::empty(api, provider, model, timestamp)`。
   - `ToolResultMessage`：`role: ToolResultRole`（`"toolResult"`）、`tool_call_id: String`、`tool_name: String`、`content: Vec<Content>`、`details: Option<serde_json::Value>`、`is_error: bool`、`timestamp: i64`（`camelCase`）。
   - `Message`：`#[serde(untagged)]` 或按 `"role"` 分发反序列化（`User` / `Assistant` / `ToolResult`）。
3. **工具与上下文**：
   - `Schema(pub serde_json::Value)`（`#[serde(transparent)]`）。
   - `Tool { pub name: String, pub description: String, pub parameters: Schema }`。
   - `Context { pub system_prompt: Option<String>, pub messages: Vec<Message>, pub tools: Vec<Tool> }`。
4. **枚举与推理级别**：
   - `StopReason`：`Pending` / `Stop` / `Length` / `ToolUse` / `Error` / `Aborted`（注意序列化值须与现有兼容：`StopReason::ToolUse` 在 serde 中的格式须核对 `session.rs` / `daemon` 单测：`#[serde(rename_all = "lowercase")]` 下为 `"tooluse"`，而 `as_str()` 返回 `"toolUse"`，与现有行为完全一致）。
   - `DoneReason`：`Stop` / `Length` / `ToolUse`；`ErrorReason`：`Error` / `Aborted`。
   - `Api`：`OpenaiCompletions`（`"openai-completions"`）、`OpenaiResponses`（`"openai-responses"`）、`OpenaiCodexResponses`（`"openai-codex-responses"`）、`AnthropicMessages`（`"anthropic-messages"`）、`Faux`（`"faux"`）、`Other(String)`。
   - `ThinkingLevel`：`Off` | `Minimal` | `Low` | `Medium` | `High` | `Xhigh` | `Max` | `Provider(ProviderThinkingLabel)`（内联 64 字节 UTF-8 `Copy` 类型，禁止空白或控制字符，`parse`/`as_str`/serde 按字符串往返）。
   - `ThinkingLevelMap = BTreeMap<ThinkingLevel, Option<String>>`、`ThinkingBudgets { minimal, low, medium, high: Option<u64> }`。
   - `Usage`：`input`、`output`、`cache_read`、`cache_write`、`total_tokens`（均为 `i64`，`camelCase`）、`cost: UsageCost { input, output, cache_read, cache_write, total: f64 }`；实现 `Usage::zero()` 与 `Usage::context_tokens()`（`total_tokens > 0` 取 `total_tokens`，否则求和）。
5. **流式事件（`AssistantMessageEvent`）**：
   - `Start { partial: Arc<AssistantMessage> }`
   - `TextStart / TextDelta / TextEnd`
   - `ThinkingStart / ThinkingDelta / ThinkingEnd`
   - `ToolCallStart / ToolCallDelta / ToolCallEnd`
   - `Done { reason: DoneReason, message: AssistantMessage }`
   - `Error { reason: ErrorReason, error: AssistantMessage }`

### 4.2 模型与协议兼容配置（`llm/model.rs`）

- `Model` 字段（`#[serde(rename_all = "camelCase")]`）：
  `id`、`name`、`api`、`provider`、`base_url`、`reasoning: bool`、`input: Vec<InputModality>`、`cost: ModelCost`、`context_window: u64`、`max_tokens: u64`、`headers: Option<BTreeMap<String, String>>`、`sampling_params: Option<BTreeMap<String, Value>>`、`compat: Option<StreamingProtocolCompat>`、`supported_thinking_levels: Option<Vec<ThinkingLevel>>`、`thinking_level_map: Option<ThinkingLevelMap>`。
- 提供 `Model::new(id, name, api, provider, base_url)`、`Model::clamp_thinking_level(&self, requested: ThinkingLevel) -> ThinkingLevel`（保留 `supported_thinking_levels` 存在时的就近/降级钳制规则）。
- `StreamingProtocolCompat`：`AnthropicMessages(AnthropicMessagesCompat)`、`OpenaiCompletions(OpenaiCompletionsCompat)`、`OpenaiResponses(OpenaiResponsesCompat)`、`Other(Value)`、`None`。
  - `AnthropicMessagesCompat`：`supports_eager_tool_input_streaming`（默认 `true`）、`supports_long_cache_retention`（默认 `true`）、`send_session_affinity_headers`（默认 `false`）、`supports_cache_control_on_tools`（默认 `true`）、`supports_temperature`（默认 `true`）、`force_adaptive_thinking`（默认 `false`）、`allow_empty_signature`（默认 `false`）、`supports_strict_tools`（默认 `false`）。
  - `OpenaiCompletionsCompat`：`supports_store`、`supports_developer_role`、`supports_reasoning_effort`、`supports_usage_in_streaming`、`supports_finish_reason`、`max_tokens_field`（`MaxTokensField::MaxCompletionTokens | MaxTokens`）、`requires_tool_result_name`、`requires_assistant_after_tool_result`、`requires_thinking_as_text`、`requires_reasoning_content`（兼容别名 `requiresReasoningContentOnAssistantMessages`）、`thinking_format`（`OpenaiThinkingFormat::Openai | Deepseek`）、`reasoning_counts_toward_max_tokens`、`supports_strict_mode`、`send_session_affinity_headers`、`supports_long_cache_retention`。
  - `OpenaiResponsesCompat`：`supports_developer_role`、`supports_long_cache_retention`、`supports_strict_mode`。
- **`pub fn prior_reasoning_is_replayed(model: &Model) -> bool`**：
  - `OpenaiCompletions`：仅当 `requires_thinking_as_text == Some(true)` 或 `requires_reasoning_content == Some(true)` 时返回 `true`。
  - `OpenaiResponses | OpenaiCodexResponses | AnthropicMessages`：返回 `true`。
  - 其他：返回 `false`。

### 4.3 错误分类与自动续聊联动（`llm/error.rs`）

`crates/onez-core/src/agent/runner.rs` 依赖以下精确错误分类与前缀来决定是否自动触发断流重试，必须保持严格契约：

- `AiError`：`Http { status: Option<u16>, message: String }`、`Sse { message: String }`、`Auth { message: String }`、`Abort { message: String }`、`Schema { message: String }`、`Provider { code: String, message: String }`、`Usage { message: String }`。
- `Display` 前缀契约：
  - `Http { status: Some(s), message }` → `"http error {s}: {message}"`
  - `Sse { message }` → `"sse error: {message}"`
- 静态辅助方法：
  - `AiError::sse_body_read_error(detail: String, interrupted: bool) -> Self`：
    - `interrupted == true` → `message = format!("interrupted sse body: {detail}")`（例如流中 EOF、reset、idle timeout）
    - `interrupted == false` → `message = format!("error reading sse body: {detail}")`
  - `AiError::sse_body_retryability(message: &str) -> Option<bool>`：识别 `"sse error: interrupted sse body: ..."` → `Some(true)`、`"sse error: error reading sse body: ..."` → `Some(false)`、其他 → `None`。
  - `AiError::http_status_retryability(message: &str) -> Option<bool>`：识别 `408 | 409 | 429 | >=500` 为 `true`。
  - `AiError::is_abort(&self) -> bool` 与 `AiError::is_retryable(&self) -> bool`。
- 流空闲超时消息必须包含 `"stream idle timeout"` 子串（供 `agent/runner.rs` 匹配）。

### 4.4 事件流、Provider Trait 与 HTTP 代理（`event_stream.rs` / `provider.rs` / `http.rs`）

1. **`event_stream.rs`**：
   - 基于有界 `tokio::sync::mpsc::channel(64)`（或单生产者队列）与终态结果槽（`Arc<Mutex<Option<AssistantMessage>>>` + `tokio::sync::Notify`）。
   - `create_assistant_message_event_stream()` 与 `create_assistant_message_event_stream_with_cancellation(&CancellationToken)`：
     - 当 `AssistantMessageEventStream` 被调用方提前 drop，自动取消与该 stream 绑定的子 `CancellationToken`，立即终止后台 HTTP 请求任务，防止后台泄露连接。
     - `next(&mut self) -> Option<AssistantMessageEvent>` 按序消费事件。
     - `result(&mut self) -> AssistantMessage` 排空剩余事件并返回终态 `AssistantMessage`（若生产者意外退出且未推送 `Done`/`Error`，合成带错误信息的 `StopReason::Error` 消息，绝不 panic）。
2. **`provider.rs`**：
   - `DEFAULT_LLM_API_TIMEOUT = Duration::from_secs(600)`、`DEFAULT_STREAM_IDLE_TIMEOUT = Duration::from_secs(300)`。
   - `CacheRetention`：`None` | `Short`（默认）| `Long`。
   - `SimpleStreamOptions`：保留 `api_key`、`timeout`、`stream_idle_timeout`、`max_retries`、`max_retry_delay`、`headers`、`metadata`、`cache_retention`、`session_id`、`signal`、`reasoning`、`max_tokens`、`temperature`、`thinking_budgets`；实现脱敏 `Debug`、`request_timeout()`、`stream_idle_timeout()`（`Some(Duration::ZERO)` 表示禁用）、`reasoning_level()`。
   - `set_http_header(headers: &mut BTreeMap<String, String>, name: &str, value: Option<&str>)`：按大小写不敏感覆盖或删除已有同名请求头。
   - `#[async_trait] pub trait Provider: Send + Sync { fn id(&self) -> &str; fn models(&self) -> &[Model]; async fn stream_simple(&self, model: &Model, ctx: &Context, opts: &SimpleStreamOptions) -> AssistantMessageEventStream; }`。
3. **`http.rs`**：
   - `DEFAULT_HTTP_IDLE_TIMEOUT_MS: i64 = 300_000`。
   - `user_agent() -> String`：返回 `format!("1z/{} ({}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH)`；`ensure_user_agent(headers)` 在未显式设置时注入。
   - `resolve_http_proxy_url_for_target(target_url: &str, env: Option<&HashMap<String, String>>) -> Result<Option<reqwest::Url>, String>`：
     - 支持 `NO_PROXY`（`*`、`host`、`host:port`、`.suffix`、`*suffix`，支持逗号/空白分隔）。
     - 按目标协议查 `https_proxy`/`HTTPS_PROXY` 或 `http_proxy`/`HTTP_PROXY`，再回退 `all_proxy`/`ALL_PROXY`。
     - 显式拒绝 `socks*://` 与 `pac+` 代理并返回清晰错误。

### 4.5 参数校验、严格 Schema 与流式 JSON 解析（`schema.rs` / `strict_schema.rs` / `json_parse.rs`）

1. **`schema.rs`（`validate_tool_arguments`）**：
   - 编译后的 `jsonschema::JSONSchema` 按规范序列化 schema 键缓存于进程内 `Mutex<HashMap<String, Arc<JSONSchema>>>`（设合理容量上限如 256 防止动态 MCP 工具无限增长）。
   - 执行顺序：**可选字段 `null` 清理** → **按 schema 宽松强制转换**（字符串数字 `"42"` / `"3.14"` → `Number`、`"true"`/`"false"`/`0`/`1` → `Bool`、基础类型转 `String`、递归对象属性与数组元素、兼容 `anyOf`/`oneOf` 分支）→ **`JSONSchema::validate` 校验**。
   - 校验失败返回 `AiError::Schema`，包含具体字段路径与原因，供模型自纠重试。
   - 提供 `wire_parameters(schema: &Value) -> Value`：规范化空 schema 为 `{ "type": "object", "properties": {} }`，去除各平台不接受的顶层 `$schema` 元字段。
2. **`strict_schema.rs`（`strict_tool_parameters`）**：
   - 递归将 JSON Schema 转为严格模式子集：为每个对象节点补齐 `additionalProperties: false`，将所有 `properties` 键纳入 `required`，并将原可选字段类型扩展为允许 `null`；若遇到严格模式不支持的关键字（`$ref`、`$defs`、`allOf`、`oneOf`、`patternProperties`、`not`、`if`/`then`/`else` 等）则返回 `None`，调用方自动降级为 `strict: false`，绝不发出会触发 HTTP 400 的半成品严格 Schema。
3. **`json_parse.rs`**：
   - `repair_json(raw: &str) -> String`：修复字符串字面量内未转义的控制字符与非法反斜杠转义。
   - `parse_streaming_json_preview(partial: &str) -> Value`：供流式工具参数增量预览；通过补全未闭合的字符串/数组/对象与去掉尾部悬空逗号或冒号，尽量解析出当前已到达的对象快照；无法恢复时返回 `{}`。
   - `parse_final_tool_arguments(raw: &str) -> Result<Value, String>`：在块结束时对完整缓冲执行权威解析（空串视为 `{}`，常规解析失败后再试一次 `repair_json`，非对象报错或显式标记），确保不会把半截损毁 JSON 静默当作空参数执行工具。

### 4.6 SSE 解码器、可重放请求与重试（`sse.rs` / `request.rs` / `retry.rs`）

1. **`sse.rs`（`SseEventStream`）**：
   - 直接消费 `reqwest::Response::bytes_stream()`，使用 `memchr::memchr2(b'\n', b'\r', ...)` 逐行切分，正确处理 `\r\n`、`\r`、`\n` 及跨 chunk 拆分的 UTF-8 字节序列；仅在流首剥离一次 UTF-8 BOM `\u{FEFF}`。
   - `:` 开头注释行作为心跳重置空闲计时器，不积累 `raw` 行（防止长连接内存泄漏）。
   - 多条 `data:` 行以 `\n` 拼接；空行或流结束触发事件刷新。
   - 每次拉取下一块字节时通过 `tokio::select!` 同时竞争 `signal.cancelled()` 与 `idle_timeout`：
     - 取消 → `AiError::Abort`
     - 空闲超时 → `AiError::sse_body_read_error("stream idle timeout after ...", true)`
     - 传输中途断开/读错 → 依据错误是否属于连接中断/超时/body 截断标记 `interrupted` 并调用 `without_url()`。
2. **`request.rs`（`PreparedJsonRequest`）**：
   - 预先序列化 JSON 正文为可 `try_clone()` 的 `reqwest::Request`，重试时零重复序列化。
   - 非 2xx 响应由 `read_http_error` 流式读取错误体，上限 `HTTP_ERROR_BODY_LIMIT = 16 KiB` 并受 `idle_timeout` 保护；解析响应头中的 `retry-after`、`retry-after-ms`、`x-should-retry` 一并带出给重试器（优于仅靠状态码，可准确尊重服务端限流等待时间）。
3. **`retry.rs`（`retry_provider_request`）**：
   - `max_retries = None | Some(0)` 只发 1 次请求。
   - 可重试判定：`x-should-retry: true/false` 优先；其次无状态码的网络传输错误、或 HTTP `408 / 409 / 429 / >=500`。
   - 等待延迟：`retry-after-ms` → 数值型 `retry-after` 秒（受 `max_retry_delay` 默认 60s 上限约束，超上限直接报 `AiError::Provider { code: "retry_after_exceeds_cap", .. }` 不死等）→ 指数退避 `min(500ms * 2^attempt, 8s)`。
   - 退避等待期间用 `tokio::select!` 监听 `CancellationToken`，取消立即返回 `AiError::Abort`。

---

## 5. 四个协议实现与 Faux 测试替身设计

### 5.1 公共策略（`llm/providers.rs`）
- **Delta 批刷新**：
  - `DELTA_FLUSH_BYTES = 64`、`DELTA_FLUSH_INTERVAL = Duration::from_millis(40)`。
  - 所有 3 个 HTTP 协议的流式状态机均按此策略批刷新 `TextDelta` 与 `ThinkingDelta`，并在块边界（`*End` / 通道切换 / `Done` / `Error`）强制冲刷，避免每次 1 字节增量都深拷贝 `AssistantMessage` 造成 \(O(N^2)\) 开销。
- **推理级别映射**：
  - `request_reasoning_level(model, requested)`：若模型声明了 `supported_thinking_levels` 或请求为 `ThinkingLevel::Provider(_)`，调用 `model.clamp_thinking_level(requested)`。
  - `openai_reasoning_effort(model, level) -> Option<&str>`：优先查 `model.thinking_level_map`（显式映射允许将 `Off` 映射为 `"none"` 或 `None`）；否则 `Off` 返回 `None`；若在 `supported_thinking_levels` 中直接透传 `as_str()`；默认映射 `Minimal→"minimal"`、`Low→"low"`、`Medium→"medium"`、`High/Xhigh/Max→"high"`。

### 5.2 Anthropic Messages（`llm/providers/anthropic/`）

- **端点**：`{base_url}/v1/messages`（若 `base_url` 已以 `/v1` 结尾则拼接 `/messages`，避免 `/v1/v1/messages`）。
- **请求头**：
  - 必填 `anthropic-version: 2023-06-01`、`content-type: application/json`。
  - 认证：优先使用合并后的自定义请求头（`x-api-key` 或 `authorization`），否则将解析到的 API key 写入 `x-api-key`；当 `allow_env_api_key == true` 时回退 `ANTHROPIC_API_KEY`。
  - Beta 头合并（去重逗号拼接）：
    - 存在工具且 `!compat.eager_tool_input_streaming()` 时附带 `fine-grained-tool-streaming-2025-05-14`。
    - 启用预算制思考（非 adaptive）时附带 `interleaved-thinking-2025-05-14`。
    - 若调用方或模型头已传入 `anthropic-beta`，合并而非覆盖。
  - `compat.send_session_affinity_headers == Some(true)` 且 `opts.session_id` 非空时透传会话亲和头。
- **请求正文（`build_params.rs`）**：
  - **Prompt Caching（`cache_control`）**：
    - `CacheRetention::None` 不附带；`Short` 附 `{ "type": "ephemeral" }`；`Long` 且 `compat.long_cache_retention()` 附 `{ "type": "ephemeral", "ttl": "1h" }`。
    - 断点位置：系统提示词末块、最后一个工具定义（当 `compat.cache_control_on_tools()` 时）、以及最后一条可缓存消息的最后一个文本/图片/工具结果块（最多不超过 Anthropic 4 断点限制）。
  - **思考配置与 `max_tokens`**：
    - 估算上下文 token 并将 `max_tokens` 钳制在 `context_window` 余量内（`MIN_ANSWER_TOKENS = 1024`）。
    - `model.reasoning == true` 且开启思考：
      - `compat.adaptive_thinking()` → `thinking: { type: "adaptive", display: "summarized" }` + `output_config: { effort }`。
      - 预算制思考 → 按 `opts.thinking_budgets` 或默认档位计算 `budget_tokens`（确保 `budget_tokens <= max_tokens - MIN_ANSWER_TOKENS`），发 `thinking: { type: "enabled", budget_tokens, display: "summarized" }`。
      - 开启思考时**禁止发送 `temperature`**（Anthropic 服务端会报 400）。
    - 显式 `ThinkingLevel::Off` 时按模型能力发 `thinking: { type: "disabled" }`。
  - **消息转换与历史归一化**：
    - 过滤 `StopReason::Error | StopReason::Aborted` 的无效助手轮次。
    - 跨模型/跨服务商切换续聊：同模型/有效签名的 `Thinking` 回放为 `{ type: "thinking", thinking, signature }`，脱敏块回放为 `{ type: "redacted_thinking", data }`；缺少合法签名（且 `!compat.empty_signature()`）或来自异构模型的 `Thinking` 降级为普通文本或丢弃，防止 400。
    - 连续 `ToolResult` 合并进同一条 `role: "user"` 消息，且严格对应前一条助手消息的 `tool_use` ID（归一化非法字符并截断至 64 字节，结果与调用保持一致映射）；孤立的未闭合 `tool_use` 补齐合成错误 `tool_result`。
    - `ToolResult` 内含图片且模型支持 `InputModality::Image` 时编码为 `Blocks([Text, Image])`；否则只保留文本。
  - **工具定义**：`name`、`description`、`input_schema`（经 `wire_parameters`）；开启 `compat.strict_tools()` 且 `strict_tool_parameters` 成功时附 `strict: true`。
- **SSE 映射（`mapper.rs`）**：
  - 处理 `message_start`（记录 `response_id`、`response_model`、`usage.input` / `cache_read` / `cache_write`）、`content_block_start`（按 `anthropic_index` 建槽位，支持乱序/交错块）、`content_block_delta`（`text_delta`、`thinking_delta`、`signature_delta`、`input_json_delta` 经 `parse_streaming_json_preview` 预览）、`content_block_stop`（工具块执行 `parse_final_tool_arguments` 并发 `ToolCallEnd`）、`message_delta`（更新 `output` tokens、`stop_reason`：`end_turn`/`stop_sequence`→`Stop`、`max_tokens`→`Length`、`tool_use`→`ToolUse`）、`message_stop`（兜底某些代理省略 `message_delta` 时将 `Pending` 置为 `Stop`）、以及 `error` SSE 事件（立即转 `Error` 终态）。
  - 流结束后计算 `UsageCost` 并推送 `Done` 或 `Error` 终态；收到 `message_start` 却未收到 `message_stop` 时报 `interrupted sse body`（允许上层自动续聊）。

### 5.3 OpenAI Chat Completions（`llm/providers/openai_completions.rs`）

- **构造器**（与 Phase 1 `provider/resolve.rs` 对齐）：
  - `with_models(id, api_key, http, models)`（`id == "openai"` 时允许回退 `OPENAI_API_KEY`）
  - `with_models_without_env_api_key(id, api_key, http, models)`
  - `with_models_without_auth(id, http, models)`（面向 Ollama 等本地免鉴权端点）
- **端点 URL 规范化**：
  - 若 `base_url` 已以 `/chat/completions` 结尾直接复用；
  - 若末段为版本号形态（如 `/v1`、`/v3`、`/v1beta`）则拼接 `/chat/completions`；
  - 否则拼接 `/v1/chat/completions`。
- **请求构型**：
  - 系统提示词：`model.reasoning && supports_developer_role` 用 `"developer"`，否则 `"system"`。
  - 历史消息：
    - 丢弃既无 `content` 又无 `tool_calls` 的空助手消息（兼容 DeepSeek 等严格中转站）。
    - `requires_thinking_as_text`：将历史 `Thinking` 作为文本块拼入助手 `content`。
    - `requires_reasoning_content`：将历史 `Thinking` 拼入助手消息顶层 `reasoning_content` 字段。
    - `ToolResult`：`role: "tool"`、`tool_call_id`、`content`（空文本有图填 `"(see attached image)"`，全空填 `"(no tool output)"`）；`requires_tool_result_name` 时附 `name`；若模型支持图片，将工具结果附带的图片打包为紧随其后的 `user` 消息（若 `requires_assistant_after_tool_result` 则在中间插入占位助手消息）。
  - `stream: true`；`supports_usage_in_streaming`（默认 `true`）时附 `stream_options: { include_usage: true }`。
  - `max_tokens` vs `max_completion_tokens`：由 `compat.max_tokens_field` 决定（默认 `max_tokens` 或推理模型默认策略），若 `reasoning_counts_toward_max_tokens == Some(true)` 且开启思考，在 `Model::max_tokens` 上叠加推理预算。
  - 思考参数：
    - `thinking_format == Some(Deepseek)`：发送 `thinking: { type: "enabled" | "disabled" }`。
    - `model.reasoning && supports_reasoning_effort`：按 `openai_reasoning_effort` 发送 `reasoning_effort`。
  - `tools`：`type: "function"` + `function: { name, description, parameters }`（支持 `supports_strict_mode` 时按 `strict_tool_parameters` 附加 `strict: true`）。
  - `supports_store == Some(true)` 时发送 `store: false`；最后合入 `model.sampling_params`。
- **SSE 流式解码**：
  - 遇到 `data: [DONE]` 正常结束并冲刷全部开放槽位与 `UsageCost`。
  - 支持流内错误帧 `{ "error": { "message": ... } }`。
  - 文本增量 `delta.content`、推理增量兼容 `delta.reasoning_content` / `delta.reasoning` / `delta.thinking`（兼容不同中转站字段名）。
  - `delta.tool_calls` 按 `index` 维护开放工具槽位，增量累积 `id`、`function.name`、`function.arguments`（流式经 `parse_streaming_json_preview`，结束时经 `parse_final_tool_arguments`）。
  - 解析尾包 `usage`（含 `prompt_tokens`、`completion_tokens`、`prompt_tokens_details.cached_tokens`、`total_tokens`）与 `finish_reason`（`stop`→`Stop`、`length`→`Length`、`tool_calls`/`function_call`→`ToolUse`、`content_filter`→`Error`）。

### 5.4 OpenAI Responses & Codex Responses（`llm/providers/openai_responses.rs`）

同时支撑 `Api::OpenaiResponses`（官方/兼容 `/v1/responses`）与 `Api::OpenaiCodexResponses`（ChatGPT 订阅 Codex 后端 `https://chatgpt.com/backend-api/codex`）：

- **构造器**（与 Phase 1 `provider/resolve.rs` 对齐）：
  - `with_models(id, api_key, http, models)`
  - `with_models_without_env_api_key(id, api_key, http, models)`
- **端点 URL 规范化**：
  - `Api::OpenaiCodexResponses` 或 `base_url` 以 `/v1` 结尾 → `{base}/responses`；否则 `{base}/v1/responses`。
- **Codex 专用请求头与正文差异**：
  - 当 `model.api == Api::OpenaiCodexResponses` 时：
    - 若未显式设置则补齐 `originator: codex_cli_rs` 与 `OpenAI-Beta: responses=experimental`。
    - 正文附带 `include: ["reasoning.encrypted_content"]`，确保无状态多轮下能回放加密推理项。
- **请求正文**：
  - 基础字段：`model`、`input`、`stream: true`、`store: false`。
  - 系统提示词写入 `instructions`。
  - `opts.cache_retention != CacheRetention::None` 且 `opts.session_id` 非空时写入 `prompt_cache_key: session_id`。
  - `max_output_tokens = max.max(16)`（OpenAI 拒绝 `< 16`）。
  - `model.reasoning` 且 `openai_reasoning_effort` 有值时写入 `reasoning: { effort }`。
  - **历史 `input` 项回放与去重**：
    - 跳过 `StopReason::Error | StopReason::Aborted` 的助手消息。
    - `Thinking`：同模型/同协议且 `thinking_signature` 为合法 `{ "type": "reasoning", ... }` JSON 对象时原样回放为 reasoning input item（保住 `fc_*` 关联与加密内容）；异构模型且非 redacted 时降级为普通 completed assistant message item 保留可读推理。
    - `Text`：回放为 `{ type: "message", role: "assistant", content: [{ type: "output_text", text, annotations: [] }], status: "completed", id, phase? }`；从 `text_signature` 解析 V1 JSON（`{ "v": 1, "id": "...", "phase": "commentary" | "final_answer" }`）或纯 ID，ID 超 64 字符时做稳定短哈希压缩。
    - `ToolCall` 与 `ToolResult`：建立规范调用索引，支持拆解 Responses 组合 ID `call_*|fc_*`（保留真实 `call_id` 与 `id: fc_*`），对重复历史记录去重，对未匹配的孤立 `ToolResult` 过滤，对未收到结果的挂起调用补齐合成 `function_call_output`。工具结果带图时输出 `input_text` + `input_image`。
  - `tools`：`type: "function"`，默认显式带 `strict: false`；仅当 `compat.supports_strict_mode == Some(true)` 且 `strict_tool_parameters` 成功时改写为 `strict: true` 与变换后的参数 Schema。
  - 合入 `model.sampling_params`。
- **SSE 事件状态机**：
  - 兼容部分网关省略 SSE `event:` 头（回退读 JSON `type` 字段）与断线重放（基于 `sequence_number` 去重，若检测到同序号不同负载自动关闭去重避免误丢）。
  - 兼容部分网关发 `[DONE]` 哨兵结束流。
  - 处理事件：
    - `response.created`（记录 `response_id`、`response_model`）
    - `response.output_item.added` / `response.content_part.added`（建槽位；记录 `reasoning` / `message` / `function_call`）
    - `response.output_text.delta`、`response.refusal.delta`（文本增量，按 `64B / 40ms` 批刷新）
    - `response.reasoning_summary_text.delta`、`response.reasoning_text.delta`、`response.reasoning_summary_part.done`（追加 `\n\n` 分段）
    - `response.function_call_arguments.delta` / `response.function_call_arguments.done`
    - `response.output_item.done`（保存 `reasoning` 完整 JSON 到 `thinking_signature`、保存 `message` 的 V1 `text_signature` 与 `phase`、合并 `call_id|item_id` 并发出最终 `ToolCallEnd`；当 `phase == "final_answer"` 且 `stop_reason == Pending` 时提前标为 `Stop`）
    - `response.completed` / `response.incomplete`（提取 `usage`、含 `input_tokens_details.cached_tokens`、映射状态为 `Stop`/`Length`/`ToolUse` 并计算费用）
    - `response.failed` / `error`（转 `Error` 终态并提取 `code` + `message`）

### 5.5 确定性测试替身（`llm/providers/faux.rs`）

供 `onez-core` 单测、集成测试以及 `onez-desktop/tests/interaction.rs` 使用，必须保持 `pub` 可见并保留全套常用测试 API：
- `FauxBlock`：`Text(String)` / `Thinking(String)` / `ToolCall { name, arguments, id }`，便捷方法 `FauxBlock::text` / `thinking` / `tool_call`。
- `FauxContent`（支持 `&str`、`String`、`FauxBlock`、`Vec<FauxBlock>` 的 `From` 转换）。
- `faux_text`、`faux_thinking`、`faux_tool_call`、`faux_assistant_message(content, stop_reason)`。
- `FauxStep`：`Text(String)`、`Message(AssistantMessage)`、`Factory(Arc<dyn Fn(&Context) -> AssistantMessage + Send + Sync>)`、`Error(String)`，以及便捷构造 `FauxStep::text` / `message` / `factory` / `error`。
- `FauxScript`：线程安全脚本队列，支持 `new()`、`with_responses(Vec<FauxStep>)`、`set_responses(...)`、`push(...)`、`calls()`（记录收到过的 `Context` 供断言）、`set_delay(...)` / `tokens_per_second(...)`（模拟流式分块与中断测试）。
- `FauxProvider`：实现 `Provider`，`new(script)`、`with_model(model, script)`，将每步响应分块推送 `Start` → `*Start` / `*Delta` / `*End` → `Done` / `Error`，并全程响应 `opts.signal` 取消信号。

---

## 6. 全仓导入迁移清单

Phase 3 替换所有剩余 `rpi_ai` 引用（共约 30 个文件，绝大多数为纯路径替换 `rpi_ai::` → `crate::llm::` 或 `onez_core::llm::`）：

1. **`crates/onez-core/src/lib.rs`**：新增 `pub mod llm;`，`ThinkingLevel` 与 `pub mod types` 改指 `crate::llm`。
2. **`crates/onez-core/src/provider/`**（`config.rs`、`binding.rs`、`resolve.rs`）：切换为 `crate::llm::*`，移除 `AnthropicProvider` / `OpenAiCompletionsProvider` / `OpenAiResponsesProvider` 与 `http::resolve_http_proxy_url_for_target` 的 `rpi_ai` 导入。
3. **`crates/onez-core/src/engine/`**（`agent.rs`、`events.rs`、`hooks.rs`、`loop_runner.rs`、`queue.rs`、`stream.rs`、`types.rs`、`tests.rs`）：切换为 `crate::llm::*`。
4. **`crates/onez-core/src/` 业务模块**：`agent.rs`、`agent/{queue,runner}.rs`、`agent/tests/{queue,subagent}.rs`、`ask_user.rs`、`compact.rs`、`config.rs`、`daemon/{mod,client,protocol}.rs`、`daemon/server/coordinator.rs`、`diff.rs`、`image.rs`、`mcp.rs`、`request_trace.rs`、`session.rs`、`subagent.rs`、`title.rs`、`todo.rs`、`tools/`、`trace.rs`。
5. **精简结构体字面量**：全仓清理 `Tool { ..., constrained_sampling: None }` 中的 `constrained_sampling` 字段，以及 `ToolCall { ..., thought_signature: None, namespace: None, recorded: None }` 中的 3 个无用字段（覆盖 `onez-core` 单测、`onez-desktop/examples/screenshots.rs` 与 `onez-desktop/tests/interaction.rs`）。
6. **`crates/onez-core/tests/provider_resolution.rs`**、`crates/onez-desktop/examples/screenshots.rs`、`crates/onez-desktop/tests/interaction.rs`、`crates/onez-desktop/tests/render.rs`：全部切换为 `onez_core::types::*` 与 `onez_core::llm::providers::faux::*`。

---

## 7. 测试矩阵与验收门禁

### 7.1 离线单元与本地 Mock HTTP 服务器测试（无外网依赖）
使用 `tokio::net::TcpListener` 起本地一次性 mock HTTP/SSE 服务，验证全链路真实网络栈：

1. **`llm/types.rs` & `llm/model.rs`**：
   - `Content` / `UserMessage` / `AssistantMessage` / `ToolResultMessage` JSON 序列化往返，确保既有历史会话 JSON 可无损反序列化。
   - `ThinkingLevel` 标准档位与 `Provider(...)` 标签解析、拒绝空白/控制符/超 64B、`clamp_thinking_level` 与 `prior_reasoning_is_replayed`。
2. **`llm/schema.rs` & `llm/strict_schema.rs`**：
   - 可选 `null` 清理、字符串数字/布尔强制转换、嵌套对象/数组/`anyOf` 校验、非法参数返回带字段路径的 `AiError::Schema`。
   - `strict_tool_parameters` 为对象补 `additionalProperties: false` 与全量 `required`，遇到 `$ref`/`oneOf` 时安全返回 `None`。
3. **`llm/json_parse.rs`**：
   - 控制符与非法反斜杠修复；半截流式 JSON 预览闭合；终态损毁 JSON 拒绝静默吞错。
4. **`llm/http.rs` & `llm/redact.rs`**：
   - `NO_PROXY` 通配/后缀/端口匹配、SOCKS/PAC 代理拒绝、`SimpleStreamOptions` 的 `Debug` 绝不打印 `api_key` 或 `authorization` 原文。
5. **`llm/sse.rs` & `llm/retry.rs`**：
   - 跨包拆分 UTF-8、BOM 剥离、`\r\n`/`\r`/`\n` 行尾、注释心跳保活不累积内存、空闲超时产生 `sse_body_retryability == Some(true)` 且含 `"stream idle timeout"`。
   - 429/500/网络错重试成功、`retry-after` / `retry-after-ms` / `x-should-retry` 生效、超 `max_retry_delay` 立即失败、退避中取消立刻返回 `Abort`。
6. **`llm/providers/anthropic`（本地 mock SSE）**：
   - 验证请求头（`anthropic-version`、`x-api-key`、`anthropic-beta`）、`cache_control` 断点（`None`/`Short`/`Long`）、预算制思考与 adaptive 思考互斥且思考开启时不带 `temperature`。
   - 交错 `thinking` + `text` + 多 `tool_use` 流式事件、`signature_delta` 拼装与下一轮回放、缺少 `message_stop` 报可重试中断错、代理省略 `message_delta` 时正常收尾。
7. **`llm/providers/openai_completions`（本地 mock SSE）**：
   - URL 版本段拼接（`/v1`、`/api/coding/v3`、已含 `/chat/completions`）；
   - `developer` vs `system` 角色、`Deepseek` `thinking` 字段、`reasoning_content` 流式接收与回放、多工具增量拼装、工具结果附图片转 `user` 消息、尾包 `usage` 与 `[DONE]` 正常收束。
8. **`llm/providers/openai_responses`（本地 mock SSE）**：
   - 标准 `/v1/responses` 与 `OpenaiCodexResponses`（`originator`、`OpenAI-Beta`、`include: ["reasoning.encrypted_content"]`、`/responses` 路径）；
   - `reasoning` 项签名回放、异构模型思考降级、`message` V1 `text_signature` + `phase: "final_answer"`、`call_id|fc_*` 拆合、重复 `sequence_number` 去重、缺失 `event:` 头回退 JSON `type`、`response.failed` 错误提取。
9. **提前 Drop 流取消验证**：
   - 消费端中途 drop `AssistantMessageEventStream` 后，后台 HTTP 请求立即收到取消信号并退出，不泄漏任务或连接。

### 7.2 真实多服务商手工回归检查表（Phase 3 合并前必跑）
离线测试全绿后，须使用真实可用凭证对已接入协议各跑一轮端到端交互（桌面或 CLI）：

| 检查项 | Anthropic Messages | OpenAI Completions | OpenAI Responses | OpenAI Codex Responses |
| --- | --- | --- | --- | --- |
| 基础流式输出 + 首字延迟正常 | [ ] | [ ] | [ ] | [ ] |
| 思考开启/关闭切换 + 多轮思考回放不报 400 | [ ] | [ ] | [ ] | [ ] |
| 单工具与多工具调用 + 报错后模型自纠 | [ ] | [ ] | [ ] | [ ] |
| 图片附件输入 + `read` 读取图片 | [ ] | [ ] | [ ] | [ ] |
| 生成中途点停止（Abort）无僵尸请求，随后可续聊 | [ ] | [ ] | [ ] | [ ] |
| 同一会话中途切换另一服务商/协议续聊不报 400 | [ ] | [ ] | [ ] | [ ] |

### 7.3 静态隔离检查
```sh
# 1. 全仓彻底不存在 rpi_ai / rpi-ai / rpi-* / pi-rust 引用
rg "rpi_ai|rpi-ai|rpi_agent|rpi-agent|rpi_tools|rpi-tools|rpi_runtime|rpi-runtime|pi-rust" crates/ Cargo.toml Cargo.lock
# 期望：0 命中
```

### 7.4 自动化验证命令
```sh
cargo test --locked -p onez-core --lib llm::
cargo test --locked -p onez-core --lib provider::
cargo test --locked -p onez-core --lib engine::
cargo test --locked -p onez-core --lib tools::
cargo test --locked -p onez-core --lib daemon::
cargo test --locked -p onez-core --lib agent::
cargo test --locked -p onez-desktop --test interaction
cargo test --locked --workspace --no-fail-fast
cargo clippy --locked --workspace --all-targets --no-deps
git diff --check
```
