# 1z 原生底层运行时设计与分阶段实施规范（Spec）

> 状态：Phase 1 与 Phase 2 已落地，Phase 3 实施规范已就绪
>
> 目标工作树：`E:\aigc\1z-native-runtime`（分支 `feat/native-runtime`）
>
> 分阶段规范：本文（总览 + Phase 1） · [`native-runtime-phase2-spec.md`](native-runtime-phase2-spec.md)（Phase 2） · [`native-runtime-phase3-spec.md`](native-runtime-phase3-spec.md)（Phase 3）

---

## 1. 总体目标与分阶段路线图

### 最终目标
将 `1z` 的底层运行时完全内聚到 `crates/onez-core` 中，形成清晰、无环的四层原生架构，最终彻底移除工作区对 `../deps/pi-rust` 的全部路径依赖：

```text
llm       (统一 LLM 类型、流式通道、SSE/重试与协议实现)
  ▲
  ├── provider  (服务商配置、凭证与 OAuth 刷新、执行绑定、模型目录与解析)
  ├── engine    (智能体状态机、消息与事件、工具接口、并发/串行轮次循环)
  └── tools     (内置文件/Shell 工具与执行环境 + 业务工具)
        ▲
      agent     (AgentService、会话轮次编排、上下文与工具装配)
        ▲
  daemon / session / compact / subagent / ask_user / mcp / diff / desktop / cli
```

### 三阶段演进计划

| 阶段 | 替换目标 | 新增原生模块 | 依赖变化 |
| --- | --- | --- | --- |
| **Phase 1（本期）** | `rpi-runtime` + `rpi-agent` | `crates/onez-core/src/provider.rs`（及 `provider/`）、`crates/onez-core/src/engine.rs`（及 `engine/`） | 彻底删除 `rpi-runtime`；`onez-desktop` 删除 `rpi-agent`；全仓业务、前端与测试全面切到 `crate::provider` / `crate::engine`；`rpi-tools` 通过单一私有适配文件 `agent/tool_adapter.rs` 接入 |
| **Phase 2** | `rpi-tools` | `crates/onez-core/src/tools/`（补齐 `read`、`write`、`edit`、`bash`、`powershell`、`os_env`、`edit_diff`、`truncate`、`file_mutation_queue`、`output_decode`） | 删除 `rpi-tools`、`agent/tool_adapter.rs` 与 `rpi-agent` |
| **Phase 3** | `rpi-ai` | `crates/onez-core/src/llm.rs`（及 `llm/`） | 删除 `rpi-ai` 与 `../deps/pi-rust` 全部引用 |

### 代码编写硬性约束
1. **代码只按最终形态书写**：新代码与代码注释只描述当前模块自身的职责与不变量，**禁止**出现历史改动说明、迁移备注、外部仓库对照注释、废弃字段占位或注释掉的旧代码。
2. **开发期不做向后兼容层**：不保留废弃别名、旧配置回退映射或兼容胶水；过时逻辑直接删干净。
3. **语言与目录规范**：文档、用户界面报错与代码注释使用简体中文；Rust 标识符保持英文；新增模块采用“入口文件 + 同名私有子目录”并在入口处统一导出公开接口。
4. **安全与锁规范**：凭证与包含秘密的请求头不得出现在 `Debug` 输出、公开模型描述符或诊断日志中；持锁期间不得 `.await` 网络或子任务。

---

## 2. Phase 1 基线、范围与依赖调整

### 2.1 分支基线说明
- `feat/native-runtime` 基于提交 `c4ae4cf` 创建。
- `crate::provider` 的数据结构与认证抽象按最终形态设计，原生支持 `Credential::ApiKey` / `Credential::Oauth`、`OAuthRefresher`、`openai-codex-responses` 协议、`ThinkingLevelMap` 与 `supported_thinking_levels`，后续合入主分支 OAuth 订阅登录功能时无需再改架构。

### 2.2 本期明确不做（Non-Goals）
- 不替换 `rpi-tools` 的内置文件/Shell 工具实现（留待 Phase 2）。
- 不替换 `rpi-ai` 的消息基础类型与 HTTP/SSE 协议实现（留待 Phase 3）。
- 不改动 `daemon` 的 `PROTOCOL_VERSION` 与 SQLite 表结构（`AgentMessage` 与 `CustomMessage` 保持稳定 JSON 形态）。

### 2.3 `Cargo.toml` 改动清单

1. **根目录 `Cargo.toml`**
   - 从 `[workspace.dependencies]` 删除 `rpi-runtime`。
   - 补充以下已锁定在 `Cargo.lock` 中的工作区依赖（不引入新外网下载）：
     ```toml
     futures = "0.3"
     thiserror = "1"
     ```
   - `rpi-ai` 保留路径依赖（Phase 3 删除）。

2. **`crates/onez-core/Cargo.toml`**
   - 删除 `rpi-runtime.workspace = true`。
   - **显式开启 `rpi-ai` 的 `providers` feature**（否则 `AnthropicProvider` / `OpenAiCompletionsProvider` / `OpenAiResponsesProvider` 不参与编译）：
     ```toml
     rpi-ai = { workspace = true, features = ["providers"] }
     ```
   - 新增：
     ```toml
     futures.workspace = true
     thiserror.workspace = true
     ```
   - `rpi-tools.workspace = true` 保留至 Phase 2；`rpi-agent.workspace = true` 仅限 `crates/onez-core/src/agent/tool_adapter.rs` 单个私有文件引用，Phase 2 随 `rpi-tools` 一并删除。

3. **`crates/onez-desktop/Cargo.toml`**
   - 从 `[dev-dependencies]` 删除 `rpi-agent.workspace = true`。
   - `crates/onez-desktop/examples/screenshots.rs` 改为从 `onez_core::types` 导入 `AgentMessage`。

4. **`Cargo.lock` 更新说明**
   - 调整完依赖边后，先执行一次 `cargo check --workspace` 刷新 `Cargo.lock` 中的依赖关系，再使用 `--locked` 运行全部验证命令。

---

## 3. 模块一设计：`crates/onez-core/src/provider.rs`

负责服务商与模型配置模型、环境变量模板展开、按服务商隔离的凭证解析、OAuth 并发刷新租约、HTTP 客户端与代理校验、以及模型目录构建与执行绑定。

### 3.1 文件结构

```text
crates/onez-core/src/
├── provider.rs              # 入口与公开导出
└── provider/
    ├── config.rs            # Credential / AuthStore / ModelsConfig / ProviderConfig / ModelDefinition
    ├── values.rs            # ValueSource 与 $VAR/${VAR} 模板解析
    ├── credentials.rs       # AuthState / CredentialSource / OAuthRefresher / 凭证优先级
    ├── binding.rs           # RequestAuth / OAuthLease / ExecutionBinding / 描述符脱敏
    └── resolve.rs           # HTTP 客户端构建、目录合并、模型匹配与 ConfiguredProvider
```

### 3.2 入口导出：`crates/onez-core/src/provider.rs`

```rust
//! Provider configuration, credential resolution, execution bindings and model selection.

mod binding;
pub mod config;
pub mod credentials;
mod resolve;
pub mod values;

pub use config::{
    model_compat_warnings, provider_is_anthropic_compatible, provider_is_openai_codex,
    provider_is_openai_completions, provider_is_openai_responses, provider_to_models, AuthStore,
    Credential, ModelDefinition, ModelsConfig, ProviderConfig, ANTHROPIC_DEFAULT_BASE_URL,
    OPENAI_CODEX_DEFAULT_BASE_URL, OPENAI_DEFAULT_BASE_URL,
};
pub use credentials::{
    has_header_auth, oauth_needs_refresh, AuthState, AuthStatus, CredentialSource, OAuthRefresher,
    RefreshedOAuth, ResolvedCredential, OAUTH_REFRESH_MARGIN_SECS,
};
pub use resolve::{
    ModelRequest, ProviderRegistry, ResolveError, ResolvedModel, RuntimeConfig, RuntimeSettings,
};
pub use values::ValueSource;
```

