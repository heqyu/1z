//! Per-session model choices, task presets and context budget accounting.

use super::{
    ContextBreakdown, ContextCategory, ContextSlice, OnezApp, ResolvedPreset, StaticContextParts,
};
use onez_core::agent::PromptOptions;
use onez_core::config::{ModelInfo, PresetLevel, SessionModelConfig, TaskPreset};
use onez_core::session;
use onez_core::types::AgentMessage;
use onez_core::util;
use onez_core::ThinkingLevel;

impl OnezApp {
    /// Selected model key for the active conversation: the session's own choice when it has
    /// one, otherwise the global default used for new tasks.
    pub fn selected_model_key(&self) -> Option<String> {
        if let Some(session) = &self.session {
            if !session.model_config.is_empty() {
                return session
                    .model_config
                    .model
                    .clone()
                    .or_else(|| self.config.selected_model_key());
            }
        }
        self.config.selected_model_key()
    }

    /// Model choices used for the active conversation: the session's own config when present,
    /// otherwise a snapshot of the global defaults.
    pub(super) fn active_model_config(&self) -> SessionModelConfig {
        match &self.session {
            Some(session) if !session.model_config.is_empty() => session.model_config.clone(),
            _ => self.config.model_config_snapshot(),
        }
    }

    /// Persists a session's model choices (local state plus daemon/session store).
    fn store_active_model_config(&mut self, model_config: SessionModelConfig) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let effective_model = model_config
            .model
            .clone()
            .or_else(|| self.config.selected_model_key());
        session.model_config = model_config.clone();
        session.model = effective_model;
        let session_id = session.id.clone();
        let workspace = self.workspace.clone();
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_model_config(&session_id, &workspace, model_config));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.model_config = updated.model_config.clone();
                        session.model = updated.model.clone();
                        session.updated_at = updated.updated_at;
                    }
                }
            }
            Some(Err(err)) => self.pending_toast = Some(format!("无法保存会话模型配置：{err}")),
            None => {
                let mut session = self.session.take();
                if let Some(active) = session.as_mut() {
                    if let Err(err) = self.store.save_meta(active) {
                        self.pending_toast = Some(format!("无法保存会话模型配置：{err}"));
                    }
                }
                self.session = session;
            }
        }
        // Switching the model or context budget can push the active conversation over the
        // auto-compaction threshold while idle; trigger compaction and notify the user.
        self.maybe_auto_compact();
    }

    /// Applies a change to the active session's model config, seeding from the global defaults
    /// the first time this session picks its own values.
    fn update_session_model_config(&mut self, update: impl FnOnce(&mut SessionModelConfig)) {
        let mut model_config = self.active_model_config();
        update(&mut model_config);
        self.store_active_model_config(model_config);
    }

    pub fn selected_model_label(&self) -> String {
        match self.selected_model_key() {
            Some(key) => {
                let id = self
                    .catalog
                    .iter()
                    .find(|m| m.key() == key)
                    .map(|m| m.id.clone())
                    .unwrap_or_else(|| key.rsplit('/').next().unwrap_or(&key).to_string());
                util::truncate_chars(&id, 26)
            }
            None => "选择模型".to_string(),
        }
    }

    pub fn select_model(&mut self, key: &str) {
        if self.session.is_some() {
            self.update_session_model_config(|config| config.select_model(key));
        } else {
            self.config.select_model(key);
            self.save_config();
        }
        self.pending_toast = Some(format!("已切换模型：{}", self.selected_model_label()));
    }

    fn preset_model(&self, preset: &TaskPreset) -> Option<ModelInfo> {
        let target = preset.model.as_deref()?.trim();
        if target.is_empty() {
            return None;
        }
        self.catalog.iter().find_map(|model| {
            (model.key().eq_ignore_ascii_case(target)
                || model.id.eq_ignore_ascii_case(target)
                || model.name.eq_ignore_ascii_case(target))
            .then(|| model.clone())
        })
    }

    /// Resolves what a preset will use right now (project config + active catalog).
    pub fn resolve_preset(&self, level: PresetLevel) -> ResolvedPreset {
        let preset = self.config.presets.for_level(level);
        let Some(info) = self
            .preset_model(preset)
            .or_else(|| self.selected_model_info())
        else {
            return ResolvedPreset {
                level,
                model_key: None,
                model_label: "未选择模型".into(),
                context_window: None,
                thinking: ThinkingLevel::Off,
                thinking_label: "—".into(),
                detail: "请先在设置中添加模型服务商".into(),
            };
        };
        let thinking = preset
            .thinking_level
            .as_deref()
            .and_then(onez_core::config::parse_thinking_level)
            .filter(|level| info.thinking_levels.contains(level))
            .unwrap_or_else(|| {
                onez_core::config::preset_thinking_level(&info.thinking_levels, level)
            });
        let explicit_context = preset
            .context_window
            .as_deref()
            .and_then(|text| onez_core::config::parse_context_window(text).ok().flatten())
            .map(|tokens| {
                onez_core::config::effective_context_window(info.context_window, Some(tokens))
            });
        let context_window = explicit_context.or_else(|| {
            let native = info.context_window;
            if native == 0 {
                return None;
            }
            let stops = onez_core::config::context_window_presets(native);
            let picked = match level {
                PresetLevel::Easy => stops.first().copied(),
                PresetLevel::Middle => {
                    let target = (native / 2).min(128 * 1024);
                    stops
                        .iter()
                        .copied()
                        .min_by_key(|stop| stop.abs_diff(target))
                }
                PresetLevel::High => Some(native),
            };
            picked.map(|tokens| onez_core::config::effective_context_window(native, Some(tokens)))
        });
        let context_label = context_window
            .map(util::format_token_count)
            .unwrap_or_else(|| "默认".into());
        let detail = format!(
            "{} · 上下文 {} · 思考 {}",
            info.id,
            context_label,
            thinking.as_str()
        );
        ResolvedPreset {
            level,
            model_key: Some(info.key()),
            model_label: info.id.clone(),
            context_window,
            thinking,
            thinking_label: thinking.as_str().to_string(),
            detail,
        }
    }

    /// Applies a preset's model/context/thinking to the config and starts a new task.
    pub fn start_with_preset(&mut self, level: PresetLevel) -> bool {
        let resolved = self.resolve_preset(level);
        let Some(key) = resolved.model_key.clone() else {
            self.pending_toast = Some("请先在设置中添加模型服务商".into());
            return false;
        };
        let Some(info) = self
            .catalog
            .iter()
            .find(|model| model.key() == key)
            .cloned()
        else {
            self.pending_toast = Some("预设指定的模型当前不可用".into());
            return false;
        };
        if self.config.selected_model_key().as_deref() != Some(key.as_str()) {
            self.config.select_model(&key);
        }
        self.config
            .set_thinking_level(&info.key(), resolved.thinking);
        if let Some(tokens) = resolved.context_window {
            self.config.set_context_window(&info, tokens);
        }
        self.save_config();
        self.new_task();
        self.focus_composer = true;
        self.pending_toast = Some(format!("{} · {}", level.label(), resolved.detail));
        true
    }

    /// Info of the currently selected model from the live catalog.
    pub fn selected_model_info(&self) -> Option<ModelInfo> {
        let key = self.selected_model_key()?;
        self.catalog
            .iter()
            .find(|m| m.key() == key)
            .or_else(|| self.catalog.iter().find(|m| m.id == key))
            .cloned()
    }

    /// Effective thinking level for a model in the active conversation: the session's own pick
    /// when supported, else the model's declared default.
    pub fn thinking_level_for(&self, info: &ModelInfo) -> ThinkingLevel {
        if let Some(session) = &self.session {
            if !session.model_config.is_empty() {
                return session.model_config.thinking_level_for_model(info);
            }
        }
        self.config.thinking_level_for_model(info)
    }

    /// Saves the thinking level chosen for one model (session-scoped when a session is open).
    pub fn set_model_thinking(&mut self, info: &ModelInfo, level: ThinkingLevel) {
        if self.session.is_some() {
            let key = info.key();
            self.update_session_model_config(|config| config.set_thinking_level(&key, level));
        } else {
            self.config.set_thinking_level(&info.key(), level);
            self.save_config();
        }
    }

    /// Effective context-window budget for a model in the active conversation.
    pub fn context_window_for(&self, info: &ModelInfo) -> u64 {
        if let Some(session) = &self.session {
            if !session.model_config.is_empty() {
                return session.model_config.context_window_for_model(info);
            }
        }
        self.config.context_window_for_model(info)
    }

    /// Saves the context-window budget chosen for one model (session-scoped when a session is
    /// open); applies to context progress and request trimming from the next turn onward.
    pub fn set_model_context_window(&mut self, info: &ModelInfo, tokens: u64) {
        if self.session.is_some() {
            let model = info.clone();
            self.update_session_model_config(|config| config.set_context_window(&model, tokens));
        } else {
            self.config.set_context_window(info, tokens);
            self.save_config();
        }
    }

    /// Catalog entry matching the configured `subagent.review.model`, if any.
    pub fn review_subagent_model_info(&self) -> Option<ModelInfo> {
        let target = self.config.subagent.review.model.as_deref()?.trim();
        if target.is_empty() {
            return None;
        }
        self.catalog
            .iter()
            .find(|model| model.key().eq_ignore_ascii_case(target))
            .or_else(|| {
                self.catalog.iter().find(|model| {
                    model.id.eq_ignore_ascii_case(target) || model.name.eq_ignore_ascii_case(target)
                })
            })
            .cloned()
    }

    /// Sets the fixed model used by `kind: "review"` subagents (`None` inherits the session model).
    pub fn set_review_subagent_model(&mut self, model: Option<String>) {
        let normalized = model
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.config.subagent.review.model = normalized;
        if self.config.subagent.review.model.is_none() {
            self.config.subagent.review.thinking_level = None;
        } else if let Some(info) = self.review_subagent_model_info() {
            let keeps_thinking = self
                .config
                .subagent
                .review
                .thinking_level
                .as_deref()
                .and_then(onez_core::config::parse_thinking_level)
                .is_some_and(|level| info.thinking_levels.contains(&level));
            if !keeps_thinking {
                self.config.subagent.review.thinking_level = None;
            }
        }
        self.save_config();
    }

    /// Sets the thinking level override used by `kind: "review"` subagents (`None` uses default).
    pub fn set_review_subagent_thinking(&mut self, level: Option<ThinkingLevel>) {
        self.config.subagent.review.thinking_level = level.map(|lvl| lvl.as_str().to_string());
        self.save_config();
    }

    /// Writes a named review rule template into the active workspace's `.1z/review.md`.
    pub fn apply_review_rule_template(&mut self, template_id: &str) -> Result<std::path::PathBuf, String> {
        let templates = onez_core::subagent::list_review_rule_templates(&self.paths);
        let template = templates
            .iter()
            .find(|item| item.id == template_id)
            .ok_or_else(|| format!("找不到审查模板：{template_id}"))?;
        let path = onez_core::subagent::apply_review_rule_template(&self.workspace, template)?;
        self.selected_review_template = template.id.clone();
        self.pending_toast = Some(format!("已加载审查模板「{}」到 .1z/review.md", template.title));
        Ok(path)
    }

    /// Removes the active workspace's `.1z/review.md` review rules file.
    pub fn clear_review_rules(&mut self) -> Result<(), String> {
        onez_core::subagent::clear_project_review_rules(&self.workspace)?;
        self.pending_toast = Some("已清除当前项目的代码审查规则".to_string());
        Ok(())
    }

    /// Current context usage of the active session: `(used tokens, model context window)`.
    /// The window is `0` when the selected model does not configure one.
    pub fn context_usage(&self) -> (u64, u64) {
        let replay_thinking = self
            .selected_model_info()
            .map(|model| model.replay_thinking)
            .unwrap_or(false);
        let used = match &self.session {
            Some(session) => {
                let partial = self
                    .runs
                    .get(&session.id)
                    .and_then(|run| run.streaming.as_ref());
                let overhead = if session::active_context_has_usage(&session.messages) {
                    0
                } else {
                    self.context_overhead_tokens()
                };
                session::context_tokens_with_overhead_for(
                    &session.messages,
                    partial,
                    overhead,
                    replay_thinking,
                )
            }
            None => 0,
        };
        let window = self
            .selected_model_info()
            .map(|model| self.context_window_for(&model))
            .unwrap_or(0);
        (used, window)
    }

    /// Context-window usage split into categories, scaled to the same total as [`Self::context_usage`].
    pub fn context_breakdown(&self) -> ContextBreakdown {
        let (used, window) = self.context_usage();
        let model = self
            .selected_model_info()
            .map(|info| info.id)
            .unwrap_or_else(|| self.selected_model_label());
        let workspace = self.workspace.to_string_lossy().to_string();
        let goal = self
            .session
            .as_ref()
            .and_then(|session| session.goal.as_deref());
        let mcp_overrides = self
            .session
            .as_ref()
            .map(|session| session.mcp_overrides.clone())
            .unwrap_or_default();
        let mcp_key: String = mcp_overrides
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let skills_len: usize = self
            .context
            .skills
            .skills
            .iter()
            .map(|skill| skill.name.len() + skill.description.len() + skill.content.len())
            .sum();
        let memory_len =
            self.context.memory.user_files.len() + self.context.memory.project_files.len();
        let files_len: usize = self
            .context
            .context_files
            .iter()
            .map(|file| file.path.as_os_str().len() + file.content.len())
            .sum();
        let mode = self.current_mode();
        let mode_key = self.mode_cache_key();
        let key = format!(
            "{mode_key}|{model}|{workspace}|{goal:?}|{mcp_key}|{}|{skills_len}|{memory_len}|{files_len}|{used}|{window}|{}",
            disabled_skills.join(","),
            self.session.as_ref().map_or(0, |session| session.messages.len()),
        );
        if let Ok(cache) = self.context_breakdown_cache.lock() {
            if let Some((cached_key, breakdown)) = cache.as_ref() {
                if cached_key == &key {
                    return breakdown.clone();
                }
            }
        }
        let static_key = format!(
            "{mode_key}|{model}|{workspace}|{goal:?}|{mcp_key}|{}|{skills_len}|{memory_len}|{files_len}",
            disabled_skills.join(","),
        );
        let parts = match self.context_parts_cache.lock().ok().and_then(|cache| {
            cache
                .as_ref()
                .filter(|(cached, _)| cached == &static_key)
                .map(|(_, parts)| *parts)
        }) {
            Some(parts) => parts,
            None => {
                let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
                let active_mcp = mcp_config.active_servers(&mcp_overrides);
                let role = onez_core::mode::resolve_role(&self.config.role, &self.workspace);
                let prompt = onez_core::agent::system_prompt_tokens_with(
                    &self.paths,
                    &self.workspace,
                    &model,
                    &PromptOptions {
                        mode,
                        role: role.as_deref(),
                        checkpoint: self.checkpoint_section(),
                        mcp_servers: &active_mcp,
                        goal,
                        disabled_skills: &disabled_skills,
                        session_id: "",
                    },
                );
                let tool_defs = onez_core::agent::builtin_tool_schema_tokens_for(
                    &self.paths,
                    &self.workspace,
                    mode,
                );
                let mcp_tokens = if mode.uses_mcp() {
                    prompt.mcp + active_mcp.len() as u64 * 320
                } else {
                    0
                };
                let parts = StaticContextParts {
                    prompt,
                    tool_defs,
                    mcp_tokens,
                };
                if let Ok(mut cache) = self.context_parts_cache.lock() {
                    *cache = Some((static_key, parts));
                }
                parts
            }
        };
        let tool_defs = parts.tool_defs;
        let mcp_tokens = parts.mcp_tokens;
        let prompt = parts.prompt;
        let mut conversation = 0u64;
        let mut tool_outputs = 0u64;
        let mut session_context_tokens = 0u64;
        let replay_thinking = self
            .selected_model_info()
            .map(|model| model.replay_thinking)
            .unwrap_or(false);
        if let Some(session) = &self.session {
            for message in onez_core::compact::active_context_messages(&session.messages) {
                let tokens = session::estimate_message_tokens_with_replay(message, replay_thinking);
                if matches!(message, AgentMessage::ToolResult(_)) {
                    tool_outputs = tool_outputs.saturating_add(tokens);
                } else if onez_core::compact::is_session_context(message) {
                    session_context_tokens = session_context_tokens.saturating_add(tokens);
                } else {
                    conversation = conversation.saturating_add(tokens);
                }
            }
            if let Some(partial) = self
                .runs
                .get(&session.id)
                .and_then(|run| run.streaming.as_ref())
            {
                conversation =
                    conversation.saturating_add(session::estimate_message_tokens_with_replay(
                        &AgentMessage::Assistant(Box::new(partial.clone())),
                        replay_thinking,
                    ));
            }
        }
        let raw = [
            (ContextCategory::SystemPrompt, prompt.base),
            (ContextCategory::ToolDefs, tool_defs),
            (ContextCategory::ToolOutputs, tool_outputs),
            (ContextCategory::Conversation, conversation),
            (
                ContextCategory::SkillsInstructions,
                prompt
                    .skills
                    .saturating_add(prompt.project_instructions)
                    .saturating_add(session_context_tokens),
            ),
            (ContextCategory::Mcp, mcp_tokens),
        ];
        let fixed = prompt
            .base
            .saturating_add(tool_defs)
            .saturating_add(prompt.skills)
            .saturating_add(prompt.project_instructions)
            .saturating_add(session_context_tokens)
            .saturating_add(mcp_tokens);
        let raw_total: u64 = raw.iter().map(|(_, tokens)| *tokens).sum();
        let mut slices: Vec<ContextSlice> = raw
            .iter()
            .map(|(category, tokens)| ContextSlice {
                category: *category,
                tokens: *tokens,
            })
            .collect();
        let set = |slices: &mut Vec<ContextSlice>, category: ContextCategory, tokens: u64| {
            if let Some(slice) = slices.iter_mut().find(|slice| slice.category == category) {
                slice.tokens = tokens;
            }
        };
        if used == 0 {
            for slice in &mut slices {
                slice.tokens = 0;
            }
        } else if used >= fixed && raw_total > 0 {
            let remaining = used.saturating_sub(fixed);
            let message_raw = conversation.saturating_add(tool_outputs);
            let (next_conversation, next_outputs) = if message_raw > 0 {
                let conv = ((conversation as u128 * remaining as u128) / message_raw.max(1) as u128)
                    as u64;
                (conv, remaining.saturating_sub(conv))
            } else {
                (remaining, 0)
            };
            set(
                &mut slices,
                ContextCategory::Conversation,
                next_conversation,
            );
            set(&mut slices, ContextCategory::ToolOutputs, next_outputs);
        } else if raw_total > 0 && raw_total != used {
            let scaled: Vec<u64> = raw
                .iter()
                .map(|(_, tokens)| {
                    ((*tokens as u128 * used as u128) / raw_total.max(1) as u128) as u64
                })
                .collect();
            let scaled_total: u64 = scaled.iter().sum();
            slices = raw
                .iter()
                .zip(scaled)
                .map(|((category, _), tokens)| ContextSlice {
                    category: *category,
                    tokens,
                })
                .collect();
            if let Some(largest) = slices.iter_mut().max_by_key(|slice| slice.tokens) {
                largest.tokens = largest
                    .tokens
                    .saturating_add(used.saturating_sub(scaled_total));
            }
        }
        let breakdown = ContextBreakdown {
            used,
            window,
            slices,
        };
        if let Ok(mut cache) = self.context_breakdown_cache.lock() {
            *cache = Some((key, breakdown.clone()));
        }
        breakdown
    }

    /// Estimated tokens for the fixed per-request prompt parts (system prompt + tool schemas),
    /// used by the fallback context estimate when no provider usage anchor is available yet.
    pub(super) fn context_overhead_tokens(&self) -> u64 {
        let model = self
            .selected_model_info()
            .map(|info| info.id)
            .unwrap_or_else(|| self.selected_model_label());
        let workspace = self.workspace.to_string_lossy().to_string();
        let goal = self
            .session
            .as_ref()
            .and_then(|session| session.goal.as_deref());
        let mcp_overrides = self
            .session
            .as_ref()
            .map(|session| session.mcp_overrides.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let mcp_key: String = mcp_overrides
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        let disabled_skills_key = disabled_skills.join(",");
        let skills_len: usize = self
            .context
            .skills
            .skills
            .iter()
            .map(|skill| skill.name.len() + skill.description.len() + skill.content.len())
            .sum();
        let memory_len = self.context.memory.user_index.len()
            + self.context.memory.project_index.len()
            + self
                .context
                .memory
                .user_files
                .iter()
                .chain(self.context.memory.project_files.iter())
                .map(|file| file.title.len() + file.description.len())
                .sum::<usize>();
        let files_len: usize = self
            .context
            .context_files
            .iter()
            .map(|file| file.path.as_os_str().len() + file.content.len())
            .sum();
        let mode = self.current_mode();
        let mode_key = self.mode_cache_key();
        let key = format!(
            "{mode_key}|{model}|{workspace}|{goal:?}|{mcp_key}|{disabled_skills_key}|{skills_len}|{memory_len}|{files_len}"
        );
        if let Ok(cache) = self.context_overhead_cache.lock() {
            if let Some((cached_key, tokens)) = cache.as_ref() {
                if cached_key == &key {
                    return *tokens;
                }
            }
        }
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let active_mcp = mcp_config.active_servers(&mcp_overrides);
        let role = onez_core::mode::resolve_role(&self.config.role, &self.workspace);
        let tokens = onez_core::agent::estimate_static_overhead_tokens_with(
            &self.paths,
            &self.workspace,
            &model,
            &PromptOptions {
                mode,
                role: role.as_deref(),
                checkpoint: self.checkpoint_section(),
                mcp_servers: &active_mcp,
                goal,
                disabled_skills: &disabled_skills,
                session_id: "",
            },
        );
        if let Ok(mut cache) = self.context_overhead_cache.lock() {
            *cache = Some((key, tokens));
        }
        tokens
    }
}
