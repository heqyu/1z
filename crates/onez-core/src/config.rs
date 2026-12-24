//! App configuration, provider/model catalog and resolution through `rpi-runtime`.

use std::collections::BTreeMap;
use std::path::Path;

use rpi_ai::ThinkingLevel;
use rpi_ai::ThinkingLevelMap;
use rpi_runtime::config::{AuthStore, ModelDefinition, ModelsConfig, ProviderConfig};
use rpi_runtime::provider::ResolvedModel;
use rpi_runtime::{ModelRequest, ProviderRegistry, RuntimeConfig, RuntimeSettings, ValueSource};
use serde::{Deserialize, Serialize};

use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::util::{new_id, os_user_name};

/// Appearance preference stored in the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AppearancePref {
    #[default]
    System,
    Light,
    Dark,
}

/// All settings persisted in `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub user_name: String,
    pub appearance: AppearancePref,
    /// Interface (chrome) font family name or font file path; empty uses the system UI font.
    pub ui_font: String,
    /// Conversation font (user messages and Markdown replies) family name or font file path;
    /// empty uses the built-in Markdown preview stack.
    pub chat_font: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Thinking level chosen per model (`provider/model` → level string, e.g. `off`, `high`,
    /// or a provider-native label from the model config). Each model only offers the levels
    /// declared in its own definition; this map stores the user's pick for that model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_by_model: BTreeMap<String, String>,
    /// Effective context-window budget per model (`provider/model` → tokens). The model's
    /// configured context window is the hard upper bound; an entry below it caps the budget used
    /// for context progress and request trimming. Missing entries use the model's full window.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_window_by_model: BTreeMap<String, u64>,
    /// Recently invoked `/skill` names, most recent first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_skills: Vec<String>,
    pub models: ModelsConfig,
    pub credentials: AuthStore,
    pub workspaces: Vec<String>,
    /// Badge color index (`0..BADGE_COLORS`) per workspace, keyed by the lowercased path. The
    /// first [`workspace_badge::BADGE_COLORS`] configured workspaces get distinct colors so
    /// same-letter projects stay visually distinguishable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspace_colors: BTreeMap<String, u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_session: Option<String>,
    /// Width of the left sidebar in logical pixels chosen by dragging its divider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<u32>,
    /// Width of the right inspector panel in logical pixels chosen by dragging its divider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inspector_width: Option<u32>,
    /// Inner window size (logical pixels) remembered when the window was last closed normally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_height: Option<u32>,
    /// Command template for opening a file or workspace directory (`{path}`, `{file}`, `{dir}`
    /// placeholders, plus `{line}` / `{column}` / `{end_line}` / `{goto}` for opening a file at a
    /// position). Empty opens with the system default program.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub editor_command: String,
    /// Command template for opening a generated diff (`{old}`, `{new}`, `{diff}` placeholders).
    /// Empty opens the `.diff` file with the system default program.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub diff_command: String,
    /// When true, a running turn expands its process (thinking, tool calls) automatically and
    /// collapses again once the turn completes.
    #[serde(default)]
    pub show_process: bool,
    /// Global keyboard shortcuts (action → key combination string).
    pub shortcuts: ShortcutConfig,
    /// User-level task presets for Easy / Middle / High.
    #[serde(default, skip_serializing_if = "TaskPresets::is_empty")]
    pub presets: TaskPresets,
    /// User-level model overrides for read-only subagent specializations (`subagent.review`).
    #[serde(default, skip_serializing_if = "SubagentConfig::is_empty")]
    pub subagent: SubagentConfig,
    /// The user's role and scope of responsibility, rendered into the collab prompt.
    /// `<workspace>/.1z/role.md` takes precedence when present.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    /// Work mode of the most recently created session; new sessions start in it.
    #[serde(default)]
    pub last_mode: WorkMode,
}

/// User-configurable global shortcuts, stored as readable combinations such as `Ctrl+,`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutConfig {
    /// Open the Settings page.
    pub settings: String,
    /// Start a new conversation with the Middle task preset.
    pub new_task: String,
    /// Start a new conversation with the Easy task preset.
    pub preset_easy: String,
    /// Start a new conversation with the Middle task preset.
    pub preset_middle: String,
    /// Start a new conversation with the High task preset.
    pub preset_high: String,
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        ShortcutConfig {
            settings: "Ctrl+,".into(),
            new_task: "Ctrl+N".into(),
            preset_easy: "Alt+1".into(),
            preset_middle: "Alt+2".into(),
            preset_high: "Alt+3".into(),
        }
    }
}

impl ShortcutConfig {
    /// The shortcut field for a preset level, so each level can be read or reset uniformly.
    pub fn preset(&self, level: PresetLevel) -> &str {
        match level {
            PresetLevel::Easy => &self.preset_easy,
            PresetLevel::Middle => &self.preset_middle,
            PresetLevel::High => &self.preset_high,
        }
    }

    /// Mutable accessor for a preset shortcut, mirroring [`Self::preset`].
    pub fn preset_mut(&mut self, level: PresetLevel) -> &mut String {
        match level {
            PresetLevel::Easy => &mut self.preset_easy,
            PresetLevel::Middle => &mut self.preset_middle,
            PresetLevel::High => &mut self.preset_high,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            user_name: os_user_name(),
            appearance: AppearancePref::System,
            ui_font: String::new(),
            chat_font: String::new(),
            default_provider: None,
            default_model: None,
            thinking_by_model: BTreeMap::new(),
            context_window_by_model: BTreeMap::new(),
            recent_skills: Vec::new(),
            models: ModelsConfig::default(),
            credentials: AuthStore::default(),
            workspaces: Vec::new(),
            workspace_colors: BTreeMap::new(),
            last_workspace: None,
            last_session: None,
            sidebar_width: None,
            inspector_width: None,
            window_width: None,
            window_height: None,
            editor_command: String::new(),
            diff_command: String::new(),
            show_process: false,
            shortcuts: ShortcutConfig::default(),
            presets: TaskPresets::default(),
            subagent: SubagentConfig::default(),
            role: String::new(),
            last_mode: WorkMode::default(),
        }
    }
}

/// Reads process environment variables for credentials (pi-runtime's `ValueSource`).
pub struct EnvValues;

impl ValueSource for EnvValues {
    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
}

/// One selectable model, flattened for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub reasoning: bool,
    /// Thinking levels this model offers, in the order declared by its configuration
    /// (`[off]` for models that cannot think).
    pub thinking_levels: Vec<ThinkingLevel>,
    /// Context window in tokens from the model configuration; `0` when unknown.
    pub context_window: u64,
    /// Maximum output tokens from the model configuration; `0` when unknown.
    pub max_tokens: u64,
    /// Whether the provider replays prior `Thinking` blocks back to the model
    /// (`requiresReasoningContent` / `requiresThinkingAsText` / Anthropic / Responses).
    /// When false, earlier thinking blocks are dropped on the wire and must not count toward
    /// context usage or budget trimming.
    pub replay_thinking: bool,
    /// Whether a credential is available for its provider.
    pub ready: bool,
}

impl ModelInfo {
    /// Stable key written to the config: `provider/model`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    /// Whether the model offers any thinking level besides `off`.
    pub fn supports_thinking(&self) -> bool {
        self.thinking_levels.iter().any(|level| *level != ThinkingLevel::Off)
    }
}

/// Form values for one model row in the provider dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderModelForm {
    pub id: String,
    /// Context window in tokens; accepts plain numbers or `K` / `M` suffixes. Empty = unknown.
    pub context_window: String,
    /// Comma-separated thinking levels offered by the model, e.g. `off,high`. Empty = no thinking.
    pub thinking_levels: String,
    /// Whether the model accepts image input (`input` includes `image`).
    pub supports_images: bool,
}