### 3.3 `provider/config.rs` 设计

#### 关键类型与序列化形态
所有持久化到 `~/.1z/config.json` 的配置结构直接以最终形态定义：

```rust
use std::collections::BTreeMap;

use indexmap::IndexMap;
use rpi_ai::model::{
    AnthropicMessagesCompat, OpenaiCompletionsCompat, OpenaiResponsesCompat,
    StreamingProtocolCompat,
};
use rpi_ai::{Api, InputModality, Model, ModelCost, ThinkingLevel, ThinkingLevelMap};
use serde::{Deserialize, Serialize};

pub const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENAI_CODEX_DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// Provider-scoped credential persisted in the app auth store.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    ApiKey {
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
    },
    Oauth {
        access: String,
        #[serde(default)]
        refresh: String,
        /// Unix epoch seconds; `0` means no known expiry.
        #[serde(default)]
        expires: i64,
    },
}

/// Stored credentials keyed by provider id.
pub type AuthStore = BTreeMap<String, Credential>;

/// Declared providers and their models, walked in declaration order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsConfig {
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub providers: IndexMap<String, ProviderConfig>,
}

/// One configured provider endpoint and its models.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    /// When true, send `api_key` as `Authorization: Bearer <key>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_header: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelDefinition>,
}

/// One model declaration under a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDefinition {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<serde_json::Value>,
}
```

#### 行为规则
1. **协议判定**：
   - `None | Some("") | Some("anthropic-messages")` → `Api::AnthropicMessages`（默认 `base_url`: `ANTHROPIC_DEFAULT_BASE_URL`）。
   - `Some("openai-completions")` → `Api::OpenaiCompletions`（默认 `base_url`: `OPENAI_DEFAULT_BASE_URL`）。
   - `Some("openai-responses")` → `Api::OpenaiResponses`（默认 `base_url`: `OPENAI_DEFAULT_BASE_URL`）。
   - `Some("openai-codex-responses")` → `Api::OpenaiCodexResponses`（默认 `base_url`: `OPENAI_CODEX_DEFAULT_BASE_URL`）。
   - 其它未知协议：`provider_to_models` 返回 `None`；解析时返回 `ResolveError::UnsupportedApi`。
2. **`provider_to_models(provider_id, cfg, values) -> Option<Vec<Model>>`**：
   - 单个模型 `base_url` 优先于服务商 `base_url`，再回退到协议默认端点。
   - `reasoning` 未显式设置时，按 `supported_thinking_levels` 是否包含非 `Off` 级别推导。
   - `input` 解析 `"text"` / `"image"`（忽略大小写），缺省或无合法项时回退为 `vec![InputModality::Text]`。
   - 请求头合并顺序：先展开 `def.headers`，再展开 `cfg.headers`（服务商头覆盖模型头）；使用 `values::resolve_headers` 展开模板。
   - `compat` 按协议解析到对应 `StreamingProtocolCompat` 变体；畸形 `compat` 忽略不阻断加载。
3. **`model_compat_warnings(config: &ModelsConfig) -> Vec<String>`**：
   - 检查未知字段（对照对应协议 `Compat::default()` 序列化后的键集合）与字段类型不匹配。
   - **脱敏约束**：类型错误只提取 serde 报错的 `, expected ...` 后缀，绝不把畸形原始值写入诊断信息。

### 3.4 `provider/values.rs` 设计

```rust
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Environment and clock access supplied by the host.
pub trait ValueSource: Send + Sync {
    fn env(&self, name: &str) -> Option<String>;

    fn now_unix_seconds(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(i64::MAX)
    }
}

impl ValueSource for BTreeMap<String, String> {
    fn env(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}
```

#### 行为规则
- `ResolutionValues<'a>`：冻结单次解析期间的环境变量读取缓存与 `now` 时间戳，避免同一次解析内多次查询产生前后不一致。
- `resolve_template(raw, overlay, values) -> Option<String>`：
  - 支持 `$$` → `$`、`$!` → `!` 转义；
  - 支持 `${NAME}`（`NAME` 匹配 `^[A-Za-z_][A-Za-z0-9_]*$`，不匹配时原样保留字面量；无闭合 `}` 时 `$` 视为字面量）；
  - 支持 `$NAME`（贪婪匹配最长 `[A-Za-z_][A-Za-z0-9_]*` 前缀）；
  - 查找顺序：`overlay` 优先于 `values.env(name)`；**任意被引用的变量缺失，则整个模板返回 `None`**（防止把未展开的 `"$API_KEY"` 当作真实密钥发出）。
- `resolve_headers(headers, overlay, values) -> BTreeMap<String, String>`：逐项调用 `resolve_template`，返回 `None` 的条目丢弃。

### 3.5 `provider/credentials.rs` 设计

```rust
use std::collections::BTreeMap;
use serde::Serialize;

use super::config::{provider_is_openai_codex, AuthStore, Credential, ProviderConfig};
use super::values::{resolve_template, ValueSource};

pub const OAUTH_REFRESH_MARGIN_SECS: i64 = 60;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum CredentialSource {
    Explicit,
    StoredApiKey,
    StoredOauth,
    ProviderConfig,
    Environment(String),
    Headers,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthStatus {
    Missing,
    Ready,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthState {
    pub status: AuthStatus,
    pub source: CredentialSource,
}

impl AuthState {
    pub fn is_ready(&self) -> bool {
        self.status == AuthStatus::Ready
    }
}

/// Renewed OAuth access token already persisted by the caller.
/// Intentionally does not implement `Debug` to avoid leaking secret material.
pub struct RefreshedOAuth {
    pub access: String,
    pub expires: i64,
}

/// Host-supplied renewal hook for stored OAuth credentials.
pub trait OAuthRefresher: Send + Sync {
    fn supports(&self, provider: &str) -> bool;
    fn refresh(&self, provider: &str) -> Result<RefreshedOAuth, String>;
}

/// Resolved credential value for one provider request.
/// Intentionally does not implement `Debug`.
pub struct ResolvedCredential {
    pub key: Option<String>,
    pub source: CredentialSource,
    pub bearer: bool,
}

pub fn oauth_needs_refresh(expires: i64, now: i64) -> bool {
    expires != 0 && expires <= now.saturating_add(OAUTH_REFRESH_MARGIN_SECS)
}
```

#### 严格解析优先级（`resolve_refreshable`）
`default_bearer = config.and_then(|c| c.auth_header).unwrap_or(false)`：
1. `store.get(provider)` 为 `Credential::ApiKey { key: Some(raw), env }` → 展开模板，非空即返回 `(StoredApiKey, default_bearer)`。
2. `store.get(provider)` 为 `Credential::Oauth { access, refresh, expires }` 且 `access` 非空：
   - 若 `expires == 0 || expires > now || (refreshable && !refresh.trim().is_empty())`，返回 `(StoredOauth, bearer = true)`。
3. `config.api_key` 展开模板非空 → 返回 `(ProviderConfig, default_bearer)`。
4. 环境变量回退（严格按服务商 ID 隔离，绝不跨服务商借用）：
   - `provider == "anthropic"`：优先 `ANTHROPIC_AUTH_TOKEN`（`bearer = true`），其次 `ANTHROPIC_API_KEY`（`default_bearer`）。
   - `provider == "openai"` 且 `!config.is_some_and(provider_is_openai_codex)`：`OPENAI_API_KEY`（`default_bearer`）。
   - 其它自定义服务商 ID 不读取全局环境变量。
5. 未命中返回 `key: None, source: Missing`。

#### `auth_state` 判定
- 若 `resolve_refreshable` 命中，状态为 `AuthStatus::Ready`。
- 否则若 `has_header_auth` 检测到非空的 `authorization` / `x-api-key` / `cf-aig-authorization` 头（大小写不敏感），返回 `source: Headers, status: Ready`。
- 否则若 `store.get(provider)` 存在已过期的 `Credential::Oauth`，返回 `source: Missing, status: Expired`；其余为 `Missing`。

### 3.6 `provider/binding.rs` 设计

保护凭证与私有端点不被泄露到公开 `Model` 快照，并在请求侧集中注入认证与串行刷新 OAuth。

#### 关键类型与方法
- `RequestAuth`：`None` | `ApiKey(String)` | `Headers(BTreeMap<String, String>)`。
  - `carries(&self, token: &str) -> bool`：判断当前绑定是否正在发送给定 token（用于决定是否挂接 `OAuthLease`）。
  - `renew(&mut self, token: &str)`：原地替换 `ApiKey` 或大小写不敏感的 `Authorization` Bearer 值。
- `OAuthLease`：持有 `refresher: Arc<dyn OAuthRefresher>` 与 `expires: tokio::sync::Mutex<i64>`。
- `ExecutionBinding`：
  - `provider_id: String`
  - `models: Vec<Model>`（完整私有模型定义，含展开后的请求头与原始 URL）
  - `descriptors: Vec<Model>`（脱敏后的公开描述符：清空 `headers`，剥离 `base_url` 中的 `username`、`password`、`query`、`fragment`）
  - `auth: std::sync::RwLock<RequestAuth>`
  - `oauth: Option<OAuthLease>`
  - 自定义 `Debug` 实现：输出 `auth: "[redacted]"`，绝不打印任何头或密钥。
  - `binds(&self, requested: &Model) -> bool`：要求 `provider`、`api` 相等且 `id.eq_ignore_ascii_case(&requested.id)`。
  - `renew_oauth(&self, options: &SimpleStreamOptions) -> Result<(), String>`：
    - 若无 `oauth` 或调用方显式传了 `options.api_key` 或显式传了 `Authorization` 头，直接返回 `Ok(())`。
    - 获取 `lease.expires.lock().await` 后再次检查 `oauth_needs_refresh(*expires, now)`（保证并发请求只刷新一次）。
    - 通过 `tokio::task::spawn_blocking` 调用 `refresher.refresh(&provider)`。
    - 校验返回的 `access` 非空且未立即过期，写锁更新 `self.auth.renew(&renewed.access)` 并更新 `*expires`。
  - `prepare(&self, requested: &Model, options: &SimpleStreamOptions) -> Option<(Model, SimpleStreamOptions)>`：
    - 按身份从 `self.models` 取出已绑定的 `Model`（防止调用方篡改 `base_url` 或 `headers` 将凭证重定向到其它地址）。
    - 当 `options.api_key.is_none()` 时注入 `RequestAuth`；合并 `RequestAuth::Headers` 时保留调用方显式附加头（按小写头名覆盖）。

### 3.7 `provider/resolve.rs` 设计

#### 公开类型

```rust
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("Invalid provider HTTP or proxy configuration")]
    HttpConfiguration,
    #[error("Unsupported protocol {api} for provider {provider:?}")]
    UnsupportedApi { provider: String, api: String },
    #[error("Unknown provider \"{0}\"")]
    UnknownProvider(String),
    #[error("No model matches \"{pattern}\". Available: {available}")]
    NoMatch { pattern: String, available: String },
    #[error("Model \"{pattern}\" is ambiguous across providers: {matches}")]
    AmbiguousModel { pattern: String, matches: String },
    #[error("No credentials configured for provider \"{provider}\"")]
    NoApiKey { provider: String },
}

#[derive(Clone, Default)]
pub struct RuntimeSettings {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub http_idle_timeout_ms: Option<i64>,
}

#[derive(Default)]
pub struct ModelRequest<'a> {
    pub provider: Option<&'a str>,
    pub api: Option<Api>,
    pub model: Option<&'a str>,
    pub thinking: Option<ThinkingLevel>,
}

#[derive(Default)]
pub struct ProviderRegistry {
    custom_providers: BTreeMap<(String, String), Arc<dyn Provider>>,
    oauth_refresher: Option<Arc<dyn OAuthRefresher>>,
}

impl ProviderRegistry {
    pub fn register(&mut self, provider: Arc<dyn Provider>, api: Api);
    pub fn set_oauth_refresher(&mut self, refresher: Arc<dyn OAuthRefresher>);
    pub fn refreshes_oauth(&self, provider_id: &str) -> bool;
}

#[derive(Clone, Default)]
pub struct RuntimeConfig {
    pub models: ModelsConfig,
    pub credentials: AuthStore,
    pub settings: RuntimeSettings,
}

#[derive(Clone)]
pub struct ResolvedModel {
    pub provider: Arc<dyn Provider>,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub compat_warnings: Vec<String>,
}
```

#### 核心解析逻辑
1. **无隐藏内置目录**：
   - `RuntimeConfig::catalog(&self, registry, values) -> (Vec<Model>, Vec<String>)` **仅遍历 `self.models.providers`**（按 `IndexMap` 声明顺序），调用 `provider_to_models` 构建目录，并对返回的 `Model` 全部经过 `binding::descriptor` 脱敏，同时返回 `model_compat_warnings(&self.models)`。
   - `crates/onez-core/src/config.rs` 中的 `is_removed_builtin` 及相关过滤分支直接删除。
2. **认证状态查询**：
   - `RuntimeConfig::auth_status(&self, provider, registry, values) -> AuthState`
   - `RuntimeConfig::auth_states(&self, registry, values) -> BTreeMap<String, AuthState>`：仅包含 `self.models.providers` 与 `self.credentials` 中的服务商 ID。
3. **模型匹配规则（`RuntimeConfig::resolve`）**：
   - 使用 `ResolutionValues::new(values)` 冻结环境与时间。
   - 若指定 `request.provider`：
     - 若服务商不在 `self.models.providers` 中，返回 `ResolveError::UnknownProvider`。
     - 仅在该服务商的模型集中查找。
   - 若指定 `request.api`：过滤匹配该 `Api` 的模型。
   - 若指定 `request.model`：
     - 若同时给了 `request.provider`：先精确大小写不敏感匹配 `id`，无结果返回 `NoMatch`。
     - 若未给 `request.provider`：若 `pattern` 含 `/`，按**最长已配置服务商前缀**拆分 `(provider, model_id)` 并优先匹配；若未命中再以完整 `pattern` 做全目录匹配（支持 OpenRouter 风格带 `/` 的模型 ID 如 `anthropic/claude-sonnet-4.5`）。跨多个服务商命中同一模型 ID 时：仅有一个已认证则选它，否则返回 `AmbiguousModel`。
   - 若未指定 `request.model`：
     - 优先匹配已认证的 `(settings.default_provider, settings.default_model)`；
     - 否则按 `IndexMap` 声明顺序选取第一个已认证的模型；
     - 若全部未认证则返回首个目录模型的 `NoApiKey`，若目录为空则返回 `NoMatch`。
4. **凭证校验与绑定**：
   - 对选中的模型所属服务商解析凭证：
     - 既无 resolved key，模型和服务商头也无 `has_header_auth`，则返回 `ResolveError::NoApiKey { provider }`。
     - 若 `resolved.bearer == true`，构造 `RequestAuth::Headers({"authorization": "Bearer <key>"})`；否则 `RequestAuth::ApiKey(key)`；若仅靠头认证则 `RequestAuth::None`（头已随 `Model.headers` 存在私有绑定中）。
     - 若命中 `StoredOauth` 且 `registry.refreshes_oauth(provider_id)` 且 `expires != 0 && !refresh.is_empty()`，挂接 `OAuthLease`。
5. **HTTP 客户端与代理构建（`build_http_client`）**：
   - 显式调用 `reqwest::Client::builder().no_proxy()` 禁用隐式系统代理探测。
   - 从 `values` 读取 `http_proxy` / `https_proxy` / `all_proxy` / `no_proxy`（兼容大小写）。
   - 使用 `rpi_ai::http::resolve_http_proxy_url_for_target` 预先校验 `http`/`https` 代理配置与各模型 `base_url`；失败统一返回 `ResolveError::HttpConfiguration`（绝不输出代理 URL）。
   - 安装 `reqwest::Proxy::custom(...)` 按每次请求 URL 动态路由代理。
   - 设置 `pool_idle_timeout`（默认 `rpi_ai::http::DEFAULT_HTTP_IDLE_TIMEOUT_MS` = 300s，值为 `<= 0` 时禁用）。
6. **底层 `Provider` 实例创建**：
   - 先查 `registry.custom_providers.get(&(provider_id, api.as_str()))`；
   - 否则按 `Api` 创建对应 `rpi_ai` Provider（全部使用 `*_without_env_api_key` 变体，确保不会偷偷读进程环境变量）：
     - `Api::AnthropicMessages` → `AnthropicProvider::with_models_without_env_api_key(None, http, descriptors)`
     - `Api::OpenaiCompletions` → `OpenAiCompletionsProvider::with_models_without_env_api_key(provider_id, None, http, descriptors)`
     - `Api::OpenaiResponses | Api::OpenaiCodexResponses` → `OpenAiResponsesProvider::with_models_without_env_api_key(provider_id, None, http, descriptors)`
   - 用 `ConfiguredProvider { id, inner, binding }` 包装；`stream_simple` 中依次执行：`binding.binds` → `binding.renew_oauth` → `binding.prepare` → `inner.stream_simple`。任一步失败均返回单条 `AssistantMessageEvent::Error` 终态流（不 panic）。
   - OAuth 刷新失败时的用户提示使用简体中文（例如：`"服务商 \"{id}\" 的 OAuth 登录已过期且刷新失败：{error}。请重新登录。"`）。

---

## 4. 模块二设计：`crates/onez-core/src/engine.rs`

提供协议无关的智能体执行引擎：消息与事件模型、工具抽象、Steering 队列、流式响应折叠、以及满足并发与成对不变量的轮次循环。

### 4.1 文件结构

```text
crates/onez-core/src/
├── engine.rs                # 入口与公开导出
└── engine/
    ├── error.rs             # AgentError
    ├── message.rs           # AgentMessage / AgentMessageRole / CustomMessage
    ├── types.rs             # ToolExecutionMode / QueueMode / AgentToolResult / Context / State
    ├── events.rs            # AgentEvent / AgentEmitter / BroadcastEmitter / CollectorEmitter
    ├── tool.rs              # AgentTool trait
    ├── hooks.rs             # ConvertToLlm / BeforeToolCall / AfterToolCall / AgentLoopConfig
    ├── queue.rs             # PendingMessageQueue
    ├── stream.rs            # AsyncStreamFn / async_stream_fn / open_stream
    ├── loop_runner.rs       # run_agent_loop / 流式响应处理 / 串行与并行工具执行
    └── agent.rs             # Agent / AgentBuilder / StatefulEmitter / ActiveRun
```

### 4.2 入口导出：`crates/onez-core/src/engine.rs`

```rust
//! Provider-agnostic agent execution engine: messages, lifecycle events, tool dispatch and turn loop.

pub mod agent;
pub mod error;
pub mod events;
pub mod hooks;
pub mod loop_runner;
pub mod message;
pub mod queue;
pub mod stream;
pub mod tool;
pub mod types;

pub use agent::{Agent, AgentBuilder};
pub use error::AgentError;
pub use events::{AgentEmitter, AgentEvent, BroadcastEmitter, CollectorEmitter};
pub use hooks::{
    default_convert_to_llm, default_convert_to_llm_fn, AfterToolCall, AgentLoopConfig,
    BeforeToolCall, ConvertToLlm, GetSteeringMessages,
};
pub use loop_runner::{run_agent_loop, LoopOutcome};
pub use message::{AgentMessage, AgentMessageRole, CustomMessage};
pub use queue::PendingMessageQueue;
pub use stream::{async_stream_fn, AsyncStreamFn};
pub use tool::AgentTool;
pub use types::{
    AfterToolCallContext, AfterToolCallResult, AgentContext, AgentState, AgentToolResult,
    BeforeToolCallContext, BeforeToolCallResult, QueueMode, TextContentOrImage, ToolExecutionMode,
    ToolResultPartial,
};
```

### 4.3 核心数据模型（最终形态）

#### `engine/error.rs`
```rust
use crate::engine::types::AgentToolResult;

/// Failures raised by the agent engine or tool execution.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AgentError {
    #[error("tool error: {0}")]
    Tool(String),
    #[error("structured tool error")]
    StructuredTool(Box<AgentToolResult>),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("operation aborted")]
    Abort,
    #[error("provider error: {0}")]
    Provider(String),
    #[error("queue error: {0}")]
    Queue(String),
    #[error("invalid state: {0}")]
    State(String),
}

impl AgentError {
    pub fn tool(message: impl Into<String>) -> Self {
        Self::Tool(message.into())
    }

    pub fn is_abort(&self) -> bool {
        matches!(self, Self::Abort)
    }
}
```

#### `engine/message.rs`
```rust
use rpi_ai::types::{AssistantMessage, Content, Message, ToolResultMessage, UserMessage};
use serde::{Deserialize, Serialize};

/// Transcript entry owned by the agent engine and persisted in session storage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentMessage {
    User(UserMessage),
    Assistant(Box<AssistantMessage>),
    ToolResult(Box<ToolResultMessage>),
    Custom(CustomMessage),
}

/// Application-defined transcript entry (such as session context or compaction checkpoints).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub role: String,
    pub content: Vec<Content>,
    pub data: serde_json::Value,
    pub timestamp: i64,
}
```
- 提供 `AgentMessage::role() -> AgentMessageRole`、`is_assistant()`、`as_assistant()`、`into_assistant()`，以及 `From<UserMessage>` / `From<AssistantMessage>` / `From<ToolResultMessage>` / `From<Message>`。
- 提供 `CustomMessage::new(role, content, data, timestamp)`。

#### `engine/types.rs`
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum TextContentOrImage {
    Text(TextContent),
    Image(ImageContent),
}

impl TextContentOrImage {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextContent {
            kind: rpi_ai::types::TextContentType,
            text: text.into(),
            text_signature: None,
        })
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    pub content: Vec<TextContentOrImage>,
    pub details: serde_json::Value,
    pub usage: Option<Usage>,
    pub terminate: bool,
}