/// Per-session model choices: the selected model plus the thinking level and context-window
/// budget picked for each model inside this session. Keeping them on the session means changing
/// them in one conversation never affects another.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionModelConfig {
    /// `provider/model` chosen for this session; `None` falls back to the global default model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Thinking level chosen for each model (`provider/model` → level string) in this session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_by_model: BTreeMap<String, String>,
    /// Context-window budgets chosen for each model in this session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_window_by_model: BTreeMap<String, u64>,
}

impl SessionModelConfig {
    /// Whether the session has no explicit model choices yet.
    pub fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.thinking_by_model.is_empty()
            && self.context_window_by_model.is_empty()
    }

    /// Selects a model key (`provider/model`) for this session.
    pub fn select_model(&mut self, key: &str) {
        self.model = Some(key.to_string());
    }

    /// Remembers the thinking level chosen for one model in this session.
    pub fn set_thinking_level(&mut self, model_key: &str, level: ThinkingLevel) {
        self.thinking_by_model
            .insert(model_key.to_string(), level.as_str().to_string());
    }

    /// Effective thinking level for `model` in this session, falling back to the model's own
    /// declared defaults (never to another session's choice).
    pub fn thinking_level_for_model(&self, model: &ModelInfo) -> ThinkingLevel {
        let saved = self
            .thinking_by_model
            .get(&model.key())
            .map(String::as_str);
        thinking_level_for_saved(saved, &model.thinking_levels)
    }

    /// Effective context-window budget for `model` in this session.
    pub fn context_window_for_model(&self, model: &ModelInfo) -> u64 {
        effective_context_window(
            model.context_window,
            self.context_window_by_model.get(&model.key()).copied(),
        )
    }

    /// Remembers a context-window budget chosen for one model in this session; picking the full
    /// native window removes the override so the session follows the model's configured maximum.
    pub fn set_context_window(&mut self, model: &ModelInfo, tokens: u64) {
        if model.context_window == 0 {
            return;
        }
        let effective = effective_context_window(model.context_window, Some(tokens));
        let key = model.key();
        if effective >= model.context_window {
            self.context_window_by_model.remove(&key);
        } else {
            self.context_window_by_model.insert(key, effective);
        }
    }
}

/// Form values for adding or editing a provider in Settings.
#[derive(Debug, Clone, Default)]
pub struct ProviderForm {
    pub id: String,
    pub name: String,
    pub api: String,
    pub base_url: String,
    pub api_key: String,
    pub models: Vec<ProviderModelForm>,
}

/// Supported wire protocols for custom providers.
pub const API_STYLES: &[(&str, &str)] = &[
    ("openai-completions", "OpenAI 兼容（Chat Completions）"),
    ("openai-responses", "OpenAI Responses"),
    ("anthropic-messages", "Anthropic Messages"),
];

impl AppConfig {
    /// Loads `config.json` or creates a first-run config with the current directory as workspace.
    pub fn load_or_default(paths: &AppPaths) -> AppConfig {
        let mut config: AppConfig = std::fs::read_to_string(paths.config_file())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        config.normalize();
        if config.workspaces.is_empty() {
            if let Ok(cwd) = std::env::current_dir() {
                config.add_workspace(&cwd);
            }
        }
        if config.last_workspace.is_none() {
            config.last_workspace = config.workspaces.last().cloned();
        }
        config
    }

    fn normalize(&mut self) {
        if self.user_name.trim().is_empty() {
            self.user_name = os_user_name();
        }
        // Drop empty workspace entries and duplicates while keeping order.
        let mut seen = std::collections::HashSet::new();
        self.workspaces.retain(|ws| !ws.trim().is_empty() && seen.insert(ws.to_lowercase()));
        self.assign_workspace_colors();
    }

    /// Registers `path` without changing the last workspace. Returns whether it was new.
    pub fn register_workspace(&mut self, path: &Path) -> bool {
        let text = path.to_string_lossy().to_string();
        let added = !self
            .workspaces
            .iter()
            .any(|ws| ws.eq_ignore_ascii_case(&text));
        if added {
            self.workspaces.push(text);
            self.assign_workspace_colors();
        }
        added
    }

    /// Badge color index for the workspace `path`, falling back to the folder-name hash when it
    /// is not configured or has no valid persisted color.
    pub fn workspace_color(&self, path: &str) -> usize {
        self.workspace_colors
            .get(&path.to_lowercase())
            .map(|&color| usize::from(color))
            .filter(|&color| color < crate::workspace_badge::BADGE_COLORS)
            .unwrap_or_else(|| crate::workspace_badge::preferred_color(Path::new(path)))
    }

    /// Keeps persisted colors that are still valid and unique for the first
    /// [`workspace_badge::BADGE_COLORS`] workspaces, assigns free colors to new entries starting
    /// from each folder's name hash, and prunes colors of removed workspaces.
    fn assign_workspace_colors(&mut self) {
        use crate::workspace_badge::BADGE_COLORS;
        let keys: Vec<String> = self.workspaces.iter().map(|ws| ws.to_lowercase()).collect();
        let mut taken = [false; BADGE_COLORS];
        let mut colors: Vec<Option<usize>> = Vec::with_capacity(keys.len());
        for key in &keys {
            let color = self
                .workspace_colors
                .get(key)
                .map(|&color| usize::from(color))
                .filter(|&color| color < BADGE_COLORS)
                .filter(|&color| !taken[color]);
            if let Some(color) = color {
                taken[color] = true;
            }
            colors.push(color);
        }
        for (index, color) in colors.iter_mut().enumerate() {
            if color.is_some() || index >= BADGE_COLORS {
                continue;
            }
            let start = crate::workspace_badge::preferred_color(Path::new(&self.workspaces[index]));
            let free = (0..BADGE_COLORS)
                .map(|offset| (start + offset) % BADGE_COLORS)
                .find(|&candidate| !taken[candidate])
                .unwrap_or(start);
            taken[free] = true;
            *color = Some(free);
        }
        // Workspaces past the palette size are not assigned; unknown or out-of-range indices
        // fall back to the folder-name hash in `workspace_color`.
        let mut next = BTreeMap::new();
        for (key, color) in keys.into_iter().zip(colors) {
            if let Some(color) = color {
                next.insert(key, color as u8);
            }
        }
        self.workspace_colors = next;
    }

    pub fn save(&self, paths: &AppPaths) -> std::io::Result<()> {
        std::fs::create_dir_all(&paths.home)?;
        // Keep user-edited presets: a running client that loaded config before the file was
        // edited in place still holds empty presets and would otherwise erase them on save.
        let mut config = self.clone();
        if config.presets.is_empty() {
            if let Some(disk) = std::fs::read_to_string(paths.config_file())
                .ok()
                .and_then(|text| serde_json::from_str::<AppConfig>(&text).ok())
            {
                if !disk.presets.is_empty() {
                    config.presets = disk.presets;
                }
            }
        }
        let text = serde_json::to_string_pretty(&config).map_err(std::io::Error::other)?;
        std::fs::write(paths.config_file(), text)
    }

    /// Registers a workspace folder (existing entries are kept).
    pub fn add_workspace(&mut self, path: &Path) {
        self.register_workspace(path);
        self.last_workspace = Some(path.to_string_lossy().to_string());
    }

    pub fn remove_workspace(&mut self, path: &str) {
        self.workspaces.retain(|ws| !ws.eq_ignore_ascii_case(path));
        if self.last_workspace.as_deref() == Some(path) {
            self.last_workspace = self.workspaces.last().cloned();
        }
        self.assign_workspace_colors();
    }

    /// Remembers a recently invoked `/skill` name (most recent first, capped at 5).
    pub fn record_recent_skill(&mut self, name: &str) {
        self.recent_skills.retain(|item| item != name);
        self.recent_skills.insert(0, name.to_string());
        self.recent_skills.truncate(5);
    }