pub type ToolResultPartial = AgentToolResult;
```
- `AgentToolResult` 提供 `text(...)`、`error_text(...)`、`into_content(self) -> Vec<Content>`。
- `BeforeToolCallResult { block: bool, reason: Option<String>, terminate: bool, args: Option<serde_json::Value> }`。
- `AfterToolCallResult { content: Option<Vec<TextContentOrImage>>, details: Option<serde_json::Value>, is_error: Option<bool>, usage: Option<Usage>, terminate: Option<bool> }`。
- `BeforeToolCallContext<'a>`、`AfterToolCallContext<'a>`、`AgentContext`、`AgentState`（`streaming_message: Option<Arc<AssistantMessage>>`）。

#### `engine/events.rs`
精简为最终形态（无 `message_id`、无多余的 `assistant_message_event` 或 `pending_messages` 占位字段）：

```rust
#[derive(Debug, Clone)]
pub enum AgentEvent {
    AgentStart,
    AgentEnd {
        messages: Vec<AgentMessage>,
    },
    RetryScheduled {
        attempt: u32,
        max_retries: u32,
        delay_ms: u64,
        error: String,
    },
    TurnStart,
    TurnEnd {
        message: AgentMessage,
        tool_results: Vec<ToolResultMessage>,
    },
    MessageStart {
        message: AgentMessage,
    },
    MessageUpdate {
        message: Arc<AssistantMessage>,
    },
    MessageEnd {
        message: AgentMessage,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        partial_result: Arc<AgentToolResult>,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: AgentToolResult,
        is_error: bool,
    },
}
```

- `AgentEmitter` trait：
  - `fn emit(&self, event: AgentEvent) -> BoxFuture<'static, ()>;`（循环按序 `await`）
  - `fn try_emit(&self, event: AgentEvent);`（供工具同步 `on_update` 回调使用，绝不阻塞、绝不 panic）
- `BroadcastEmitter`（包装 `tokio::sync::broadcast::Sender<AgentEvent>`）与 `CollectorEmitter`（包装 `Arc<Mutex<Vec<AgentEvent>>>` 供单测断言事件序列）。

#### `engine/tool.rs`
```rust
use std::sync::Arc;
use async_trait::async_trait;
use rpi_ai::types::Tool;
use tokio_util::sync::CancellationToken;

use super::error::AgentError;
use super::types::{AgentToolResult, ToolExecutionMode, ToolResultPartial};

#[async_trait]
pub trait AgentTool: Send + Sync {
    fn schema(&self) -> &Tool;
    fn label(&self) -> &str;

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        Ok(args)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError>;
}
```

#### `engine/stream.rs`
```rust
use std::sync::Arc;
use futures::future::BoxFuture;
use rpi_ai::event_stream::create_assistant_message_event_stream;
use rpi_ai::provider::SimpleStreamOptions;
use rpi_ai::types::{AssistantMessage, AssistantMessageEvent, Context, ErrorReason, StopReason};
use rpi_ai::{AssistantMessageEventStream, Model};

pub type AsyncStreamFn = Arc<
    dyn for<'a> Fn(
            &'a Model,
            &'a Context,
            &'a SimpleStreamOptions,
        ) -> BoxFuture<'a, AssistantMessageEventStream>
        + Send
        + Sync,
>;

pub fn async_stream_fn<F>(factory: F) -> AsyncStreamFn
where
    F: for<'a> Fn(
            &'a Model,
            &'a Context,
            &'a SimpleStreamOptions,
        ) -> BoxFuture<'a, AssistantMessageEventStream>
        + Send
        + Sync
        + 'static,
{
    Arc::new(factory)
}
```
- `pub(crate) async fn open_stream(stream_fn: &AsyncStreamFn, model: &Model, context: &Context, options: &SimpleStreamOptions) -> AssistantMessageEventStream`：
  - 使用 `tokio::select! { biased; ... }` 监听 `options.signal.cancelled()`；
  - 若打开流之前或打开期间已取消，立即停止等待并返回一个只含 `AssistantMessageEvent::Error { reason: ErrorReason::Aborted, error: AssistantMessage::terminal(..., StopReason::Aborted, "Operation aborted", crate::util::now_ms()) }` 的合成流；
  - 保持 factory 延迟构造（`async { stream_fn(model, context, options).await }`），预先取消时绝不调用外部 provider。

### 4.4 `engine/loop_runner.rs` 关键状态机与 9 条硬性不变量

实现者必须严格满足以下 9 条不变量，不得简化破坏其中任意一条：

1. **入口事件顺序**：
   - `run_agent_loop(prompts, context, config, emit, stream_fn)` 先追加 `prompts` 到 `context.messages` 与 `new_messages`，依次发出：`AgentStart` → `TurnStart` → 每条 prompt 的 `MessageStart` / `MessageEnd`。
2. **Steering 注入时机**：
   - 进入主循环前先排空一次 `steering`；每轮工具批次结束后再排空一次 `steering`。
   - 只要 `has_more_tool_calls || !pending_messages.is_empty()`，循环继续；第二轮及以后每轮先发 `TurnStart`，再把排空的 `pending_messages` 逐条发出 `MessageStart`/`MessageEnd` 并写入 `context.messages` 与 `new_messages`。
3. **流式折叠与零每 Delta 深拷贝**：
   - 每次调用模型前通过 `(config.convert_to_llm)(context.messages.clone()).await` 投影上下文，构建 `rpi_ai::types::Context`（`system_prompt` 空字符串传 `None`）和 `SimpleStreamOptions`（`ThinkingLevel::Off` → `reasoning = None`，其余 → `Some(level)`）。
   - 消费 `AssistantMessageEventStream`：
     - `Start { partial }`：追加初始助手消息占位到 `context.messages`，发出 `MessageStart`；
     - 所有 `*Start` / `*Delta` / `*End`（Text/Thinking/ToolCall）：**不修改 `context.messages`**，只发 `AgentEvent::MessageUpdate { message: Arc::clone(partial) }`；
     - `Done` / `Error` 或流提前结束：通过 `response.result().await` 取终态 `AssistantMessage`（缺失则返回 `AgentError::Provider`）；若已有占位则替换末尾，否则追加并先补发 `MessageStart`；最后发 `MessageEnd`。
   - 若终态消息 `stop_reason` 为 `Error` 或 `Aborted`：发出 `TurnEnd { message, tool_results: vec![] }` → `AgentEnd { messages: new_messages }` 并立即返回对应 `LoopOutcome`。
4. **重复/非法 ToolCall ID 防护**：
   - 提取本轮助手消息中的所有 `Content::ToolCall`（保持源序）。
   - 若批次中存在重复 `tool_call.id`，**整批拒绝且不执行任何工具**：按源序为每个调用发出 `ToolExecutionEnd(is_error=true)` 与错误 `ToolResult`（`MessageStart`/`MessageEnd`）。
   - 单个调用的 `id.trim().is_empty()` 或 `name.trim().is_empty()` 时，直接生成错误结果且不调用 `before_tool_call` 或工具 `execute`。
5. **Truncate-fail（`StopReason::Length`）**：
   - 当 `message.stop_reason == StopReason::Length` 且存在工具调用时，**一律不执行任何工具**；逐个发出 `ToolExecutionStart` → `ToolExecutionEnd(is_error=true)` → 错误 `ToolResult`（提示输出已达上限、参数可能截断，请重新发起完整调用）。
6. **串行与并行判定**：
   - 若 `config.tool_execution == ToolExecutionMode::Sequential` **或** 批次中任意已匹配工具的 `execution_mode() == ToolExecutionMode::Sequential`（如 `AskUserQuestionTool`），整批走串行执行；否则走并行执行。
7. **并行批次事件序与生命周期不变量**：
   - **准备阶段串行**：对每个 `tool_call` 按源序执行：`ToolExecutionStart` → 查找工具 → `tool.prepare_arguments` → `rpi_ai::validate_tool_arguments(tool.schema(), &prepared_call)` → `config.before_tool_call`（可替换 `args` 且不重复校验，或设 `block = true` + 可选 `terminate = true`）。
   - **不脱离任务树**：就绪的工具调用以 `FuturesUnordered<BoxFuture<'static, (usize, FinalizedToolCall)>>` 由当前循环拥有并驱动（严禁 `tokio::spawn` 分离，防止取消/drop 时遗留孤儿副作用）；在准备后续工具或等待事件投递时，使用 `tokio::select!` 持续轮询已运行的 `FuturesUnordered` 并将完成项暂存至 `VecDeque`。
   - **Panic 隔离**：工具 `execute` 包在 `AssertUnwindSafe(...).catch_unwind()` 内；发生 panic 时转换为 `is_error = true` 的 `"tool task panicked"` 结果，保证工具调用与结果严格成对。
   - **完成序 vs 源序**：`ToolExecutionEnd` 按**实际完成顺序**发出；待整批全部结算后，按索引（**助手消息源序**）依次发出每条 `ToolResult` 的 `MessageStart`/`MessageEnd` 并追加到 `context.messages` 与 `new_messages`。