    /// Effective thinking level for a model, from that model's own configuration:
    /// the saved per-model choice when still supported, otherwise the model default.
    pub fn thinking_level_for_model(&self, model: &ModelInfo) -> ThinkingLevel {
        thinking_level_for_levels(&self.thinking_by_model, &model.key(), &model.thinking_levels)
    }

    /// Remembers the thinking level chosen for one model (`provider/model`).
    pub fn set_thinking_level(&mut self, model_key: &str, level: ThinkingLevel) {
        self.thinking_by_model
            .insert(model_key.to_string(), level.as_str().to_string());
    }

    /// Effective context-window budget for `model`: the model's configured window unless the
    /// user picked a smaller budget (clamped to `[32K, model window]`).
    pub fn context_window_for_model(&self, model: &ModelInfo) -> u64 {
        self.context_window_budget(&model.key(), model.context_window)
    }

    /// Effective context-window budget for a model key and its native window.
    pub fn context_window_budget(&self, model_key: &str, native_max: u64) -> u64 {
        effective_context_window(
            native_max,
            self.context_window_by_model.get(model_key).copied(),
        )
    }

    /// Remembers a context-window budget chosen for one model; picking the full native window
    /// removes the override so the model keeps following its configured maximum.
    pub fn set_context_window(&mut self, model: &ModelInfo, tokens: u64) {
        if model.context_window == 0 {
            return;
        }
        let effective = effective_context_window(model.context_window, Some(tokens));
        let key = model.key();
        if effective >= model.context_window {
            self.context_window_by_model.remove(&key);
        } else {
            self.context_window_by_model.insert(key, effective);
        }
    }

    /// The pi-runtime configuration equivalent of this app config.
    pub fn runtime_config(&self) -> RuntimeConfig {
        RuntimeConfig {
            models: self.models.clone(),
            credentials: self.credentials.clone(),
            settings: RuntimeSettings {
                default_provider: self.default_provider.clone(),
                default_model: self.default_model.clone(),
                // Thinking is resolved per model from its configuration in `resolve_with`.
                default_thinking_level: None,
                theme: None,
                http_idle_timeout_ms: None,
            },
        }
    }

    /// Models from configured providers. The built-in Anthropic and OpenAI catalogs are removed
    /// (unless a provider with that id is explicitly configured by the user).
    pub fn catalog(&self) -> (Vec<ModelInfo>, Vec<String>) {
        let registry = ProviderRegistry::default();
        let runtime = self.runtime_config();
        let (models, diagnostics) = runtime.catalog(&registry, &EnvValues);
        let auth = runtime.auth_states(&registry, &EnvValues);
        let infos = models
            .into_iter()
            .filter(|model| {
                !is_removed_builtin(&model.provider)
                    || self.models.providers.contains_key(&model.provider)
            })
            .map(|model| {
                let ready = auth
                    .get(&model.provider)
                    .map(|state| state.is_ready())
                    .unwrap_or(true);
                ModelInfo {
                    provider: model.provider.clone(),
                    id: model.id.clone(),
                    name: model.name.clone(),
                    reasoning: model.reasoning,
                    thinking_levels: model.supported_thinking_levels(),
                    context_window: model.context_window,
                    max_tokens: model.max_tokens,
                    replay_thinking: rpi_ai::model::prior_reasoning_is_replayed(&model),
                    ready,
                }
            })
            .collect();
        (infos, diagnostics)
    }

    /// Resolves the selected model into a runnable provider binding.
    pub fn resolve(&self) -> Result<ResolvedModel, String> {
        self.resolve_with(self.default_provider.as_deref(), self.default_model.as_deref())
    }