8. **迟到更新抑制、`StructuredTool` 与 `terminate`**：
   - 每次调用 `tool.execute` 分配独立 `child_token = config.signal.child_token()` 与 `accepting_updates = Arc::new(AtomicBool::new(true))`（配合 `Drop` guard 在函数返回或 unwind 时立刻置 `false`）。`on_update` 闭包在 `!accepting_updates || child_token.is_cancelled()` 时直接返回，确保 `execute` 结束后绝不发出迟到的 `ToolExecutionUpdate`。
   - `Err(AgentError::StructuredTool(res))` 保留其 `content`、`details`、`usage`、`terminate`，并标记 `is_error = true`；普通 `Err(e)` 包装为文本错误 `AgentToolResult::error_text(e.to_string())`。
   - 若配置了 `after_tool_call`，对非 `before_tool_call` 拦截的结果按字段覆盖合并。
   - `should_terminate_tool_batch`：仅当 `!finalized.is_empty() && finalized.iter().all(|f| f.result.terminate)` 时将 `has_more_tool_calls = false`（确保 `subagent` 步数硬上限生效）。
9. **工具批次期间被取消的终态收尾**：
   - 在发出本轮 `TurnEnd` 并排空一次 `steering` 后，若 `config.signal.is_cancelled() && !tool_calls.is_empty()`：
     - **不篡改**已落盘的助手消息和工具结果，也不再请求模型；
     - 发出新的 `TurnStart`，先将刚排空的 `steering`（若有）依次发出 `MessageStart`/`MessageEnd` 并写入历史；
     - 构造并写入一条终态 `AssistantMessage::terminal(api, provider, model, StopReason::Aborted, "Operation aborted", now_ms())`，发出其 `MessageStart`/`MessageEnd` → `TurnEnd` → `AgentEnd` 并返回 `LoopOutcome::Aborted`。

### 4.5 `engine/agent.rs` 设计

`Agent` 是 `AgentBuilder` 构造的可 `Clone` 句柄（内部 `Arc<Inner>`）：

- **Builder API**：
  ```rust
  AgentBuilder::new()
      .model(model)
      .thinking_level(level)
      .system_prompt(prompt)
      .tools(tools)
      .messages(messages)
      .convert_to_llm(converter)
      .async_stream_fn(stream_fn)
      .before_tool_call(hook)
      .after_tool_call(hook)
      .queue_mode(mode)
      .tool_execution(mode)
      .session_id(id)
      .build() -> Result<Agent, AgentError>
  ```
  - 未提供 `async_stream_fn` 时 `build()` 返回 `Err(AgentError::State(...))`。
  - 未提供 `convert_to_llm` 时安装 `default_convert_to_llm_fn()`（仅保留 `User` / `Assistant` / `ToolResult`，过滤 `Custom`）。
- **状态归约顺序（`StatefulEmitter`）**：
  - 每条事件**先**持短锁更新 `MutableAgentState::reduce(&event)`，释放锁后**再**通过 `broadcast::Sender` 广播（通道容量 256）。
  - `reduce` 规则：
    - `MessageStart`：若为 `Assistant` 则设置 `streaming_message = Some(Arc::new(...))`；
    - `MessageUpdate`：替换 `streaming_message = Some(Arc::clone(message))`；
    - `MessageEnd`：清空 `streaming_message`，将消息 push 到 `state.messages`；
    - `ToolExecutionStart` / `ToolExecutionEnd`：维护 `pending_tool_calls` 集合；
    - `TurnEnd`：若助手消息带 `error_message`，记录到 `state.error_message`；
    - `AgentEnd`：清空 `streaming_message`。
- **并发与取消控制（`ActiveRun`）**：
  - `prompt_message(&self, message)` / `prompt_messages(&self, messages)`：检查 `active_run` 非空则拒绝并返回 `AgentError::State`；创建 `CancellationToken` + `Arc<Notify>`；结束时无论成功或失败均重置 `is_streaming` / `streaming_message` / `pending_tool_calls`、清空 `active_run` 并 `notify_waiters()`。
  - 公开方法：`subscribe()`、`state()`、`steer(message)`、`abort()`、`wait_for_idle()`、`prompt(text)`、`prompt_message(message)`、`prompt_messages(messages)`、`reset()`。

---

## 5. Phase 1 工具隔离边界：`crates/onez-core/src/agent/tool_adapter.rs`

由于 `rpi-tools` 的内置工具工厂（`create_read_tool`、`create_write_tool`、`create_edit_tool`、`create_bash_tool`、`create_powershell_tool`）在 Phase 2 替换前仍返回 `Arc<dyn rpi_agent::AgentTool>`，本期使用单个私有模块集中桥接，使仓库内其余所有代码零接触 `rpi_agent`。

### 完整实现形态

```rust
//! Adapter wrapping external built-in tool implementations into `crate::engine::AgentTool`.

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::Tool;
use tokio_util::sync::CancellationToken;

use crate::engine::{
    AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolExecutionMode,
    ToolResultPartial,
};

struct AdaptedTool {
    inner: Arc<dyn rpi_agent::AgentTool>,
}

pub(crate) fn adapt_builtin_tool(inner: Arc<dyn rpi_agent::AgentTool>) -> Arc<dyn AgentTool> {
    Arc::new(AdaptedTool { inner })
}

fn convert_result(result: rpi_agent::AgentToolResult) -> AgentToolResult {
    AgentToolResult {
        content: result
            .content
            .into_iter()
            .map(|item| match item {
                rpi_agent::types::TextContentOrImage::Text(text) => TextContentOrImage::Text(text),
                rpi_agent::types::TextContentOrImage::Image(image) => {
                    TextContentOrImage::Image(image)
                }
            })
            .collect(),
        details: result.details,
        usage: result.usage,
        terminate: result.terminate,
    }
}

fn convert_error(err: rpi_agent::AgentError) -> AgentError {
    match err {
        rpi_agent::AgentError::Tool(msg) => AgentError::Tool(msg),
        rpi_agent::AgentError::StructuredTool(res) => {
            AgentError::StructuredTool(Box::new(convert_result(*res)))
        }
        rpi_agent::AgentError::Validation(msg) => AgentError::Validation(msg),
        rpi_agent::AgentError::Abort => AgentError::Abort,
        rpi_agent::AgentError::Provider(msg) => AgentError::Provider(msg),
        rpi_agent::AgentError::Queue(msg) => AgentError::Queue(msg),
        rpi_agent::AgentError::State(msg) => AgentError::State(msg),
    }
}

#[async_trait]
impl AgentTool for AdaptedTool {
    fn schema(&self) -> &Tool {
        self.inner.schema()
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        match self.inner.execution_mode() {
            rpi_agent::ToolExecutionMode::Sequential => ToolExecutionMode::Sequential,
            rpi_agent::ToolExecutionMode::Parallel => ToolExecutionMode::Parallel,
        }
    }

    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        self.inner.prepare_arguments(args).map_err(convert_error)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let forwarded: Arc<dyn Fn(rpi_agent::ToolResultPartial) + Send + Sync> =
            Arc::new(move |partial| on_update(convert_result(partial)));
        self.inner
            .execute(tool_call_id, params, signal, forwarded)
            .await
            .map(convert_result)
            .map_err(convert_error)
    }
}
```