    /// Resolves an explicit provider/model pair (or defaults when omitted). The thinking level
    /// comes from the resolved model's own supported levels plus the saved per-model choice.
    pub fn resolve_with(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<ResolvedModel, String> {
        let registry = ProviderRegistry::default();
        let runtime = self.runtime_config();
        let request = ModelRequest {
            provider,
            model,
            ..Default::default()
        };
        let mut resolved = runtime
            .resolve(&request, &registry, &EnvValues)
            .map_err(|err| describe_resolve_error(&err))?;
        if is_removed_builtin(&resolved.model.provider)
            && !self.models.providers.contains_key(&resolved.model.provider)
        {
            return Err(format!(
                "内置服务商 \"{}\" 已移除。请在「设置 → 模型」中添加自定义服务商与 API Key。",
                resolved.model.provider
            ));
        }
        let levels = resolved.model.supported_thinking_levels();
        let key = format!("{}/{}", resolved.model.provider, resolved.model.id);
        resolved.thinking_level = thinking_level_for_levels(&self.thinking_by_model, &key, &levels);
        Ok(resolved)
    }

    /// Applies a session's explicit model choices on top of the global config, producing the
    /// effective configuration for a run. An empty session config leaves the global defaults
    /// untouched; otherwise the session's choices are authoritative for this run.
    pub fn apply_session_model_config(&mut self, session: &SessionModelConfig) {
        if session.is_empty() {
            return;
        }
        if let Some(model) = session.model.as_deref() {
            self.select_model(model);
        }
        self.thinking_by_model = session.thinking_by_model.clone();
        self.context_window_by_model = session.context_window_by_model.clone();
    }

    /// Snapshots the current global model choices for a session that has never picked its own.
    pub fn model_config_snapshot(&self) -> SessionModelConfig {
        SessionModelConfig {
            model: self.selected_model_key(),
            thinking_by_model: self.thinking_by_model.clone(),
            context_window_by_model: self.context_window_by_model.clone(),
        }
    }

    /// Key of the selected model, if one is set.
    pub fn selected_model_key(&self) -> Option<String> {
        match (&self.default_provider, &self.default_model) {
            (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
            (None, Some(model)) => Some(model.clone()),
            _ => None,
        }
    }

    /// Selects a model from a `provider/model` key produced by [`ModelInfo::key`].
    pub fn select_model(&mut self, key: &str) {
        // Prefer the longest provider prefix that is known, so ids containing `/` still work.
        let mut best: Option<(usize, String)> = None;
        for provider in self.known_provider_ids() {
            let prefix = format!("{provider}/");
            if key.starts_with(&prefix)
                && best.as_ref().is_none_or(|(len, _)| prefix.len() > *len)
            {
                best = Some((prefix.len(), provider));
            }
        }
        if let Some((len, provider)) = best {
            self.default_provider = Some(provider);
            self.default_model = Some(key[len..].to_string());
        } else {
            self.default_provider = None;
            self.default_model = Some(key.to_string());
        }
    }

    fn known_provider_ids(&self) -> Vec<String> {
        let (catalog, _) = self.catalog();
        let mut ids: Vec<String> = catalog.into_iter().map(|m| m.provider).collect();
        ids.extend(self.models.providers.keys().cloned());
        ids.sort_by_key(|id| std::cmp::Reverse(id.len()));
        ids.dedup();
        ids
    }

    /// Adds or replaces a custom provider from the Settings form.
    pub fn upsert_provider(&mut self, form: &ProviderForm) -> Result<(), String> {
        let id = form.id.trim().to_string();
        if id.is_empty() {
            return Err("请填写服务商 ID（例如 deepseek、openrouter）".into());
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err("服务商 ID 只能包含字母、数字、_、- 和 .".into());
        }
        let api = form.api.trim();
        if !API_STYLES.iter().any(|(value, _)| *value == api) {
            return Err("请选择接口协议".into());
        }

        let existing = self.models.providers.get(&id).cloned();
        let mut defs: Vec<ModelDefinition> = Vec::new();
        let mut seen_ids: Vec<String> = Vec::new();
        for row in &form.models {
            let model_id = row.id.trim().to_string();
            if model_id.is_empty() {
                return Err("模型 ID 不能为空（可删除多余的空白行）".into());
            }
            if seen_ids.iter().any(|seen| seen == &model_id) {
                continue;
            }
            let mut def = existing
                .as_ref()
                .and_then(|cfg| cfg.models.iter().find(|m| m.id == model_id))
                .cloned()
                .unwrap_or_else(|| ModelDefinition {
                    id: model_id.clone(),
                    name: None,
                    base_url: None,
                    reasoning: None,
                    thinking_level_map: None,
                    supported_thinking_levels: None,
                    context_window: None,
                    max_tokens: None,
                    cost: None,
                    input: None,
                    headers: None,
                    compat: None,
                });
            apply_model_form(&mut def, row)?;
            seen_ids.push(model_id);
            defs.push(def);
        }
        if defs.is_empty() {
            return Err("请至少填写一个模型 ID".into());
        }

        let base_url = form.base_url.trim();
        let api_key = form.api_key.trim();
        let provider = ProviderConfig {
            name: Some(if form.name.trim().is_empty() {
                id.clone()
            } else {
                form.name.trim().to_string()
            }),
            base_url: (!base_url.is_empty()).then(|| base_url.to_string()),
            api_key: (!api_key.is_empty()).then(|| api_key.to_string()),
            api: Some(api.to_string()),
            headers: existing.as_ref().and_then(|cfg| cfg.headers.clone()),
            auth_header: existing.as_ref().and_then(|cfg| cfg.auth_header),
            models: defs,
        };
        self.models.providers.insert(id.clone(), provider);
        // Drop saved thinking choices for this provider that the new configuration no longer
        // supports, so a stale choice cannot leak into another model's key.
        let (catalog, _) = self.catalog();
        self.thinking_by_model.retain(|key, value| {
            let Some(info) = catalog.iter().find(|m| &m.key() == key) else {
                return !key.starts_with(&format!("{id}/"));
            };
            ThinkingLevel::parse(value)
                .is_some_and(|level| info.thinking_levels.contains(&level))
        });
        if let Some(review_model) = self.subagent.review.model.as_deref() {
            if review_model.starts_with(&format!("{id}/")) {
                match catalog.iter().find(|m| m.key() == review_model) {
                    Some(info) => {
                        if self.subagent.review.thinking_level.as_deref().is_some_and(|lvl| {
                            !parse_thinking_level(lvl)
                                .is_some_and(|level| info.thinking_levels.contains(&level))
                        }) {
                            self.subagent.review.thinking_level = None;
                        }
                    }
                    None => {
                        self.subagent.review.model = None;
                        self.subagent.review.thinking_level = None;
                    }
                }
            }
        }
        // Select the provider's first model when the current selection is empty or stale.
        let selected_ok = self
            .default_provider
            .as_deref()
            .is_some_and(|p| self.models.providers.contains_key(p));
        if !selected_ok {
            self.default_provider = Some(id);
            self.default_model = Some(seen_ids[0].clone());
        }
        Ok(())
    }

    /// Fills the form from an existing custom provider.
    pub fn provider_form(&self, id: &str) -> ProviderForm {
        match self.models.providers.get(id) {
            Some(cfg) => ProviderForm {
                id: id.to_string(),
                name: cfg.name.clone().unwrap_or_default(),
                api: cfg
                    .api
                    .clone()
                    .unwrap_or_else(|| "openai-completions".to_string()),
                base_url: cfg.base_url.clone().unwrap_or_default(),
                api_key: cfg.api_key.clone().unwrap_or_default(),
                models: cfg
                    .models
                    .iter()
                    .map(|m| ProviderModelForm {
                        id: m.id.clone(),
                        context_window: m
                            .context_window
                            .map(|value| value.to_string())
                            .unwrap_or_default(),
                        thinking_levels: format_thinking_levels(&model_definition_levels(m)),
                        supports_images: m
                            .input
                            .as_ref()
                            .is_some_and(|input| input.iter().any(|item| item.eq_ignore_ascii_case("image"))),
                    })
                    .collect(),
            },
            None => ProviderForm {
                api: "openai-completions".to_string(),
                ..ProviderForm::default()
            },
        }
    }

    /// Removes a custom provider and clears the selection if it pointed at it.
    pub fn remove_provider(&mut self, id: &str) {
        self.models.providers.shift_remove(id);
        if self.default_provider.as_deref() == Some(id) {
            self.default_provider = None;
            self.default_model = None;
        }
        if self
            .subagent
            .review
            .model
            .as_deref()
            .is_some_and(|model| model.starts_with(&format!("{id}/")))
        {
            self.subagent.review.model = None;
            self.subagent.review.thinking_level = None;
        }
    }

    /// Default provider id used when nothing was chosen yet.
    pub fn effective_provider_models(&self, provider: &str) -> Vec<ModelInfo> {
        let (catalog, _) = self.catalog();
        catalog.into_iter().filter(|m| m.provider == provider).collect()
    }

    /// Builds a resolved-style provider/model pair from a key without touching credentials.
    pub fn model_display_name(&self, key: &str) -> String {
        let (catalog, _) = self.catalog();
        catalog
            .iter()
            .find(|m| m.key() == key)
            .map(|m| m.id.clone())
            .unwrap_or_else(|| key.to_string())
    }
}

/// Standard thinking levels in ascending order.
pub const STANDARD_THINKING_LEVELS: [ThinkingLevel; 7] = [
    ThinkingLevel::Off,
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::Xhigh,
    ThinkingLevel::Max,
];

/// Smallest configurable context-window budget (32K tokens), unless the model's own window is
/// already smaller.
pub const MIN_CONTEXT_WINDOW: u64 = 32 * 1024;

/// Effective context-window budget: `saved` clamped to `[32K, native_max]`, or `native_max`
/// when nothing was saved. A model with an unknown (`0`) window has no budget.
pub fn effective_context_window(native_max: u64, saved: Option<u64>) -> u64 {
    if native_max == 0 {
        return 0;
    }
    let min = MIN_CONTEXT_WINDOW.min(native_max);
    saved.map_or(native_max, |value| value.clamp(min, native_max))
}

/// Selectable context-window budget presets for a model with `native_max`: roughly 30% and 60%
/// of the native window (rounded to tidy K values) plus the full native window. Small models offer
/// fewer stops.
pub fn context_window_presets(native_max: u64) -> Vec<u64> {
    if native_max == 0 {
        return Vec::new();
    }
    let min = MIN_CONTEXT_WINDOW.min(native_max);
    if native_max <= min {
        return vec![native_max];
    }
    let max_k = (native_max / 1024).max(1);
    let target = (max_k / 10).max(1);
    let pow = 10u64.pow(target.ilog10());
    let step_k = [pow, pow * 2, pow * 5, pow * 10]
        .into_iter()
        .min_by(|a, b| {
            let da = (*a as f64 / target as f64).ln().abs();
            let db = (*b as f64 / target as f64).ln().abs();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(1);
    let step_tokens = step_k * 1024;
    let mut stops = Vec::new();
    for factor in [3u64, 6] {
        let raw = native_max.saturating_mul(factor) / 10;
        let rounded = ((raw + step_tokens / 2) / step_tokens * step_tokens).clamp(min, native_max);
        if rounded < native_max && !stops.contains(&rounded) {
            stops.push(rounded);
        }
    }
    stops.push(native_max);
    stops.sort_unstable();
    stops
}

/// Context-window stops for a picker: the model presets plus `current` when it is a custom value
/// not covered by the presets (for example a value carried over from config).
pub fn context_window_stops(native_max: u64, current: u64) -> Vec<u64> {
    let mut stops = context_window_presets(native_max);
    if native_max > 0 && current > 0 && current <= native_max && !stops.contains(&current) {
        stops.push(current);
        stops.sort_unstable();
    }
    stops
}

/// Display label for a thinking level: the raw level string (`off`, `low`, `high`, ...).
pub fn thinking_level_label(level: ThinkingLevel) -> String {
    level.as_str().to_string()
}

/// Short label for the composer's thinking control: the raw level string.
pub fn thinking_level_short_label(level: ThinkingLevel) -> String {
    level.as_str().to_string()
}

/// Default thinking level for a model that offers `levels`: prefers medium, then high, then the
/// strongest standard level offered, and finally the first provider-native label.
pub fn default_thinking_level(levels: &[ThinkingLevel]) -> ThinkingLevel {
    if levels.is_empty() {
        return ThinkingLevel::Off;
    }
    if levels.contains(&ThinkingLevel::Medium) {
        return ThinkingLevel::Medium;
    }
    if levels.contains(&ThinkingLevel::High) {
        return ThinkingLevel::High;
    }
    for level in [
        ThinkingLevel::Max,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Low,
        ThinkingLevel::Minimal,
    ] {
        if levels.contains(&level) {
            return level;
        }
    }
    levels
        .iter()
        .copied()
        .find(|level| *level != ThinkingLevel::Off)
        .unwrap_or(ThinkingLevel::Off)
}

/// Effective level for a model: the saved choice when it is still supported, else the default.
fn thinking_level_for_levels(
    saved: &BTreeMap<String, String>,
    model_key: &str,
    levels: &[ThinkingLevel],
) -> ThinkingLevel {
    thinking_level_for_saved(saved.get(model_key).map(String::as_str), levels)
}

/// Resolves an optional saved thinking choice against the model's supported levels.
pub(crate) fn thinking_level_for_saved(
    saved: Option<&str>,
    levels: &[ThinkingLevel],
) -> ThinkingLevel {
    if levels.is_empty() {
        return ThinkingLevel::Off;
    }
    if let Some(level) = saved
        .and_then(ThinkingLevel::parse)
        .filter(|level| levels.contains(level))
    {
        return level;
    }
    default_thinking_level(levels)
}

/// Parses `off` / `minimal` / `low` / `medium` / `high` / `xhigh` / `max` and provider-native
/// labels; returns `None` for invalid labels.
pub fn parse_thinking_level(value: &str) -> Option<ThinkingLevel> {
    let token = value.trim();
    if token.is_empty() {
        return None;
    }
    let standard = match token.to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => Some(ThinkingLevel::Off),
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" | "med" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "x-high" | "extra-high" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    };
    standard.or_else(|| ThinkingLevel::parse(token))
}

/// Parses a per-model thinking-levels spec: comma / whitespace separated tokens such as
/// `off,high`, `low,medium,high` or provider-native labels like `no_think,high`. Empty text
/// yields an empty list (the model does not think).
pub fn parse_thinking_levels(text: &str) -> Result<Vec<ThinkingLevel>, String> {
    let mut levels = Vec::new();
    for raw in text.split(|c: char| c == ',' || c == '，' || c.is_whitespace()) {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let level = parse_thinking_level(token).ok_or_else(|| {
            format!(
                "无法识别思考强度 \"{token}\"：可填 off / minimal / low / medium / high / xhigh / max，或模型实际支持的厂商档位（如 no_think），多个用逗号分隔"
            )
        })?;
        if !levels.contains(&level) {
            levels.push(level);
        }
    }
    Ok(levels)
}

/// Formats a model's supported thinking levels as `off,high`.
pub fn format_thinking_levels(levels: &[ThinkingLevel]) -> String {
    levels
        .iter()
        .map(|level| level.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

/// Parses a context window input such as `128000`, `128K` or `1M` (K = 1024, M = 1048576).
pub fn parse_context_window(text: &str) -> Result<Option<u64>, String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !matches!(c, ',' | '，' | '_' | ' '))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let lower = trimmed.to_ascii_lowercase();
    let (number, multiplier) = if let Some(value) = lower.strip_suffix('m') {
        (value, 1024u64 * 1024)
    } else if let Some(value) = lower.strip_suffix('k') {
        (value, 1024)
    } else {
        (lower.as_str(), 1)
    };
    let value: u64 = number
        .trim()
        .parse()
        .map_err(|_| format!("无法识别上下文长度 \"{}\"：请填写整数，或带 K / M 后缀（如 128K、1M）", text.trim()))?;
    let tokens = value
        .checked_mul(multiplier)
        .ok_or_else(|| "上下文长度过大".to_string())?;
    if tokens == 0 {
        return Err("上下文长度必须大于 0".into());
    }
    Ok(Some(tokens))
}

/// Supported thinking levels derived from a stored model definition.
fn model_definition_levels(def: &ModelDefinition) -> Vec<ThinkingLevel> {
    let mut model = rpi_ai::Model::new(
        def.id.clone(),
        def.id.clone(),
        rpi_ai::Api::OpenaiCompletions,
        "",
        "",
    );
    model.reasoning = def.reasoning.unwrap_or_else(|| {
        def.supported_thinking_levels
            .as_ref()
            .is_some_and(|levels| levels.iter().any(|level| *level != ThinkingLevel::Off))
    });
    model.thinking_level_map = def.thinking_level_map.clone();
    model.supported_thinking_levels = def.supported_thinking_levels.clone();
    model.supported_thinking_levels()
}

/// Applies the per-model form fields (context window and thinking levels) to a definition.
fn apply_model_form(def: &mut ModelDefinition, row: &ProviderModelForm) -> Result<(), String> {
    let context = parse_context_window(&row.context_window)
        .map_err(|err| format!("模型 {}：{err}", row.id.trim()))?;
    let levels = parse_thinking_levels(&row.thinking_levels)
        .map_err(|err| format!("模型 {}：{err}", row.id.trim()))?;
    def.context_window = context;
    def.input = row.supports_images.then(|| vec!["text".to_string(), "image".to_string()]);
    def.reasoning = Some(levels.iter().any(|level| *level != ThinkingLevel::Off));
    if levels.is_empty() {
        def.thinking_level_map = None;
        def.supported_thinking_levels = None;
    } else if levels
        .iter()
        .all(|level| !matches!(level, ThinkingLevel::Provider(_)))
    {
        // Standard levels: map exactly the listed ones (identity values) and mark the rest
        // unsupported, so the model offers precisely what its configuration declares.
        // `off` stays unmapped when offered, which sends no effort value for it.
        let mut map = ThinkingLevelMap::new();
        for level in STANDARD_THINKING_LEVELS {
            if level == ThinkingLevel::Off {
                if !levels.contains(&ThinkingLevel::Off) {
                    map.insert(ThinkingLevel::Off, None);
                }
            } else if levels.contains(&level) {
                map.insert(level, Some(level.as_str().to_string()));
            } else {
                map.insert(level, None);
            }
        }
        def.thinking_level_map = Some(map);
        def.supported_thinking_levels = None;
    } else {
        // Provider-native labels keep their order and are sent verbatim as the effort value.
        def.thinking_level_map = None;
        def.supported_thinking_levels = Some(levels);
    }
    Ok(())
}

/// Turns a resolution failure into a message that tells the user what to do.
pub fn describe_resolve_error(err: &rpi_runtime::ResolveError) -> String {
    use rpi_runtime::ResolveError;
    match err {
        ResolveError::NoApiKey { .. } => {
            "未找到可用的模型凭证。请打开「设置 → 模型」添加服务商与 API Key。".to_string()
        }
        ResolveError::UnknownProvider(provider) => {
            format!("未知的服务商 \"{provider}\"。请在「设置 → 模型」中添加它。")
        }
        ResolveError::NoMatch { pattern, .. } => {
            format!("找不到模型 \"{pattern}\"。请在「设置 → 模型」中检查模型 ID。")
        }
        other => other.to_string(),
    }
}

/// Convenience constructor for a blank provider form with a generated id.
pub fn blank_provider_form() -> ProviderForm {
    ProviderForm {
        id: format!("custom-{}", &new_id("p")[2..6]),
        name: String::new(),
        api: "openai-completions".to_string(),
        base_url: String::new(),
        api_key: String::new(),
        models: vec![ProviderModelForm::default()],
    }
}

/// Sorted provider ids for display (user-configured providers only).
pub fn provider_ids(models: &ModelsConfig) -> Vec<String> {
    models.providers.keys().cloned().collect()
}

/// Built-in providers removed from 1z's catalog.
fn is_removed_builtin(provider: &str) -> bool {
    matches!(provider, "anthropic" | "openai")
}

/// Difficulty preset shown as the three "new task" buttons in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresetLevel {
    Easy,
    Middle,
    High,
}

impl PresetLevel {
    pub const ALL: [PresetLevel; 3] = [PresetLevel::Easy, PresetLevel::Middle, PresetLevel::High];

    pub fn id(self) -> &'static str {
        match self {
            PresetLevel::Easy => "easy",
            PresetLevel::Middle => "middle",
            PresetLevel::High => "high",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PresetLevel::Easy => "Easy",
            PresetLevel::Middle => "Middle",
            PresetLevel::High => "High",
        }
    }

    /// Chinese short label shown under the sidebar preset buttons.
    pub fn subtitle(self) -> &'static str {
        match self {
            PresetLevel::Easy => "轻量",
            PresetLevel::Middle => "均衡",
            PresetLevel::High => "深度",
        }
    }
}

/// One task preset: the model, context-window budget and thinking strength used for a new task.
/// Any field left unset falls back to a level-specific default derived from the active model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskPreset {
    /// Model key (`provider/model`) or bare model id; empty uses the currently selected model.
    pub model: Option<String>,
    /// Context-window budget such as `"64K"` / `"128K"` / `"1M"`; empty uses a level default.
    pub context_window: Option<String>,
    /// Thinking level such as `"off"`, `"medium"` or `"high"`; empty uses a level default.
    pub thinking_level: Option<String>,
}