### 唯一调用点
1. `crates/onez-core/src/agent/tools.rs`：`create_read_tool`、`create_write_tool`、`create_edit_tool`、`create_bash_tool`、`create_powershell_tool` 均先经 `adapt_builtin_tool(...)` 包装后再传入 `SnapshotTool::new(...)` 或工具列表。
2. `crates/onez-core/src/subagent.rs`：子智能体构建 `read` / `bash` / `powershell` 工具时通过 `crate::agent::adapt_builtin_tool(...)` 包装。
3. `crates/onez-core/src/diff.rs` 单测中构建 `create_write_tool` 时同样经 `crate::agent::adapt_builtin_tool(...)` 包装。

---

## 6. Phase 1 全仓文件改造清单

### 6.1 新增文件
- `crates/onez-core/src/provider.rs`
- `crates/onez-core/src/provider/{config,values,credentials,binding,resolve}.rs`
- `crates/onez-core/src/engine.rs`
- `crates/onez-core/src/engine/{error,message,types,events,tool,hooks,queue,stream,loop_runner,agent}.rs`
- `crates/onez-core/src/agent/tool_adapter.rs`

### 6.2 修改文件（`crates/onez-core`）

| 文件 | 具体改动 |
| --- | --- |
| `Cargo.toml`、`crates/onez-core/Cargo.toml` | 按第 2.3 节移除 `rpi-runtime`，开启 `rpi-ai` 的 `providers` feature，加入 `futures` 与 `thiserror` |
| `src/lib.rs` | 声明 `pub mod engine;`、`pub mod provider;`；更新 `pub mod types` 改为导出 `crate::engine::{AgentEvent, AgentMessage, AgentToolResult, TextContentOrImage}`；更新顶层模块文档注释为最终形态 |
| `src/config.rs` | 所有 `rpi_runtime::*` 导入改为 `crate::provider::*`；删除 `is_removed_builtin` 及其过滤判断；`describe_resolve_error` 改为匹配 `crate::provider::ResolveError`；清理相关注释 |
| `src/agent.rs` | `rpi_agent::*` 改为 `crate::engine::*`；`RunBinding::from_resolved` 参数改为 `&crate::provider::ResolvedModel`；声明 `mod tool_adapter;` 并向 crate 内部导出 `pub(crate) use tool_adapter::adapt_builtin_tool;` |
| `src/agent/runner.rs` | `rpi_agent::*`（`AgentMessage`、`AgentBuilder`、`async_stream_fn`、`AgentError::Abort`）改为 `crate::engine::*` |
| `src/agent/queue.rs` | `AgentMessage` 改为 `crate::engine::AgentMessage`；更新注释 |
| `src/agent/tools.rs` | `AgentTool` 改为 `crate::engine::AgentTool`；5 个内置工具经 `adapt_builtin_tool` 包装 |
| `src/compact.rs` | `AgentMessage`、`CustomMessage`、`ConvertToLlm` 改为 `crate::engine::*` |
| `src/subagent.rs` | 所有 `rpi_agent::*` 改为 `crate::engine::*`；移除 `AgentToolResult` 构造中的 `added_tool_names` 字段；子工具经 `crate::agent::adapt_builtin_tool` 包装；简化 `AgentEvent::MessageEnd { message }` 模式匹配 |
| `src/ask_user.rs` | 所有 `rpi_agent::*`（含 `ToolExecutionMode::Sequential`）改为 `crate::engine::*` |
| `src/tools.rs` | 所有 `rpi_agent::*` 改为 `crate::engine::*` |
| `src/mcp.rs` | 所有 `rpi_agent::*` 改为 `crate::engine::*` |
| `src/diff.rs` | 所有 `rpi_agent::*` 改为 `crate::engine::*`；单测通过 `crate::agent::adapt_builtin_tool` 包装 `create_write_tool` |
| `src/session.rs`、`src/title.rs`、`src/todo.rs`、`src/trace.rs` | `AgentMessage` 改为 `crate::engine::AgentMessage` |
| `src/daemon/protocol.rs` | `AgentEvent`、`AgentMessage`、`AgentToolResult`、`TextContentOrImage` 改为 `crate::engine::*`；删除未使用的 `AssistantMessageEvent` 导入；`WireAgentEvent::into_agent` 直接构造精简版 `AgentEvent::MessageStart` / `MessageUpdate` / `MessageEnd`；同步更新本文件内对应单元测试 |
| `src/daemon/server/coordinator.rs` | `AgentEvent`、`AgentMessage` 改为 `crate::engine::*`；清理多余 `..` 模式匹配 |
| `src/agent/tests/subagent.rs` | `AgentTool`、`AgentError::StructuredTool` 改为 `crate::engine::*` |

### 6.3 修改文件（`crates/onez-desktop` 与文档）

| 文件 | 具体改动 |
| --- | --- |
| `crates/onez-desktop/Cargo.toml` | 删除 `[dev-dependencies]` 中的 `rpi-agent.workspace = true` |
| `crates/onez-desktop/examples/screenshots.rs` | `AgentMessage` 改为 `onez_core::types::AgentMessage` |
| `crates/onez-desktop/src/app/events.rs` | 清理 `AgentEvent::MessageStart/Update/End` 上不再需要的 `..` |
| `crates/onez-desktop/tests/interaction.rs` | 构造 `AgentEvent::MessageEnd` 时删除 `message_id: None` 字段 |
| `AGENTS.md`、`docs/development.md` | 在模块索引表中补充 `provider.rs`（模型目录、凭证与解析）与 `engine.rs`（智能体执行引擎） |

---

## 7. Phase 1 测试与验收标准

### 7.1 必须补充的单元测试

#### `crate::provider` 测试矩阵
1. **模板展开**：`$VAR`、`${VAR}`、`$$`、`$!`、非法 `${123}` 原样保留、引用缺失环境变量整体返回 `None`、`overlay` 优先于宿主环境变量。
2. **凭证优先级与隔离**：`StoredApiKey` > `StoredOauth` > `ProviderConfig.api_key` > `Headers` / 环境变量；自定义服务商绝不读取 `ANTHROPIC_API_KEY` / `OPENAI_API_KEY`；`openai-codex-responses` 绝不读取 `OPENAI_API_KEY`。
3. **OAuth 刷新与并发去重**：未过期不刷新；距过期 ≤ 60 秒触发刷新；两个并发 `renew_oauth` 只调用一次 `OAuthRefresher::refresh`；刷新返回空或已过期 token 报错；显式 `options.api_key` 绕过刷新。
4. **脱敏与绑定安全**：`descriptor()` 清空 `headers` 并剥离 URL 中的 `user:pass@`、`?query`、`#fragment`；`Debug` 输出不包含任何密钥；未绑定模型调用 `stream_simple` 返回终态错误流。
5. **代理与 Compat 校验**：非法代理（如 SOCKS）返回 `ResolveError::HttpConfiguration` 且错误文本不含代理 URL/密码；未知或类型错误的 `compat` 字段产出告警且不泄露原始值。
6. **模型解析**：带 `/` 的模型 ID（`openrouter/anthropic/claude-sonnet-4.5`）、大小写不敏感匹配、多服务商同名模型歧义报错、未传模型时遵循已保存默认 → `IndexMap` 首个已认证模型。