/// User-level task presets stored in `~/.1z/config.json` under `presets`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskPresets {
    pub easy: TaskPreset,
    pub middle: TaskPreset,
    pub high: TaskPreset,
}

impl TaskPresets {
    pub fn is_empty(&self) -> bool {
        self.easy == TaskPreset::default()
            && self.middle == TaskPreset::default()
            && self.high == TaskPreset::default()
    }

    /// Reads a legacy workspace-level `<workspace>/.1z/presets.json` for one-time migration
    /// into the user config. Missing or invalid files yield `None`.
    pub fn load_legacy(workspace: &Path) -> Option<TaskPresets> {
        let text =
            std::fs::read_to_string(workspace.join(".1z").join("presets.json")).ok()?;
        let presets: TaskPresets = serde_json::from_str(&text).ok()?;
        (!presets.is_empty()).then_some(presets)
    }

    pub fn for_level(&self, level: PresetLevel) -> &TaskPreset {
        match level {
            PresetLevel::Easy => &self.easy,
            PresetLevel::Middle => &self.middle,
            PresetLevel::High => &self.high,
        }
    }
}

/// Model and thinking-level override for one read-only subagent specialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentModelConfig {
    /// Model key (`provider/model`) or bare model id; empty inherits the parent session model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Thinking level such as `"off"`, `"medium"`, `"high"` or a provider-native label;
    /// empty uses the resolved model's saved/default thinking level (or parent's when inheriting).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
}