#### `crate::engine` 测试矩阵
1. **基础流式轮次**：验证事件序列严格为 `AgentStart` → `TurnStart` → prompt `MessageStart`/`MessageEnd` → assistant `MessageStart` → `MessageUpdate` → `MessageEnd` → `TurnEnd` → `AgentEnd`；验证 `Agent::state().messages` 与事件一致。
2. **无 `Start` 直接终态流**：提供者直接发 `Done` 或 `Error` 时，循环自动补发 `MessageStart` 再发 `MessageEnd`。
3. **并行工具事件序不变量**：2 个工具同时执行，后声明的先完成，断言 `ToolExecutionEnd` 按**完成序**发出，而 `ToolResult` 的 `MessageStart`/`MessageEnd` 严格按**源序**发出并落盘。
4. **单工具 `Sequential` 降级**：批次内只要有一个工具返回 `ToolExecutionMode::Sequential`，整批按顺序串行执行（前一个结束后下一个才开始）。
5. **Truncate-fail**：`StopReason::Length` 携带工具调用时，工具 `execute` 调用次数必须为 0，且每个调用都有配对的 `is_error = true` 结果。
6. **重复与空 ID 防护**：重复 `tool_call.id` 整批拒绝且 0 次执行；空 `id` 或空 `name` 直接报错且不触发 `before_tool_call`。
7. **钩子与 `terminate`**：`before_tool_call` 可改写 `args`；`block = true, terminate = false` 报错后继续下一轮；全批 `terminate = true` 时不再发起下一轮模型调用。
8. **`StructuredTool` 与 Panic 隔离**：`AgentError::StructuredTool` 保留 `details` 和 `usage` 且 `is_error = true`；工具 panic 后仍发出配对的 `ToolExecutionEnd` 与 `ToolResult`，循环不崩溃。
9. **迟到更新抑制**：工具返回后后台任务再调用 `on_update`，断言不产生任何 `ToolExecutionUpdate`。
10. **Steering 与取消**：工具执行期间调用 `agent.steer(...)`，下一轮请求前自动注入；工具执行期间调用 `agent.abort()`，已结算工具结果保留且末尾追加一条独立 `StopReason::Aborted` 助手消息；流打开前已取消时底层 `AsyncStreamFn` 不被调用。

### 7.2 静态隔离检查（全部必须通过）

```powershell
# 1. 仓库内彻底无 rpi_runtime 引用
rg "rpi_runtime" crates/
# 期望：0 命中

# 2. Cargo 清单彻底无 rpi-runtime，desktop 无 rpi-agent
rg "rpi-runtime" Cargo.toml crates/
rg "rpi-agent" crates/onez-desktop/Cargo.toml
# 期望：0 命中

# 3. rpi_agent 仅允许出现在唯一适配文件 crates/onez-core/src/agent/tool_adapter.rs
rg "rpi_agent" crates/
# 期望：仅命中 crates/onez-core/src/agent/tool_adapter.rs
```

### 7.3 自动化测试与质量门禁

```sh
cargo test --locked -p onez-core --lib provider::
cargo test --locked -p onez-core --lib engine::
cargo test --locked -p onez-core --lib daemon::
cargo test --locked -p onez-core --lib agent::
cargo test --locked -p onez-desktop --test interaction
cargo test --locked --workspace --no-fail-fast
cargo clippy --locked --workspace --all-targets --no-deps
git diff --check
```

---

## 8. 后续阶段实施规范（Phase 2 & Phase 3）

Phase 2 与 Phase 3 已拆分为独立、可直接实施的完整 Spec 文档：

- **Phase 2（替换 `rpi-tools` + 移除 `rpi-agent` 与 `agent/tool_adapter.rs`）**：详见 [`docs/native-runtime-phase2-spec.md`](native-runtime-phase2-spec.md)
- **Phase 3（替换 `rpi-ai` + 彻底移除 `../deps/pi-rust`）**：详见 [`docs/native-runtime-phase3-spec.md`](native-runtime-phase3-spec.md)

以下为两阶段的架构概要：

### 8.1 Phase 2：替换 `rpi-tools` → `crates/onez-core/src/tools/`

- **模块重组**：将现有 `crates/onez-core/src/tools.rs` 展开为 `tools.rs` + `tools/` 目录：
  - `tools/env.rs` + `tools/os_env.rs`：路径解析（`~`、绝对/相对、`file://`）、跨平台文件读写与行范围流式读取、Shell 探测（Windows 优先 Git Bash 并硬拒绝 `System32\bash.exe` WSL stub）、非交互环境变量（`GIT_TERMINAL_PROMPT=0` / `GCM_INTERACTIVE=Never` / `SSH_ASKPASS_REQUIRE=never`）、进程树强杀（Windows Job Object + `taskkill /F /T /PID`，POSIX 进程组 `kill -PG`）、超时/取消/退出后尾部 stdio 宽限期。
  - `tools/output_decode.rs`：UTF-8 优先 + Windows 控制台代码页（如 GBK）回退解码。
  - `tools/file_mutation_queue.rs`：按规范化文件路径串行化写/改操作，避免并行工具同时写坏同一文件。
  - `tools/truncate.rs`：头截断（`read`）与尾截断（Shell）的行/字节双上限裁剪与续读提示。
  - `tools/edit_diff.rs`：BOM 与 CRLF/LF 保留、Unicode 规范化与模糊匹配、批量编辑原子预检、diff 预览的时间/体积熔断保护。
  - `tools/{read,write,edit,bash,powershell}.rs`：5 个内置 `AgentTool` 原生实现（其中 `read` 直接复用 `crate::image` 处理图片，不再需要外部 `ReadImageProcessor` 桥接）。
  - `tools/{fastsh,todo,memory}.rs`：将现有 `tools.rs` 中的业务工具按职责拆入子模块。
- **收尾清理**：删除 `crates/onez-core/src/agent/tool_adapter.rs`，从根 `Cargo.toml` 和 `crates/onez-core/Cargo.toml` 删除 `rpi-tools` 与 `rpi-agent`。

### 8.2 Phase 3：替换 `rpi-ai` → `crates/onez-core/src/llm/`

- **模块划分**：
  - `llm/types.rs`、`llm/model.rs`、`llm/error.rs`：`Api`、`Model`、`ThinkingLevel`、`ThinkingLevelMap`、`Message`、`UserMessage`、`AssistantMessage`、`ToolResultMessage`、`Content`、`Tool`、`Schema`、`Usage`、`StopReason`、`AssistantMessageEvent`、`AiError`（保留 `stream idle timeout` 与 `interrupted sse body` 错误判定，确保 `agent/runner.rs` 自动续聊无缝衔接）。
  - `llm/schema.rs`：基于 `jsonschema` 的工具参数校验与 LLM 宽松类型强制（字符串数字/布尔转换、可选字段 `null` 归一化）及编译缓存。
  - `llm/stream.rs`：单生产者单消费者 `AssistantMessageEventStream` + `Producer` 与取消信号集成。
  - `llm/http.rs`：`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` 解析与校验、默认连接池空闲超时。
  - `llm/sse.rs` + `llm/retry.rs` + `llm/json_parse.rs`：跨包 UTF-8 重组与行缓冲 SSE 解码器、流空闲超时 watchdog、可取消指数退避重试（`retry-after` / `retry-after-ms` / `x-should-retry` / 408/409/429/5xx）、`64B / 40ms` delta 批刷新、流式半截 JSON 参数预览修复。
  - `llm/providers/{anthropic,openai_completions,openai_responses,faux}.rs`：
    - `anthropic`：`/v1/messages` 请求构型、`cache_control` 断点、`thinking`/`redacted_thinking` 及 `signature` 回放、beta 头、strict schema；
    - `openai_completions`：`/v1/chat/completions` 兼容各家中转站（`reasoning_content`、流式 `tool_calls` 增量与尾包 `usage`）；
    - `openai_responses`：`/v1/responses` 与 `openai-codex-responses`（Codex 专用头、`developer` 角色、`reasoning.effort` 映射与加密推理块）；
    - `faux`：确定性脚本化测试替身，支撑全仓单测与 `onez-desktop` 交互测试。
- **跨服务商回归验证**：Phase 3 除全量离线单测外，须使用真实账号/API Key 覆盖 4 条协议的流式输出、思考块回放、多工具并发、图片输入、断流重试与中途切换服务商续聊。
- **收尾清理**：彻底删除根 `Cargo.toml`、`onez-core/Cargo.toml`、`onez-desktop/Cargo.toml` 中的 `rpi-ai`，移除对 `../deps/pi-rust` 的全部路径依赖与文档说明。