impl SubagentModelConfig {
    pub fn is_empty(&self) -> bool {
        self.model
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
            && self
                .thinking_level
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
    }
}

/// User-level model overrides for read-only subagent specializations (`~/.1z/config.json` under
/// `subagent`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentConfig {
    /// Fixed default model and thinking level for `kind: "review"` subagents.
    #[serde(default, skip_serializing_if = "SubagentModelConfig::is_empty")]
    pub review: SubagentModelConfig,
}

impl SubagentConfig {
    pub fn is_empty(&self) -> bool {
        self.review.is_empty()
    }
}

/// Level default when a preset does not name a thinking level.
pub fn preset_thinking_level(levels: &[ThinkingLevel], preset: PresetLevel) -> ThinkingLevel {
    let preferred: &[ThinkingLevel] = match preset {
        PresetLevel::Easy => &[ThinkingLevel::Off, ThinkingLevel::Minimal, ThinkingLevel::Low],
        PresetLevel::Middle => &[
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Low,
        ],
        PresetLevel::High => &[
            ThinkingLevel::Max,
            ThinkingLevel::Xhigh,
            ThinkingLevel::High,
            ThinkingLevel::Medium,
        ],
    };
    preferred
        .iter()
        .copied()
        .find(|level| levels.contains(level))
        .unwrap_or_else(|| default_thinking_level(levels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> (AppPaths, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "1z-config-test-{}-{}",
            tag,
            crate::util::new_id("t")
        ));
        let paths = AppPaths::at(dir.join("home"));
        (paths, dir)
    }

    fn model(id: &str, context_window: &str, thinking_levels: &str) -> ProviderModelForm {
        ProviderModelForm {
            id: id.into(),
            context_window: context_window.into(),
            thinking_levels: thinking_levels.into(),
            supports_images: false,
        }
    }

    #[test]
    fn model_form_image_support_roundtrips_through_input() {
        let mut config = AppConfig::default();
        let mut vision = model("vision", "128K", "off,high");
        vision.supports_images = true;
        config
            .upsert_provider(&provider("gateway", vec![vision, model("text-only", "128K", "")]))
            .unwrap();
        let defs = &config.models.providers["gateway"].models;
        assert_eq!(
            defs[0].input,
            Some(vec!["text".to_string(), "image".to_string()])
        );
        assert_eq!(defs[1].input, None);
        let form = config.provider_form("gateway");
        assert!(form.models[0].supports_images);
        assert!(!form.models[1].supports_images);
        // Catalog models carry the modality through rpi-runtime resolution.
        let (catalog, _) = config.catalog();
        let vision = catalog
            .iter()
            .find(|info| info.key() == "gateway/vision")
            .unwrap();
        let resolved = config.resolve_with(Some(&vision.provider), Some(&vision.id)).unwrap();
        assert!(resolved.model.input.contains(&rpi_ai::types::InputModality::Image));
    }

    fn provider(id: &str, models: Vec<ProviderModelForm>) -> ProviderForm {
        ProviderForm {
            id: id.into(),
            name: "Test".into(),
            api: "openai-completions".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: "sk-test".into(),
            models,
        }
    }

    #[test]
    fn save_keeps_presets_edited_on_disk_outside_the_running_client() {
        let (paths, dir) = temp_paths("presets-disk");
        let mut config = AppConfig::default();
        config.presets.easy = TaskPreset {
            model: Some("p/a".into()),
            context_window: Some("300K".into()),
            thinking_level: Some("off".into()),
        };
        config.save(&paths).unwrap();

        // A client that loaded config before the file was edited still holds empty presets.
        let stale = AppConfig::default();
        stale.save(&paths).unwrap();
        let loaded = AppConfig::load_or_default(&paths);
        assert_eq!(loaded.presets, config.presets);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_colors_are_distinct_and_stable() {
        let mut config = AppConfig::default();
        // Same-named folders would hash to the same preferred color; persisted assignment must
        // keep the configured workspaces visually distinct.
        let a = std::path::PathBuf::from(r"C:\work\Lua");
        let b = std::path::PathBuf::from(r"D:\games\Lua");
        let c = std::path::PathBuf::from(r"E:\notes");
        for path in [&a, &b, &c] {
            config.add_workspace(path);
        }
        let colors: Vec<usize> = config
            .workspaces
            .iter()
            .map(|ws| config.workspace_color(ws))
            .collect();
        assert_eq!(colors[0], crate::workspace_badge::preferred_color(&a));
        assert_ne!(colors[0], colors[1]);
        assert_ne!(colors[0], colors[2]);
        assert_ne!(colors[1], colors[2]);

        // Persisting and reloading keeps the assigned colors.
        let (paths, dir) = temp_paths("workspace-colors");
        config.save(&paths).unwrap();
        let loaded = AppConfig::load_or_default(&paths);
        for (ws, color) in config.workspaces.iter().zip(&colors) {
            assert_eq!(loaded.workspace_color(ws), *color);
        }

        // Removing a workspace prunes its color; unknown paths fall back to the name hash.
        let removed = config.workspaces[1].clone();
        config.remove_workspace(&removed);
        assert!(!config.workspace_colors.contains_key(&removed.to_lowercase()));
        assert_eq!(
            config.workspace_color(r"Z:\unconfigured\notes"),
            crate::workspace_badge::preferred_color(std::path::Path::new("notes"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_roundtrips_and_persists() {
        let (paths, dir) = temp_paths("roundtrip");
        let mut config = AppConfig {
            user_name: "tester".into(),
            appearance: AppearancePref::Dark,
            ui_font: "Cascadia Code".into(),
            chat_font: "Maple Mono NF CN".into(),
            window_width: Some(1600),
            window_height: Some(900),
            ..AppConfig::default()
        };
        config.set_thinking_level("deepseek/deepseek-reasoner", ThinkingLevel::Low);
        config.add_workspace(&dir.join("proj"));
        config.save(&paths).unwrap();
        let loaded = AppConfig::load_or_default(&paths);
        assert_eq!(loaded.user_name, "tester");
        assert_eq!(loaded.appearance, AppearancePref::Dark);
        assert_eq!(loaded.ui_font, "Cascadia Code");
        assert_eq!(loaded.chat_font, "Maple Mono NF CN");
        assert_eq!((loaded.window_width, loaded.window_height), (Some(1600), Some(900)));
        assert_eq!(loaded.workspaces.len(), 1);
        assert_eq!(
            loaded.thinking_by_model.get("deepseek/deepseek-reasoner").map(String::as_str),
            Some("low")
        );

        // Old config files that still carry `permission` / global `thinking` keys load fine.
        std::fs::write(
            paths.config_file(),
            r#"{"user_name":"old","permission":"read_only","thinking":"low","appearance":"dark"}"#,
        )
        .unwrap();
        let legacy = AppConfig::load_or_default(&paths);
        assert_eq!(legacy.user_name, "old");
        assert_eq!(legacy.appearance, AppearancePref::Dark);
        assert!(legacy.ui_font.is_empty());
        assert!(legacy.chat_font.is_empty());
        assert_eq!((legacy.window_width, legacy.window_height), (None, None));
        assert!(legacy.thinking_by_model.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_provider_builds_catalog_entries_with_model_caps() {
        let mut config = AppConfig::default();
        let form = provider(
            "deepseek",
            vec![
                model("deepseek-chat", "128K", "off,low,medium,high"),
                model("deepseek-reasoner", "1M", "low,high,max"),
            ],
        );
        config.upsert_provider(&form).unwrap();
        assert_eq!(config.default_provider.as_deref(), Some("deepseek"));
        assert_eq!(config.default_model.as_deref(), Some("deepseek-chat"));
        let (catalog, _) = config.catalog();
        let ds: Vec<_> = catalog.iter().filter(|m| m.provider == "deepseek").collect();
        assert_eq!(ds.len(), 2);
        let chat = ds.iter().find(|m| m.id == "deepseek-chat").unwrap();
        assert_eq!(chat.context_window, 128 * 1024);
        assert_eq!(
            chat.thinking_levels,
            vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High
            ]
        );
        assert_eq!(config.thinking_level_for_model(chat), ThinkingLevel::Medium);
        let reasoner = ds.iter().find(|m| m.id == "deepseek-reasoner").unwrap();
        assert!(reasoner.reasoning);
        assert_eq!(reasoner.context_window, 1024 * 1024);
        assert_eq!(
            reasoner.thinking_levels,
            vec![ThinkingLevel::Low, ThinkingLevel::High, ThinkingLevel::Max]
        );
        assert_eq!(
            config.thinking_level_for_model(reasoner),
            ThinkingLevel::High
        );
        assert!(ds.iter().all(|m| m.ready));

        // A saved choice applies to that model only and reaches the resolved run binding.
        config.select_model("deepseek/deepseek-reasoner");
        config.set_thinking_level("deepseek/deepseek-reasoner", ThinkingLevel::Low);
        let (catalog, _) = config.catalog();
        let reasoner = catalog.iter().find(|m| m.key() == "deepseek/deepseek-reasoner").unwrap();
        assert_eq!(config.thinking_level_for_model(reasoner), ThinkingLevel::Low);
        let resolved = config.resolve().unwrap();
        assert_eq!(resolved.model.id, "deepseek-reasoner");
        assert_eq!(resolved.thinking_level, ThinkingLevel::Low);

        // Levels the model does not declare are rejected, falling back to the model default.
        config.set_thinking_level("deepseek/deepseek-reasoner", ThinkingLevel::Minimal);
        assert_eq!(
            config.thinking_level_for_model(reasoner),
            ThinkingLevel::High
        );

        // Editing round-trips the per-model fields.
        let back = config.provider_form("deepseek");
        assert_eq!(back.models[0].context_window, "131072");
        assert_eq!(back.models[0].thinking_levels, "off,low,medium,high");
        assert_eq!(back.models[1].context_window, "1048576");
        assert_eq!(back.models[1].thinking_levels, "low,high,max");

        // Validation errors are reported.
        let bad_id = ProviderForm {
            id: "bad id".into(),
            ..ProviderForm::default()
        };
        assert!(config.upsert_provider(&bad_id).is_err());
        let no_models = ProviderForm {
            id: "empty".into(),
            api: "openai-completions".into(),
            ..ProviderForm::default()
        };
        assert!(config.upsert_provider(&no_models).is_err());
        let bad_context = provider("p", vec![model("m", "many", "off,high")]);
        assert!(config.upsert_provider(&bad_context).is_err());
        let too_long = "x".repeat(70);
        let bad_level = provider("p", vec![model("m", "128K", &format!("off,{too_long}"))]);
        assert!(config.upsert_provider(&bad_level).is_err());
    }

    #[test]
    fn thinking_defaults_follow_model_configuration() {
        use ThinkingLevel::*;
        assert_eq!(default_thinking_level(&[Off, High]), High);
        assert_eq!(default_thinking_level(&[Off, Low, Medium, High]), Medium);
        assert_eq!(default_thinking_level(&[Low, High, Max]), High);
        assert_eq!(default_thinking_level(&[Off, Max]), Max);
        assert_eq!(default_thinking_level(&[Off, Minimal]), Minimal);
        assert_eq!(default_thinking_level(&[Off]), Off);
        assert_eq!(default_thinking_level(&[]), Off);
        assert_eq!(parse_thinking_level("xhigh"), Some(ThinkingLevel::Xhigh));
        assert_eq!(parse_thinking_level("Off"), Some(ThinkingLevel::Off));
        assert_eq!(parse_thinking_level("max"), Some(ThinkingLevel::Max));
        assert_eq!(parse_thinking_level("two words"), None);
        assert_eq!(thinking_level_label(ThinkingLevel::High), "high".to_string());
        assert_eq!(thinking_level_short_label(ThinkingLevel::Off), "off".to_string());
    }

    #[test]
    fn context_window_and_thinking_specs_parse() {
        assert_eq!(parse_context_window("").unwrap(), None);
        assert_eq!(parse_context_window("  ").unwrap(), None);
        assert_eq!(parse_context_window("200000").unwrap(), Some(200_000));
        assert_eq!(parse_context_window("128k").unwrap(), Some(128 * 1024));
        assert_eq!(parse_context_window("1M").unwrap(), Some(1024 * 1024));
        assert_eq!(parse_context_window("1,048,576").unwrap(), Some(1_048_576));
        assert!(parse_context_window("abc").is_err());
        assert!(parse_context_window("0").is_err());

        assert_eq!(
            parse_thinking_levels("off, high").unwrap(),
            vec![ThinkingLevel::Off, ThinkingLevel::High]
        );
        assert_eq!(
            parse_thinking_levels("off，low,high,MAX,high").unwrap(),
            vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::High,
                ThinkingLevel::Max
            ]
        );
        assert!(parse_thinking_levels("").unwrap().is_empty());
        assert!(parse_thinking_levels(&"x".repeat(70)).is_err());
        // Unknown short tokens are provider-native labels (up to 64 bytes, no whitespace).
        assert_eq!(
            parse_thinking_levels("no_think").unwrap(),
            vec![parse_thinking_level("no_think").unwrap()]
        );
        assert_eq!(
            format_thinking_levels(&[ThinkingLevel::Off, ThinkingLevel::High]),
            "off,high"
        );
    }

    #[test]
    fn context_window_presets_round_to_tidy_stops_and_cap_at_model_window() {
        assert!(context_window_presets(0).is_empty());
        assert_eq!(context_window_presets(32 * 1024), vec![32 * 1024]);
        assert_eq!(
            context_window_presets(128 * 1024),
            vec![40 * 1024, 80 * 1024, 128 * 1024]
        );
        assert_eq!(
            context_window_presets(512 * 1024),
            vec![150 * 1024, 300 * 1024, 512 * 1024]
        );
        assert_eq!(
            context_window_presets(1024 * 1024),
            vec![300 * 1024, 600 * 1024, 1024 * 1024]
        );
        let labels: Vec<String> = context_window_presets(1024 * 1024)
            .iter()
            .map(|tokens| crate::util::format_token_count(*tokens))
            .collect();
        assert_eq!(labels, vec!["300K", "600K", "1M"]);

        // A custom saved value remains reachable in the picker.
        let stops = context_window_stops(1024 * 1024, 700_000);
        assert_eq!(stops.len(), 4);
        assert!(stops.contains(&700_000));
    }

    #[test]
    fn context_window_budget_is_clamped_and_persisted_per_model() {
        let (paths, dir) = temp_paths("context-budget");
        let mut config = AppConfig::default();
        config
            .upsert_provider(&provider("gateway", vec![model("m", "1M", "")]))
            .unwrap();
        let (catalog, _) = config.catalog();
        let info = catalog
            .iter()
            .find(|m| m.key() == "gateway/m")
            .expect("configured model");
        assert_eq!(info.context_window, 1024 * 1024);
        assert_eq!(config.context_window_for_model(info), 1024 * 1024);

        config.set_context_window(info, 600 * 1024);
        assert_eq!(config.context_window_for_model(info), 600 * 1024);
        config.save(&paths).unwrap();
        let loaded = AppConfig::load_or_default(&paths);
        assert_eq!(
            loaded.context_window_by_model.get("gateway/m"),
            Some(&(600 * 1024))
        );

        // Values clamp to [32K, native max]; picking the full window removes the override.
        config.set_context_window(info, 1024);
        assert_eq!(config.context_window_for_model(info), 32 * 1024);
        config.set_context_window(info, 8 * 1024 * 1024);
        assert_eq!(config.context_window_for_model(info), 1024 * 1024);
        assert!(!config.context_window_by_model.contains_key("gateway/m"));

        // Models with unknown or tiny windows degrade gracefully.
        assert_eq!(effective_context_window(0, Some(600 * 1024)), 0);
        assert_eq!(effective_context_window(16 * 1024, Some(1024)), 16 * 1024);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_native_thinking_levels_pass_through() {
        let mut config = AppConfig::default();
        let form = provider(
            "gateway",
            vec![model("custom-model", "200000", "persistent,ultra")],
        );
        config.upsert_provider(&form).unwrap();
        let (catalog, _) = config.catalog();
        let info = catalog.iter().find(|m| m.key() == "gateway/custom-model").unwrap();
        let labels: Vec<&str> = info.thinking_levels.iter().map(ThinkingLevel::as_str).collect();
        assert_eq!(labels, vec!["persistent", "ultra"]);
        assert_eq!(info.context_window, 200_000);
        let def = &config.models.providers["gateway"].models[0];
        assert!(def.thinking_level_map.is_none());
        assert_eq!(
            def.supported_thinking_levels.as_deref(),
            Some(
                [
                    parse_thinking_level("persistent").unwrap(),
                    parse_thinking_level("ultra").unwrap()
                ]
                .as_slice()
            )
        );
        // Default is the first declared native label; a saved native choice is used verbatim.
        let resolved = config.resolve().unwrap();
        assert_eq!(resolved.thinking_level.as_str(), "persistent");
        config.set_thinking_level("gateway/custom-model", parse_thinking_level("ultra").unwrap());
        let resolved = config.resolve().unwrap();
        assert_eq!(resolved.thinking_level.as_str(), "ultra");
        assert_eq!(
            config.provider_form("gateway").models[0].thinking_levels,
            "persistent,ultra"
        );
    }

    #[test]
    fn select_model_splits_on_provider_prefix() {
        let mut config = AppConfig::default();
        config
            .upsert_provider(&provider(
                "openrouter",
                vec![
                    model("anthropic/claude-sonnet-4.5", "", ""),
                    model("openai/gpt-5", "", ""),
                ],
            ))
            .unwrap();
        config.select_model("openrouter/anthropic/claude-sonnet-4.5");
        assert_eq!(config.default_provider.as_deref(), Some("openrouter"));
        assert_eq!(
            config.default_model.as_deref(),
            Some("anthropic/claude-sonnet-4.5")
        );
        let (catalog, _) = config.catalog();
        let info = catalog
            .iter()
            .find(|m| m.key() == "openrouter/anthropic/claude-sonnet-4.5")
            .unwrap();
        // A blank thinking spec means the model does not think.
        assert_eq!(info.thinking_levels, vec![ThinkingLevel::Off]);
        assert!(!info.supports_thinking());
        assert_eq!(config.thinking_level_for_model(info), ThinkingLevel::Off);
    }

    #[test]
    fn builtin_openai_and_anthropic_are_removed_from_catalog() {
        let mut config = AppConfig::default();
        let (catalog, _) = config.catalog();
        assert!(catalog.is_empty(), "built-in models should be hidden");
        assert!(provider_ids(&config.models).is_empty());

        config
            .upsert_provider(&provider(
                "copilot",
                vec![model("gpt-6.2-sol", "1050000", "low,medium,high,xhigh,max")],
            ))
            .unwrap();
        let (catalog, _) = config.catalog();
        assert!(!catalog.is_empty());
        assert!(catalog.iter().all(|m| m.provider == "copilot"));
        assert_eq!(provider_ids(&config.models), vec!["copilot".to_string()]);
        assert_eq!(config.resolve().unwrap().model.id, "gpt-6.2-sol");
    }

    #[test]
    fn subagent_review_config_omits_when_empty_and_cleans_up_with_provider_changes() {
        let mut config = AppConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("\"subagent\""));

        config
            .upsert_provider(&provider(
                "review-gw",
                vec![
                    model("reviewer-pro", "256K", "off,high,max"),
                    model("other", "128K", "off"),
                ],
            ))
            .unwrap();
        config.subagent.review.model = Some("review-gw/reviewer-pro".into());
        config.subagent.review.thinking_level = Some("max".into());
        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.subagent.review, config.subagent.review);

        // Removing the `max` thinking level drops the incompatible review thinking choice.
        config
            .upsert_provider(&provider(
                "review-gw",
                vec![
                    model("reviewer-pro", "256K", "off,high"),
                    model("other", "128K", "off"),
                ],
            ))
            .unwrap();
        assert_eq!(
            config.subagent.review.model.as_deref(),
            Some("review-gw/reviewer-pro")
        );
        assert_eq!(config.subagent.review.thinking_level, None);

        // Removing the provider clears the review model reference cleanly.
        config.remove_provider("review-gw");
        assert!(config.subagent.is_empty());
    }
}
