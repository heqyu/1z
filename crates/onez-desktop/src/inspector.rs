//! Right inspector panel: Overview, Changes (with inline diff), Trace timeline and Config.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cpui::{Color, CursorIcon, IconName, Place, Rect, Response, Sizing, Style, Theme, Ui};
use onez_core::diff::{self as file_diff, ChangeKind as FileChangeKind, DiffLineKind};
use onez_core::paths::display_path;
use onez_core::session::{self, Session};
use onez_core::trace;
use onez_core::types::{AgentMessage, Content, ToolResultMessage};
use onez_core::util;

use crate::app::{
    content_blocks_text, find_tool_result, ChangesMode, ContextCategory, Page, RightTab, OnezApp,
    RunUi, ToolStatus, TraceFilter,
};
use crate::theme;
use crate::widgets;

pub(crate) const INSPECTOR_MIN_WIDTH: f32 = 260.0;
pub(crate) const INSPECTOR_MAX_WIDTH: f32 = 760.0;
pub(crate) const INSPECTOR_MIN_REST_WIDTH: f32 = 420.0;

/// Default height of the pinned inline Diff preview under the Changes list.
pub(crate) const CHANGES_PREVIEW_HEIGHT: f32 = 230.0;

/// Visible summary of one turn in the Changes list.
#[derive(Clone)]
struct TurnHeaderInfo {
    index: usize,
    prompt: String,
    file_count: usize,
}

/// Cached Changes summary for the current session transcript.
pub(crate) struct ChangesCache {
    session_id: Option<String>,
    message_count: usize,
    live: bool,
    overall: Vec<ChangedFile>,
    turns: Vec<ChangedTurn>,
}

#[derive(Clone)]
struct ChangedTurn {
    index: usize,
    prompt: String,
    files: Vec<ChangedFile>,
}

#[derive(Clone)]
struct ChangedFile {
    path: String,
    added: usize,
    removed: usize,
    kind: FileChangeKind,
    running: bool,
    has_success: bool,
    old: String,
    new: String,
    existed_before: bool,
    existed_after: bool,
    /// Created by tooling during the run (scratch/verification output), hidden by default.
    artifact: bool,
}

impl Default for ChangedFile {
    fn default() -> Self {
        ChangedFile {
            path: String::new(),
            added: 0,
            removed: 0,
            kind: FileChangeKind::Modified,
            running: false,
            has_success: false,
            old: String::new(),
            new: String::new(),
            existed_before: false,
            existed_after: false,
            artifact: false,
        }
    }
}

#[derive(Clone)]
struct TraceTurnView {
    index: usize,
    prompt: String,
    events: Vec<TraceEventView>,
}

#[derive(Clone)]
struct TraceEventView {
    id: String,
    kind: TraceEventKind,
    title: String,
    detail: String,
    body: String,
    failed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TraceEventKind {
    Thinking,
    Tool,
}

impl OnezApp {
    /// Target width of the right inspector, before the window clamps it to leave room for the
    /// conversation.
    pub(crate) fn inspector_target_width(&self) -> f32 {
        let default = match self.right_tab {
            RightTab::Overview => 332.0,
            RightTab::Changes => 388.0,
            RightTab::Trace => 384.0,
            RightTab::Config => 336.0,
            RightTab::Image => 440.0,
        };
        self.inspector_width
            .unwrap_or(default)
            .clamp(INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH)
    }

    pub(crate) fn inspector(&mut self, ui: &mut Ui) {
        self.ensure_changes_cache();
        let t = ui.theme();
        let bg = theme::sidebar_bg(&t);
        let changes_count = self
            .changes_cache
            .as_ref()
            .map(|cache| cache.overall.iter().filter(|file| !file.artifact).count())
            .unwrap_or(0);
        let (trace_total, trace_failures) = self
            .session
            .as_ref()
            .map(|session| trace_counts(session))
            .unwrap_or((0, 0));
        let mut next_tab: Option<RightTab> = None;

        ui.container(Style::column().w_fill().h_fill().bg(bg)).children(|ui| {
            ui.row()
                .w_fill()
                .px(14)
                .pt(12)
                .pb(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("会话信息")
                        .text_size(12.5)
                        .muted()
                        .font_medium();
                    if widgets::icon_button(ui, IconName::Close, "关闭右侧面板") {
                        self.inspector_open = false;
                    }
                });
            ui.row().w_fill().px(8).pb(10).gap(1).items_center().children(|ui| {
                if inspector_tab(ui, "概览", None, 0, self.right_tab == RightTab::Overview) {
                    next_tab = Some(RightTab::Overview);
                }
                if inspector_tab(
                    ui,
                    "变更",
                    Some(changes_count as u32),
                    0,
                    self.right_tab == RightTab::Changes,
                ) {
                    next_tab = Some(RightTab::Changes);
                }
                if inspector_tab(
                    ui,
                    "轨迹",
                    Some(trace_total),
                    trace_failures,
                    self.right_tab == RightTab::Trace,
                ) {
                    next_tab = Some(RightTab::Trace);
                }
                if inspector_tab(ui, "配置", None, 0, self.right_tab == RightTab::Config) {
                    next_tab = Some(RightTab::Config);
                }
                if self.selected_image.is_some()
                    && inspector_tab(ui, "图片", None, 0, self.right_tab == RightTab::Image)
                {
                    next_tab = Some(RightTab::Image);
                }
            });
            ui.container(Style::default().w_fill().h(1).bg(t.border))
                .children(|_| {});
            if self.right_tab == RightTab::Changes {
                ui.column()
                    .fill()
                    .px(14)
                    .py(12)
                    .children(|ui| self.inspector_changes(ui));
            } else if self.right_tab == RightTab::Image {
                ui.column()
                    .fill()
                    .px(14)
                    .py(12)
                    .children(|ui| self.inspector_image(ui));
            } else {
                ui.scroll().fill().px(14).py(12).gap(12).children(|ui| {
                    match self.right_tab {
                        RightTab::Overview => self.inspector_overview(ui),
                        RightTab::Changes | RightTab::Image => {}
                        RightTab::Trace => self.inspector_trace(ui),
                        RightTab::Config => self.inspector_config(ui),
                    }
                });
            }
        });
        if let Some(tab) = next_tab {
            self.right_tab = tab;
        }
    }

    fn inspector_image(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(selected) = self.selected_image.clone() else {
            ui.container(Style::column().w_fill().fill().center()).children(|ui| {
                hint(ui, "在对话中点击图片链接，即可在这里查看原图与详情。");
            });
            return;
        };
        let key = format!("{}:full", selected.key);
        let bitmap = self.cached_image_bitmap(
            &key,
            &selected.content,
            onez_core::image::FULL_PREVIEW_MAX_SIDE,
        );
        // Copies for the system viewer are written beside the app data, keyed by content.
        let open_external = std::cell::Cell::new(false);
        let close_preview = std::cell::Cell::new(false);
        ui.column().w_fill().h_fill().gap(10).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Image)
                    .size(15)
                    .text_color(t.accent);
                ui.text(&selected.label)
                    .text_size(13.5)
                    .font_semibold()
                    .truncate();
                ui.spacer();
                if widgets::icon_button(ui, IconName::ExternalLink, "用系统程序打开") {
                    open_external.set(true);
                }
                if widgets::icon_button(ui, IconName::Close, "关闭图片预览") {
                    close_preview.set(true);
                }
            });
            ui.container(card_style(&t)).children(|ui| {
                let info = selected.info.clone();
                ui.row().w_fill().gap(14).items_start().children(|ui| {
                    ui.column().gap(4).children(|ui| {
                        ui.text("来源").text_size(11.0).muted();
                        ui.text(match selected.source {
                            "user" => "用户发送",
                            "tool" => "工具读取",
                            other => other,
                        })
                        .text_size(12.5)
                        .font_medium();
                    });
                    ui.column().gap(4).children(|ui| {
                        ui.text("格式").text_size(11.0).muted();
                        ui.text(
                            info.as_ref()
                                .map(|info| info.mime_type.clone())
                                .unwrap_or_else(|| selected.content.mime_type.clone()),
                        )
                        .text_size(12.5)
                        .font_medium();
                    });
                    ui.column().gap(4).children(|ui| {
                        ui.text("尺寸").text_size(11.0).muted();
                        ui.text(match &info {
                            Some(info) => format!("{} × {}", info.width, info.height),
                            None => "—".to_string(),
                        })
                        .text_size(12.5)
                        .font_medium();
                    });
                    ui.column().gap(4).children(|ui| {
                        ui.text("原图大小").text_size(11.0).muted();
                        ui.text(match &info {
                            Some(info) => format_image_size(info.byte_len),
                            None => format_image_size(selected.content.data.len() / 4 * 3),
                        })
                        .text_size(12.5)
                        .font_medium();
                    });
                });
            });
            ui.container(
                Style::column()
                    .w_fill()
                    .fill()
                    .bg(theme::code_bg(&t))
                    .border(1, t.border)
                    .rounded(12)
                    .p(8),
            )
            .children(|ui| {
                match &bitmap {
                    Some(bitmap) => {
                        ui.scroll().fill().children(|ui| {
                            let max_w = (ui.available_width() - 16.0).max(120.0);
                            let (w, h) = fit_image_size_in(bitmap.size(), max_w, 720.0);
                            ui.image(bitmap).size(w, h).alt("右侧预览图片");
                        });
                    }
                    None => {
                        hint(ui, "无法解码该图片，可用系统程序打开。");
                    }
                }
            });
            hint(
                ui,
                "预览与系统程序打开的都是原图；发送给模型时会自动压缩为 WebP。",
            );
        });
        if close_preview.get() {
            self.close_image_preview();
        }
        if open_external.get() {
            match self.write_selected_image_file(&selected) {
                Ok(path) => {
                    if let Err(err) = open_with_system(&path.to_string_lossy()) {
                        self.pending_toast = Some(format!("无法打开图片：{err}"));
                    }
                }
                Err(err) => self.pending_toast = Some(err),
            }
        }
    }

    /// Writes the selected original image to a cache file for the system viewer.
    fn write_selected_image_file(
        &self,
        selected: &crate::app::SelectedImage,
    ) -> Result<PathBuf, String> {
        let bytes = onez_core::image::decode_base64(&selected.content.data)?;
        let dir = self.paths.home.join("images");
        fs::create_dir_all(&dir).map_err(|err| format!("无法创建图片缓存目录：{err}"))?;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        selected.key.hash(&mut hasher);
        selected.content.mime_type.hash(&mut hasher);
        let hash = hasher.finish();
        let ext = onez_core::image::extension_for_mime(&selected.content.mime_type);
        let path = dir.join(format!("image-{hash:016x}.{ext}"));
        if !path.exists() {
            fs::write(&path, bytes).map_err(|err| format!("无法写入图片文件：{err}"))?;
        }
        Ok(path)
    }

    fn ensure_changes_cache(&mut self) {
        let session_id = self.session.as_ref().map(|session| session.id.clone());
        let message_count = self
            .session
            .as_ref()
            .map_or(0, |session| session.messages.len());
        let live = self.active_running();
        let stale = self.changes_cache.as_ref().is_none_or(|cache| {
            cache.session_id != session_id
                || cache.message_count != message_count
                || cache.live != live
        });
        if !stale {
            return;
        }
        let (mut overall, mut turns) = collect_changes(
            self.session.as_ref(),
            &self.paths,
            session_id.as_deref(),
            live,
        );
        if !self.rolled_back_paths.is_empty() {
            overall.retain(|file| !self.rolled_back_paths.contains(&file.path));
            for turn in &mut turns {
                turn.files
                    .retain(|file| !self.rolled_back_paths.contains(&file.path));
            }
            turns.retain(|turn| !turn.files.is_empty());
        }
        self.changes_cache = Some(ChangesCache {
            session_id,
            message_count,
            live,
            overall,
            turns,
        });
    }

    // ---- Overview -----------------------------------------------------------------------

    fn inspector_overview(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let breakdown = self.context_breakdown();
        let summary = self
            .session
            .as_ref()
            .map(|session| {
                trace::summarize_session(
                    session,
                    if self.active_running() {
                        Some(util::now_ms())
                    } else {
                        None
                    },
                )
            });
        let changes = self
            .changes_cache
            .as_ref()
            .map(|cache| cache.overall.clone());
        let change_turns = self
            .changes_cache
            .as_ref()
            .map(|cache| cache.turns.clone())
            .unwrap_or_default();
        let skills_count = self.context.skills.skills.len();
        let memory_count = self.context.memory.user_files.len()
            + self.context.memory.project_files.len();
        let instructions_count = self.context.context_files.len();
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let mcp_servers: Vec<(String, bool)> = mcp_config
            .servers
            .iter()
            .filter(|(_, cfg)| {
                cfg.unsupported_reason.is_none()
                    && cfg.builtin_replacement.is_none()
                    && (!cfg.command.trim().is_empty() || !cfg.url.trim().is_empty())
            })
            .map(|(id, cfg)| (id.clone(), cfg.enabled))
            .collect();
        let mcp_enabled = mcp_servers
            .iter()
            .filter(|(id, global)| *global && !disabled_mcps.iter().any(|item| item == id))
            .count();

        let mut action: Option<OverviewAction> = None;

        // Active model card: the model, context budget and thinking level of the current
        // conversation; while idle these are changed from the composer toolbar instead.
        let running = self.active_running();
        let model_info = self.selected_model_info();
        let model_name = model_info
            .as_ref()
            .map(|info| format!("{}/{}", info.provider, info.id))
            .unwrap_or_else(|| {
                if self.selected_model_key().is_some() {
                    self.selected_model_label()
                } else {
                    "未选择模型".to_string()
                }
            });
        let (context_budget, context_limit) = model_info
            .as_ref()
            .map(|info| (self.context_window_for(info), info.context_window))
            .unwrap_or((0, 0));
        let context_text = if context_limit == 0 {
            "未配置".to_string()
        } else if context_budget >= context_limit {
            format!("{}（模型上限）", util::format_token_count(context_budget))
        } else {
            format!(
                "{} / 上限 {}",
                util::format_token_count(context_budget),
                util::format_token_count(context_limit)
            )
        };
        let thinking_text = match &model_info {
            Some(info) if info.supports_thinking() => {
                onez_core::config::thinking_level_label(self.thinking_level_for(info))
            }
            Some(_) => "不支持".to_string(),
            None => "—".to_string(),
        };
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("当前模型").text_size(13.0).font_medium();
                widgets::tag(
                    ui,
                    if running { "运行中" } else { "空闲" },
                    if running { t.accent } else { t.muted_foreground },
                );
            });
            ui.column().w_fill().gap(5).children(|ui| {
                overview_kv(ui, &t, "模型", &model_name);
                overview_kv(ui, &t, "上下文长度", &context_text);
                overview_kv(ui, &t, "思考强度", &thinking_text);
            });
            if running {
                hint(ui, "运行中修改会从下一轮生效；上下文超过阈值时会自动压缩并提示。");
            } else {
                hint(ui, "未运行时可在输入框工具栏修改模型、上下文窗口与思考强度。");
            }
        });

        // Context composition card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("上下文构成").text_size(13.0).font_medium();
                if inspector_link_button(ui, "压缩") {
                    action = Some(OverviewAction::Compact);
                }
            });
            let used_text = util::format_token_count(breakdown.used);
            let window_text = if breakdown.window > 0 {
                format!("/ {} tokens", util::format_token_count(breakdown.window))
            } else {
                "/ 未配置上下文窗口".to_string()
            };
            let fraction = if breakdown.window > 0 {
                (breakdown.used as f64 / breakdown.window as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ui.row().w_fill().items_end().gap(6).children(|ui| {
                ui.text(used_text).text_size(22.0).font_semibold();
                ui.text(window_text).text_size(12.5).muted();
                ui.spacer();
                if breakdown.window > 0 {
                    let percent = util::format_context_percent(breakdown.used, breakdown.window);
                    let color = if fraction >= 0.9 {
                        t.danger
                    } else if fraction >= 0.7 {
                        t.warning
                    } else {
                        t.accent
                    };
                    ui.text(percent).text_size(15.0).font_semibold().text_color(color);
                }
            });
            let order = [
                ContextCategory::ToolOutputs,
                ContextCategory::Conversation,
                ContextCategory::ToolDefs,
                ContextCategory::SkillsInstructions,
                ContextCategory::SystemPrompt,
                ContextCategory::Mcp,
            ];
            let segments: Vec<(f64, Color)> = order
                .iter()
                .filter_map(|category| {
                    let tokens = breakdown.tokens(*category);
                    (tokens > 0).then(|| {
                        let fraction = if breakdown.used > 0 {
                            tokens as f64 / breakdown.used as f64
                        } else {
                            0.0
                        };
                        (fraction, widgets::context_color(&t, *category))
                    })
                })
                .collect();
            segmented_bar(ui, 7.0, &segments);
            let left = [
                (ContextCategory::ToolOutputs, "工具输出"),
                (ContextCategory::ToolDefs, "工具定义"),
                (ContextCategory::SystemPrompt, "基础提示词"),
            ];
            let right = [
                (ContextCategory::Conversation, "对话与思考"),
                (ContextCategory::SkillsInstructions, "技能与项目指令"),
                (ContextCategory::Mcp, "连接器及 MCP"),
            ];
            ui.row().w_fill().gap(10).items_start().children(|ui| {
                for items in [&left[..], &right[..]] {
                    ui.column().w_fill().gap(5).children(|ui| {
                        for (category, label) in items {
                            let tokens = breakdown.tokens(*category);
                            if *category == ContextCategory::Mcp && tokens == 0 {
                                continue;
                            }
                            legend_row(
                                ui,
                                &t,
                                widgets::context_color(&t, *category),
                                label,
                                &util::format_token_count(tokens),
                            );
                        }
                    });
                }
            });
        });

        // Duration / usage card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("耗时").text_size(13.0).font_medium();
                if inspector_link_button(ui, "查看轨迹") {
                    action = Some(OverviewAction::Trace);
                }
            });
            if let Some(summary) = &summary {
                let total = summary.total_ms.max(1);
                let model = summary.model_ms.unwrap_or(0);
                let tool = summary.tool_ms.unwrap_or(0);
                let other = summary.total_ms.saturating_sub(model).saturating_sub(tool);
                ui.text(trace::format_elapsed_ms(summary.total_ms))
                    .text_size(22.0)
                    .font_semibold();
                let segments = [
                    (model as f64 / total as f64, t.success, "模型", model),
                    (tool as f64 / total as f64, t.warning, "工具", tool),
                    (other as f64 / total as f64, t.muted_foreground, "其他", other),
                ];
                segmented_bar(
                    ui,
                    7.0,
                    &segments
                        .iter()
                        .map(|(fraction, color, _, _)| (*fraction, *color))
                        .collect::<Vec<_>>(),
                );
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    for (_, color, label, value) in &segments {
                        ui.row().gap(4).items_center().children(|ui| {
                            dot(ui, *color);
                            ui.text(*label).text_size(11.0).muted();
                            ui.text(trace::format_elapsed_ms(*value))
                                .text_size(11.0)
                                .muted();
                        });
                    }
                });
                hairline(ui, &t);
                ui.row().w_fill().gap(8).items_start().children(|ui| {
                    stat_block(ui, "工具调用", &summary.tool_calls.to_string(), None);
                    stat_block(
                        ui,
                        "失败",
                        &summary.tool_failures.to_string(),
                        (summary.tool_failures > 0).then_some(t.danger),
                    );
                    stat_block(
                        ui,
                        "输出速率",
                        &summary
                            .avg_output_tps
                            .map(trace::format_output_tps)
                            .unwrap_or_else(|| "—".into()),
                        None,
                    );
                });
                ui.row().w_fill().gap(8).items_start().children(|ui| {
                    stat_block(ui, "输入", &util::format_token_count(summary.input_tokens), None);
                    stat_block(ui, "输出", &util::format_token_count(summary.output_tokens), None);
                });
            } else {
                hint(ui, "开始一个任务后，这里会显示耗时与 Token 统计。");
            }
        });

        // Changes summary card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("变更").text_size(13.0).font_medium();
                if inspector_link_button(ui, "查看变更") {
                    action = Some(OverviewAction::Changes);
                }
            });
            if let Some(files) = &changes {
                let visible: Vec<&ChangedFile> = files.iter().filter(|file| !file.artifact).collect();
                let hidden = files.len() - visible.len();
                if visible.is_empty() && hidden == 0 {
                    hint(ui, "本次会话还没有文件变更。");
                } else {
                    let added: usize = visible.iter().map(|file| file.added).sum();
                    let removed: usize = visible.iter().map(|file| file.removed).sum();
                    let latest = change_turns
                        .iter()
                        .rev()
                        .find_map(|turn| {
                            let files: Vec<&ChangedFile> = turn
                                .files
                                .iter()
                                .filter(|file| !file.artifact)
                                .collect();
                            if files.is_empty() {
                                return None;
                            }
                            Some((
                                files.len(),
                                files.iter().map(|file| file.added).sum::<usize>(),
                                files.iter().map(|file| file.removed).sum::<usize>(),
                            ))
                        })
                        .unwrap_or((0, 0, 0));
                    ui.column().w_fill().gap(5).children(|ui| {
                        overview_change_row(ui, &t, "最近轮次", latest.0, latest.1, latest.2);
                        overview_change_row(ui, &t, "整体", visible.len(), added, removed);
                        if hidden > 0 {
                            hint(ui, &format!("已隐藏 {hidden} 个过程产物，可在「变更」中显示。"));
                        }
                    });
                }
            } else {
                hint(ui, "本次会话还没有文件变更。");
            }
        });

        // Configuration summary card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("配置").text_size(13.0).font_medium();
                if inspector_link_button(ui, "查看配置") {
                    action = Some(OverviewAction::Config);
                }
            });
            ui.row().w_fill().gap(8).items_start().children(|ui| {
                stat_block(ui, "技能", &skills_count.to_string(), None);
                stat_block(
                    ui,
                    "MCP 服务",
                    &format!("{mcp_enabled} / {}", mcp_servers.len()),
                    None,
                );
                stat_block(ui, "记忆", &memory_count.to_string(), None);
                stat_block(ui, "项目指令", &instructions_count.to_string(), None);
            });
        });

        match action {
            Some(OverviewAction::Compact) => {
                if self.active_running() {
                    self.pending_toast = Some("当前任务运行中，结束后再压缩上下文".into());
                } else {
                    self.input = "/compact ".into();
                    self.focus_composer = true;
                    self.page = Page::Task;
                }
            }
            Some(OverviewAction::Changes) => self.right_tab = RightTab::Changes,
            Some(OverviewAction::Trace) => self.right_tab = RightTab::Trace,
            Some(OverviewAction::Config) => self.right_tab = RightTab::Config,
            None => {}
        }
    }

    // ---- Changes ------------------------------------------------------------------------

    fn inspector_changes(&mut self, ui: &mut Ui) {
        self.ensure_changes_cache();
        let t = ui.theme();
        let workspace = self.workspace.clone();
        let cache = self.changes_cache.as_ref();
        let overall = cache.map(|cache| cache.overall.clone()).unwrap_or_default();
        let turns = cache.map(|cache| cache.turns.clone()).unwrap_or_default();
        let mut mode = self.changes_mode;
        let show_artifacts = self.show_process_artifacts;

        let all_files: Vec<(String, ChangedFile, Option<usize>)> = match mode {
            ChangesMode::Overall => overall
                .iter()
                .map(|file| (file_key(file, None), file.clone(), None))
                .collect(),
            ChangesMode::ByTurn => turns
                .iter()
                .flat_map(|turn| {
                    turn.files.iter().map(move |file| {
                        (file_key(file, Some(turn.index)), file.clone(), Some(turn.index))
                    })
                })
                .collect(),
        };
        let hidden_count = all_files.iter().filter(|(_, file, _)| file.artifact).count();
        let view_files: Vec<(String, ChangedFile, Option<usize>)> = all_files
            .into_iter()
            .filter(|(_, file, _)| show_artifacts || !file.artifact)
            .collect();
        let added: usize = view_files.iter().map(|(_, file, _)| file.added).sum();
        let removed: usize = view_files.iter().map(|(_, file, _)| file.removed).sum();
        if view_files
            .iter()
            .all(|(key, _, _)| self.changes_preview.as_deref() != Some(key.as_str()))
        {
            self.changes_preview = view_files
                .iter()
                .find(|(_, file, _)| file.has_success)
                .or_else(|| view_files.first())
                .map(|(key, _, _)| key.clone());
        }
        let preview_key = self.changes_preview.clone();
        let previous_rects = self.changes_row_rects.clone();
        let pointer = ui.pointer();
        let mut next_rects: HashMap<String, Rect> = HashMap::new();
        let turn_views: Vec<(TurnHeaderInfo, Vec<(String, ChangedFile, Option<usize>)>)> =
            turns
                .iter()
                .filter_map(|turn| {
                    let files: Vec<(String, ChangedFile, Option<usize>)> = view_files
                        .iter()
                        .filter(|(_, _, turn_index)| *turn_index == Some(turn.index))
                        .cloned()
                        .collect();
                    if files.is_empty() {
                        return None;
                    }
                    Some((
                        TurnHeaderInfo {
                            index: turn.index,
                            prompt: turn.prompt.clone(),
                            file_count: files.len(),
                        },
                        files,
                    ))
                })
                .collect();
        let mut collapsed_turns = self.changes_collapsed_turns.clone();
        let mut toggle_turn: Option<usize> = None;
        // Only the newest turn's changes can be rolled back; earlier turns are treated as
        // accepted history.
        let (latest_turn_index, latest_turn_files): (Option<usize>, Vec<ChangedFile>) =
            match turn_views.last() {
                Some((info, files)) => (
                    Some(info.index),
                    files.iter().map(|(_, file, _)| file.clone()).collect(),
                ),
                None => (None, Vec::new()),
            };
        let latest_turn_paths: HashSet<String> =
            latest_turn_files.iter().map(|file| file.path.clone()).collect();

        let mut set_preview: Option<String> = None;
        let mut rollback_file: Option<ChangedFile> = None;
        let mut rollback_all = false;
        let mut open_diff: Option<(String, Option<usize>)> = None;
        let mut toggle_artifacts = false;

        ui.column().w_fill().h_fill().gap(8).children(|ui| {
            ui.segmented(&mut mode)
                .small()
                .w_fill()
                .aria_label("变更视图")
                .children(|group| {
                    group.item(ChangesMode::ByTurn, "按轮次");
                    group.item(ChangesMode::Overall, "整体");
                });

            // Totals header with batch actions.
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.text(format!("{} 个文件", view_files.len()))
                    .text_size(13.5)
                    .font_semibold();
                if added > 0 || removed > 0 {
                    ui.text(format_args!("+{added}"))
                        .text_size(12.0)
                        .text_color(t.success)
                        .font_medium();
                    ui.text(format_args!("-{removed}"))
                        .text_size(12.0)
                        .text_color(t.danger)
                        .font_medium();
                }
                ui.spacer();
                if inspector_outline_button(
                    ui,
                    "回滚本轮改动",
                    latest_turn_files.iter().all(|file| !file.has_success),
                ) {
                    rollback_all = true;
                }
            });

            if hidden_count > 0 || show_artifacts {
                let label = if show_artifacts {
                    format!("隐藏 {} 个过程产物", if hidden_count > 0 { hidden_count } else { 0 })
                } else {
                    format!("已隐藏 {hidden_count} 个过程产物 · 显示")
                };
                let text = if show_artifacts && hidden_count == 0 {
                    "过程产物已全部显示".to_string()
                } else {
                    label
                };
                ui.row().w_fill().items_center().children(|ui| {
                    if hidden_count > 0 || show_artifacts {
                        if inspector_link_button(ui, &text) {
                            toggle_artifacts = true;
                        }
                    }
                });
            }

            let mut preview_height = self.changes_preview_height;
            let preview_file = preview_key
                .as_ref()
                .and_then(|key| view_files.iter().find(|(candidate, _, _)| candidate == key));
            let preview_can_rollback = preview_file.is_some_and(|(_, file, turn)| match turn {
                Some(turn_index) => latest_turn_index == Some(*turn_index),
                None => latest_turn_paths.contains(&file.path),
            });
            ui.resizable(&mut preview_height)
                .vertical()
                .size_second()
                .min(110.0)
                .max(520.0)
                .min_rest(150.0)
                .first(|ui| {
                    let mut turn_header_rects: Vec<(usize, Rect)> = Vec::new();
                    let (_, scroll) = ui
                        .scroll()
                        .w_fill()
                        .fill()
                        .gap(1)
                        .scrollbar_gutter()
                        .children_with_response(|ui| {
                            if view_files.is_empty() {
                                if hidden_count > 0 {
                                    hint(ui, "本次会话只产生了过程产物，已默认隐藏。");
                                } else {
                                    hint(ui, "本次会话还没有文件变更。智能体写入或编辑文件后会显示在这里。");
                                }
                            }
                            match mode {
                                ChangesMode::ByTurn => {
                                    let mut first_turn = true;
                                    for (info, files) in &turn_views {
                                        if !first_turn {
                                            ui.container(Style::default().w_fill().h(6))
                                                .children(|_| {});
                                        }
                                        first_turn = false;
                                        let collapsed = collapsed_turns.contains(&info.index);
                                        let header =
                                            changes_turn_header(ui, &t, info, collapsed);
                                        turn_header_rects.push((info.index, header.rect()));
                                        if header.clicked() {
                                            toggle_turn = Some(info.index);
                                        }
                                        if collapsed {
                                            continue;
                                        }
                                        let can_rollback = latest_turn_index == Some(info.index);
                                        for (key, file, turn) in files {
                                            let previewed =
                                                preview_key.as_deref() == Some(key.as_str());
                                            let hovered = pointer.is_some_and(|(x, y)| {
                                                previous_rects
                                                    .get(key)
                                                    .is_some_and(|row| row.contains(x, y))
                                            });
                                            let (outcome, rect) = change_row(
                                                ui,
                                                &t,
                                                &workspace,
                                                file,
                                                previewed,
                                                hovered,
                                                can_rollback,
                                            );
                                            next_rects.insert(key.clone(), rect);
                                            match outcome {
                                                ChangeRowOutcome::None => {}
                                                ChangeRowOutcome::Preview => {
                                                    set_preview = Some(key.clone())
                                                }
                                                ChangeRowOutcome::Rollback => {
                                                    rollback_file = Some(file.clone())
                                                }
                                                ChangeRowOutcome::Open => {
                                                    open_diff =
                                                        Some((file.path.clone(), *turn))
                                                }
                                            }
                                        }
                                    }
                                }
                                ChangesMode::Overall => {
                                    for (key, file, turn) in &view_files {
                                        let previewed =
                                            preview_key.as_deref() == Some(key.as_str());
                                        let hovered = pointer.is_some_and(|(x, y)| {
                                            previous_rects
                                                .get(key)
                                                .is_some_and(|row| row.contains(x, y))
                                        });
                                        let can_rollback =
                                            latest_turn_paths.contains(&file.path);
                                        let (outcome, rect) = change_row(
                                            ui,
                                            &t,
                                            &workspace,
                                            file,
                                            previewed,
                                            hovered,
                                            can_rollback,
                                        );
                                        next_rects.insert(key.clone(), rect);
                                        match outcome {
                                            ChangeRowOutcome::None => {}
                                            ChangeRowOutcome::Preview => {
                                                set_preview = Some(key.clone())
                                            }
                                            ChangeRowOutcome::Rollback => {
                                                rollback_file = Some(file.clone())
                                            }
                                            ChangeRowOutcome::Open => {
                                                open_diff = Some((file.path.clone(), *turn))
                                            }
                                        }
                                    }
                                }
                            }
                        });
                    if mode == ChangesMode::ByTurn {
                        if let Some(index) = changes_sticky_turn_overlay(
                            ui,
                            &t,
                            &scroll,
                            &turn_header_rects,
                            &turn_views,
                            &collapsed_turns,
                        ) {
                            toggle_turn = Some(index);
                        }
                    }
                })
                .second(|ui| {
                    // Fixed inline Diff preview region below the scrolling list; its divider is
                    // draggable to resize this region.
                    ui.container(
                        Style::column()
                            .w_fill()
                            .h_fill()
                            .bg(t.surface)
                            .border(1, t.border)
                            .rounded(12)
                            .overflow_hidden(),
                    )
                    .children(|ui| {
                        if let Some((_, file, turn)) = preview_file {
                            let display = workspace_relative(&file.path, &workspace);
                            let (name, _) = split_path(&display);
                            ui.row()
                                .w_fill()
                                .items_center()
                                .gap(6)
                                .px(10)
                                .py(8)
                                .children(|ui| {
                                    ui.text(name).text_size(13.0).font_medium().truncate();
                                    ui.text(format_args!("+{}", file.added))
                                        .text_size(11.5)
                                        .text_color(t.success)
                                        .font_medium();
                                    ui.text(format_args!("-{}", file.removed))
                                        .text_size(11.5)
                                        .text_color(t.danger)
                                        .font_medium();
                                    ui.spacer();
                                    if inspector_outline_button(ui, "在编辑器打开", false) {
                                        open_diff = Some((file.path.clone(), *turn));
                                    }
                                    if preview_can_rollback
                                        && inspector_outline_button(ui, "回滚此文件", false)
                                    {
                                        rollback_file = Some(file.clone());
                                    }
                                });
                            hairline(ui, &t);
                            if file.running && file.old.is_empty() && file.new.is_empty() {
                                ui.container(Style::default().w_fill().px(12).py(10))
                                    .children(|ui| {
                                        hint(ui, "文件正在写入…");
                                    });
                            } else {
                                ui.scroll().w_fill().fill().children(|ui| {
                                    render_inline_diff(ui, &t, &file.old, &file.new);
                                });
                            }
                        } else {
                            ui.container(Style::row().w_fill().fill().center())
                                .children(|ui| {
                                    ui.text("选择上方文件查看内联 Diff")
                                        .text_size(12.0)
                                        .muted();
                                });
                        }
                    });
                });
            self.changes_preview_height = preview_height;
        });

        self.changes_mode = mode;
        self.changes_row_rects = next_rects;
        if let Some(index) = toggle_turn {
            if !collapsed_turns.remove(&index) {
                collapsed_turns.insert(index);
            }
        }
        self.changes_collapsed_turns = collapsed_turns;
        if toggle_artifacts {
            self.show_process_artifacts = !self.show_process_artifacts;
        }
        if let Some(key) = set_preview {
            self.changes_preview = Some(key);
        }
        if let Some(file) = rollback_file {
            match self.rollback_changed_file(&file) {
                Ok(()) => {
                    self.changes_cache = None;
                    self.changes_preview = None;
                    self.pending_toast = Some(format!("已回滚 {}", file_basename(&file.path)));
                }
                Err(err) => self.pending_toast = Some(format!("回滚失败：{err}")),
            }
        }
        if rollback_all {
            let mut errors = Vec::new();
            let mut count = 0usize;
            for file in &latest_turn_files {
                if !file.has_success {
                    continue;
                }
                match self.rollback_changed_file(file) {
                    Ok(()) => count += 1,
                    Err(err) => errors.push(err),
                }
            }
            if errors.is_empty() {
                self.changes_cache = None;
                self.changes_preview = None;
                self.pending_toast = Some(format!("已回滚本轮 {count} 个文件"));
            } else {
                self.pending_toast = Some(format!("部分回滚失败：{}", errors.join("；")));
            }
        }
        if let Some((path, turn)) = open_diff {
            self.open_changes_diff(&path, turn);
        }
    }

    fn rollback_changed_file(&mut self, file: &ChangedFile) -> Result<(), String> {
        let target = resolve_workspace_path(&self.workspace, &file.path);
        if file.existed_before {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| err.to_string())?;
            }
            fs::write(&target, file.old.as_bytes()).map_err(|err| err.to_string())?;
        } else if target.exists() {
            fs::remove_file(&target).map_err(|err| err.to_string())?;
        }
        self.rolled_back_paths.insert(file.path.clone());
        Ok(())
    }

    fn open_changes_diff(&mut self, path: &str, turn: Option<usize>) {
        match self.write_diff_files(path, turn) {
            Ok((old_path, new_path, diff_path)) => {
                if let Err(err) =
                    launch_diff(&self.config.diff_command, &old_path, &new_path, &diff_path)
                {
                    self.pending_toast = Some(format!("无法打开 Diff：{err}"));
                }
            }
            Err(err) => self.pending_toast = Some(format!("无法生成 Diff：{err}")),
        }
    }

    fn write_diff_files(
        &self,
        path: &str,
        turn: Option<usize>,
    ) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "当前没有会话".to_string())?;
        let mut first_old: Option<String> = None;
        let mut last_new: Option<String> = None;
        let mut current_turn = 0usize;
        for (index, message) in session.messages.iter().enumerate() {
            if matches!(message, AgentMessage::User(_)) {
                current_turn += 1;
                continue;
            }
            let AgentMessage::Assistant(assistant) = message else {
                continue;
            };
            if turn.is_some_and(|selected| selected != current_turn) {
                continue;
            }
            for block in &assistant.content {
                let Content::ToolCall(call) = block else {
                    continue;
                };
                if !matches!(call.name.as_str(), "write" | "edit") {
                    continue;
                }
                let Some(call_path) = call.arguments.get("path").and_then(|value| value.as_str())
                else {
                    continue;
                };
                if call_path != path {
                    continue;
                }
                let result = find_tool_result(&session.messages, index + 1, &call.id);
                if result.is_some_and(|result| result.is_error) {
                    continue;
                }
                let snapshot = file_diff::load_snapshot(&self.paths, &session.id, &call.id)
                    .unwrap_or_else(|| file_diff::fallback_snapshot(&call.name, &call.arguments));
                if first_old.is_none() {
                    first_old = Some(snapshot.old);
                }
                last_new = Some(snapshot.new);
            }
        }
        let old = first_old.ok_or_else(|| "没有可打开的变更".to_string())?;
        let new = last_new.unwrap_or_default();
        let dir = file_diff::open_dir(&self.paths, &session.id, path);
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let old_path = dir.join("old.txt");
        let new_path = dir.join("new.txt");
        let diff_path = dir.join("change.diff");
        fs::write(&old_path, &old).map_err(|err| err.to_string())?;
        fs::write(&new_path, &new).map_err(|err| err.to_string())?;
        fs::write(&diff_path, file_diff::unified_patch(path, &old, &new))
            .map_err(|err| err.to_string())?;
        Ok((old_path, new_path, diff_path))
    }

    // ---- Trace --------------------------------------------------------------------------

    fn inspector_trace(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(session) = self.session.clone() else {
            hint(ui, "开始一个任务后，这里会显示本次会话的耗时、Token 与工具调用等轨迹。");
            return;
        };
        let live = self.active_running();
        let summary = trace::summarize_session(&session, if live { Some(util::now_ms()) } else { None });
        let run = self.runs.get(&session.id);
        let timeline = build_trace_timeline(&session, run);
        let total_events: usize = timeline.iter().map(|turn| turn.events.len()).sum();
        let thinking_count = timeline
            .iter()
            .flat_map(|turn| turn.events.iter())
            .filter(|event| event.kind == TraceEventKind::Thinking)
            .count();
        let tool_count = total_events.saturating_sub(thinking_count);
        let failure_count = timeline
            .iter()
            .flat_map(|turn| turn.events.iter())
            .filter(|event| event.failed)
            .count();

        let mut filter = self.trace_filter;
        let mut query = self.trace_query.clone();
        let mut expanded = self.trace_expanded.clone();
        let mut turn_open = self.trace_turn_open.clone();
        let mut toggle_event: Option<String> = None;
        let mut toggle_turn: Option<(usize, bool)> = None;

        // Summary panel.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(trace::format_elapsed_ms(summary.total_ms))
                    .text_size(18.0)
                    .font_semibold();
                ui.text(format!(
                    "开始于 {} · 共 {} 轮",
                    trace::format_started_at(summary.started_at),
                    summary.turns
                ))
                .text_size(11.5)
                .muted()
                .truncate();
            });
            let total = summary.total_ms.max(1);
            let model = summary.model_ms.unwrap_or(0);
            let tool = summary.tool_ms.unwrap_or(0);
            let other = summary.total_ms.saturating_sub(model).saturating_sub(tool);
            let segments = [
                (model as f64 / total as f64, t.success, "模型", model),
                (tool as f64 / total as f64, t.warning, "工具", tool),
                (other as f64 / total as f64, t.muted_foreground, "其他", other),
            ];
            segmented_bar(
                ui,
                7.0,
                &segments
                    .iter()
                    .map(|(fraction, color, _, _)| (*fraction, *color))
                    .collect::<Vec<_>>(),
            );
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                for (_, color, label, value) in &segments {
                    ui.row().gap(4).items_center().children(|ui| {
                        dot(ui, *color);
                        ui.text(*label).text_size(11.0).muted();
                        ui.text(trace::format_elapsed_ms(*value))
                            .text_size(11.0)
                            .muted();
                    });
                }
            });
            hairline(ui, &t);
            ui.row().w_fill().gap(6).items_start().children(|ui| {
                stat_block(
                    ui,
                    "首字延迟",
                    &summary
                        .first_token_ms
                        .map(trace::format_elapsed_ms)
                        .unwrap_or_else(|| "—".into()),
                    None,
                );
                stat_block(
                    ui,
                    "输出速率",
                    &summary
                        .avg_output_tps
                        .map(trace::format_output_tps)
                        .unwrap_or_else(|| "—".into()),
                    None,
                );
                stat_block(ui, "模型调用", &format!("{} 次", summary.model_calls), None);
            });
            ui.row().w_fill().gap(6).items_start().children(|ui| {
                stat_block(
                    ui,
                    "输入",
                    &util::format_token_count(summary.input_tokens),
                    None,
                );
                stat_block(
                    ui,
                    "输出",
                    &util::format_token_count(summary.output_tokens),
                    None,
                );
                stat_block(ui, "工具调用", &format!("{} 次", summary.tool_calls), None);
            });
        });

        // Filter chips + search.
        ui.row().w_fill().items_center().gap(4).children(|ui| {
            if filter_chip(ui, "全部", total_events as u32, filter == TraceFilter::All, false) {
                filter = TraceFilter::All;
            }
            if filter_chip(
                ui,
                "思考",
                thinking_count as u32,
                filter == TraceFilter::Thinking,
                false,
            ) {
                filter = TraceFilter::Thinking;
            }
            if filter_chip(
                ui,
                "工具",
                tool_count as u32,
                filter == TraceFilter::Tool,
                false,
            ) {
                filter = TraceFilter::Tool;
            }
            if filter_chip(
                ui,
                "失败",
                failure_count as u32,
                filter == TraceFilter::Failed,
                failure_count > 0,
            ) {
                filter = TraceFilter::Failed;
            }
            ui.spacer();
            ui.text_input(&mut query)
                .small()
                .placeholder("搜索")
                .aria_label("搜索轨迹")
                .icon(IconName::Search)
                .w(110.0);
        });

        let needle = query.trim().to_lowercase();
        let visible_ids: Vec<String> = timeline
            .iter()
            .flat_map(|turn| turn.events.iter())
            .filter(|event| trace_event_matches(event, &turn_prompt(&timeline, event, &session), filter, &needle))
            .map(|event| event.id.clone())
            .collect();
        let latest_visible_turn = timeline
            .iter()
            .filter(|turn| {
                turn.events
                    .iter()
                    .any(|event| trace_event_matches(event, &turn.prompt, filter, &needle))
            })
            .map(|turn| turn.index)
            .max();
        let all_expanded = !visible_ids.is_empty()
            && visible_ids.iter().all(|id| expanded.contains(id));
        if !visible_ids.is_empty() {
            ui.row().w_fill().items_center().justify_end().children(|ui| {
                if inspector_ghost_button(
                    ui,
                    if all_expanded { "全部收起" } else { "全部展开" },
                ) {
                    if all_expanded {
                        for id in &visible_ids {
                            expanded.remove(id);
                        }
                    } else {
                        for id in &visible_ids {
                            expanded.insert(id.clone());
                        }
                    }
                }
            });
        }

        let mut shown = 0usize;
        let mut ordered_turns: Vec<&TraceTurnView> = timeline.iter().collect();
        ordered_turns.sort_by(|a, b| b.index.cmp(&a.index));
        for turn in ordered_turns {
            let events: Vec<&TraceEventView> = turn
                .events
                .iter()
                .filter(|event| {
                    trace_event_matches(event, &turn.prompt, filter, &needle)
                })
                .collect();
            if events.is_empty() {
                continue;
            }
            shown += events.len();
            let open = turn_open
                .get(&turn.index)
                .copied()
                .unwrap_or(Some(turn.index) == latest_visible_turn);
            ui.column().w_fill().gap(4).children(|ui| {
                let (_, header) = ui
                    .container(
                        Style::row()
                            .w_fill()
                            .h(28)
                            .px(4)
                            .gap(6)
                            .items_center()
                            .rounded(7)
                            .bg(theme::transparent()),
                    )
                    .hover(|s| s.bg(t.muted))
                    .children_with_response(|ui| {
                        ui.icon(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(13)
                        .text_color(t.muted_foreground);
                        ui.text(format!("第 {} 轮", turn.index))
                            .text_size(12.0)
                            .font_semibold();
                        ui.text(util::truncate_chars(
                            &turn.prompt.split_whitespace().collect::<Vec<_>>().join(" "),
                            42,
                        ))
                        .text_size(12.0)
                        .muted()
                        .w_fill()
                        .truncate();
                        let turn_calls = turn
                            .events
                            .iter()
                            .filter(|event| event.kind == TraceEventKind::Tool)
                            .count();
                        ui.text(format!("{} 次调用", turn_calls))
                            .text_size(11.0)
                            .muted();
                        ui.text(format!("{} 个事件", events.len()))
                            .text_size(11.0)
                            .muted();
                    });
                if header.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&header, if open { "收起本轮" } else { "展开本轮" });
                if header.clicked() {
                    toggle_turn = Some((turn.index, !open));
                }
                if !open {
                    return;
                }
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(2)
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(6)
                        .py(6),
                )
                .children(|ui| {
                    for event in events {
                        let open = expanded.contains(&event.id);
                        let clicked = trace_event_row(ui, &t, event, open);
                        if clicked {
                            toggle_event = Some(event.id.clone());
                        }
                        if open {
                            trace_event_body(ui, &t, event);
                        }
                    }
                });
            });
        }
        if shown == 0 {
            if total_events == 0 {
                hint(ui, "本次会话还没有运行轨迹。发送消息后会在这里记录思考、工具调用与输出。");
            } else {
                hint(ui, "没有匹配的轨迹事件。");
            }
        }
        if !summary.recorded && total_events > 0 {
            hint(
                ui,
                "该会话创建于轨迹计时启用前：这里还原了对话记录中的思考与工具事件，模型/工具耗时将在新对话中记录。",
            );
        }

        self.trace_filter = filter;
        self.trace_query = query;
        if let Some(id) = toggle_event {
            if !expanded.remove(&id) {
                expanded.insert(id);
            }
        }
        if let Some((index, open)) = toggle_turn {
            turn_open.insert(index, open);
        }
        self.trace_expanded = expanded;
        self.trace_turn_open = turn_open;
    }

    // ---- Config -------------------------------------------------------------------------

    fn inspector_config(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let model = self
            .selected_model_info()
            .map(|m| m.id)
            .unwrap_or_else(|| "未选择模型".to_string());
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let active_mcp = mcp_config.active_servers(&disabled_mcps);
        let mcp_error = mcp_config.error.clone();
        let mcp_servers: Vec<(String, bool)> = mcp_config
            .servers
            .iter()
            .filter(|(_, cfg)| {
                cfg.unsupported_reason.is_none()
                    && cfg.builtin_replacement.is_none()
                    && (!cfg.command.trim().is_empty() || !cfg.url.trim().is_empty())
            })
            .map(|(id, cfg)| (id.clone(), cfg.enabled))
            .collect();
        let goal = self.session.as_ref().and_then(|session| session.goal.clone());
        let has_session = self.session.is_some();
        let skills = self.context.skills.skills.clone();
        let user_entries = self.context.memory.user_files.clone();
        let project_entries = self.context.memory.project_files.clone();
        let context_files = self.context.context_files.clone();
        let session_id = self.session.as_ref().map(|session| session.id.clone());
        let prompt = onez_core::agent::assemble_system_prompt_for_session(
            &self.paths,
            &self.workspace,
            &model,
            &active_mcp,
            goal.as_deref(),
            &disabled_skills,
            session_id.as_deref().unwrap_or(""),
        );
        let prompt_tokens = util::estimate_tokens(&prompt);
        let sections = split_prompt_sections(&prompt);
        let mut expanded_sections = self.prompt_sections_expanded.clone();

        let mut goto: Option<Page> = None;
        let mut draft: Option<String> = None;
        let mut toggle_skill: Option<(String, bool)> = None;
        let mut toggle_mcp: Option<(String, bool)> = None;
        let mut open_file: Option<PathBuf> = None;
        let mut toggle_section: Option<String> = None;

        // Session goal card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("会话目标").text_size(13.0).font_medium();
                if inspector_link_button(ui, "设置") {
                    draft = Some("/goal ".to_string());
                }
            });
            if let Some(goal) = &goal {
                ui.text(goal).text_size(13.0).line_height(20.0).w_fill().selectable();
                hint(ui, "本轮回复完成后自动清除；可在输入框使用 /goal <目标> 修改，/goal clear 清除。");
            } else {
                hint(
                    ui,
                    "未设置。设置后会写入之后每一轮的系统提示词，也可以在输入框用 /goal 设置。",
                );
            }
        });

        // Skills card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text(format!("技能 {}", skills.len())).text_size(13.0).font_medium();
                if inspector_link_button(ui, "管理") {
                    goto = Some(Page::Skills);
                }
            });
            if skills.is_empty() {
                hint(ui, "还没有技能。到「技能」页创建或链接，或在输入框输入 / 调用。");
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for skill in skills.iter().take(12) {
                        let mut enabled = !disabled_skills.iter().any(|item| item == &skill.name);
                        ui.row().w_fill().items_center().gap(7).children(|ui| {
                            ui.icon(IconName::Sparkle).size(13).text_color(t.accent);
                            ui.text(&skill.name)
                                .text_size(12.5)
                                .w_fill()
                                .truncate();
                            widgets::tag(ui, skill.scope.label(), t.muted_foreground);
                            if ui
                                .switch(&mut enabled, "")
                                .aria_label(format!("在本会话启用技能 {}", skill.name))
                                .disabled(!has_session)
                                .changed()
                            {
                                toggle_skill = Some((skill.name.clone(), enabled));
                            }
                        });
                    }
                });
                if skills.len() > 12 {
                    hint(ui, &format!("还有 {} 个技能", skills.len() - 12));
                }
            }
        });

        // MCP card.
        ui.container(card_style(&t)).children(|ui| {
            let enabled_count = mcp_servers
                .iter()
                .filter(|(id, global)| *global && !disabled_mcps.iter().any(|item| item == id))
                .count();
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text(format!("MCP 服务 {enabled_count} / {}", mcp_servers.len()))
                    .text_size(13.0)
                    .font_medium();
                if inspector_link_button(ui, "管理") {
                    goto = Some(Page::Settings);
                }
            });
            if let Some(err) = &mcp_error {
                hint(ui, &format!("MCP 配置读取失败：{err}"));
            } else if mcp_servers.is_empty() {
                hint(ui, "还没有可用的 MCP 服务。到「设置 → MCP 服务」配置。");
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for (id, global_enabled) in &mcp_servers {
                        let mut enabled = !disabled_mcps.iter().any(|item| item == id);
                        ui.row().w_fill().items_center().gap(7).children(|ui| {
                            ui.icon(IconName::Server).size(13).text_color(t.accent);
                            ui.text(id).text_size(12.5).w_fill().truncate();
                            if !*global_enabled {
                                widgets::tag(ui, "全局已停用", t.muted_foreground);
                                let mut off = false;
                                ui.switch(&mut off, "")
                                    .aria_label(format!("在本会话启用 {id}"))
                                    .disabled(true);
                            } else if ui
                                .switch(&mut enabled, "")
                                .aria_label(format!("在本会话启用 {id}"))
                                .disabled(!has_session)
                                .changed()
                            {
                                toggle_mcp = Some((id.clone(), enabled));
                            }
                        });
                    }
                });
            }
            if !has_session && !mcp_servers.is_empty() {
                hint(ui, "发送消息创建会话后可在此按会话禁用 MCP。");
            }
        });

        // Project instructions card.
        ui.container(card_style(&t)).children(|ui| {
            ui.text(format!("项目指令 {}", context_files.len()))
                .text_size(13.0)
                .font_medium();
            if context_files.is_empty() {
                hint(ui, "未发现 AGENTS.md / CLAUDE.md。");
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for file in &context_files {
                        ui.row().w_fill().items_center().gap(7).children(|ui| {
                            ui.icon(IconName::FileText)
                                .size(13)
                                .text_color(t.muted_foreground);
                            ui.text(util::truncate_chars(&file.title, 30))
                                .text_size(12.5)
                                .w_fill()
                                .truncate();
                            if inspector_ghost_button(ui, "打开") {
                                open_file = Some(file.path.clone());
                            }
                        });
                    }
                });
            }
        });

        // Memory card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text(format!(
                    "记忆 {}",
                    user_entries.len() + project_entries.len()
                ))
                .text_size(13.0)
                .font_medium();
                if inspector_link_button(ui, "管理") {
                    goto = Some(Page::Memory);
                }
            });
            if user_entries.is_empty() && project_entries.is_empty() {
                hint(
                    ui,
                    "还没有记忆。对智能体说“记住…”，或在记忆页添加主题文件。",
                );
            } else {
                ui.text(format!(
                    "用户记忆 {} 个文件 · 项目记忆 {} 个文件",
                    user_entries.len(),
                    project_entries.len()
                ))
                .text_size(12.0)
                .muted();
                for entry in user_entries
                    .iter()
                    .chain(project_entries.iter())
                    .take(2)
                {
                    let label = if entry.description.is_empty() {
                        entry.title.clone()
                    } else {
                        format!("{} — {}", entry.title, entry.description)
                    };
                    ui.text(format!("• {}", util::truncate_chars(&label, 72)))
                        .text_size(12.0)
                        .muted()
                        .line_clamp(2);
                }
            }
        });

        // System prompt card with collapsible sections.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.text("系统提示词").text_size(13.0).font_medium();
                ui.text(format!("· 约 {} tokens", util::format_token_count(prompt_tokens)))
                    .text_size(11.5)
                    .muted();
                ui.spacer();
                if inspector_link_button(ui, "复制全文") {
                    ui.copy_text(&prompt);
                    ui.toast("已复制系统提示词");
                }
            });
            ui.column().w_fill().gap(2).children(|ui| {
                for (title, body) in &sections {
                    let key = title.clone();
                    let open = expanded_sections.contains(&key);
                    let clicked = prompt_section_row(
                        ui,
                        &t,
                        title,
                        if title == "Environment" {
                            Some(display_path(&self.workspace))
                        } else {
                            None
                        },
                        open,
                    );
                    if clicked {
                        toggle_section = Some(key);
                    }
                    if open {
                        ui.container(Style::column().w_fill().pl(20).pr(6).pb(6))
                            .children(|ui| {
                                ui.text(body)
                                    .mono()
                                    .text_size(11.5)
                                    .line_height(18.0)
                                    .muted()
                                    .selectable()
                                    .w_fill();
                            });
                    }
                }
            });
            hint(
                ui,
                "每次运行都会重新读取提示词模板、技能、记忆与项目指令；这里的组装结果与下一次运行一致。",
            );
            hint(
                ui,
                "此处的系统提示词为完整组装结果（含基础提示词、技能、项目指令与 MCP）；上下文用量里的「基础提示词」只统计模板/环境/目标等基础部分。",
            );
        });

        if let Some(page) = goto {
            self.navigate(page);
        }
        if let Some(text) = draft {
            self.input = text;
            self.focus_composer = true;
            self.page = Page::Task;
        }
        if let Some((name, enabled)) = toggle_skill {
            self.set_session_skill_enabled(&name, enabled);
        }
        if let Some((id, enabled)) = toggle_mcp {
            self.set_session_mcp_enabled(&id, enabled);
        }
        if let Some(path) = open_file {
            if let Err(err) = open_with_system(&path.to_string_lossy()) {
                self.pending_toast = Some(format!("无法打开文件：{err}"));
            }
        }
        if let Some(section) = toggle_section {
            if !expanded_sections.remove(&section) {
                expanded_sections.insert(section);
            }
            self.prompt_sections_expanded = expanded_sections;
        }
    }
}

// ---- shared inspector widgets -----------------------------------------------------------

enum OverviewAction {
    Compact,
    Changes,
    Trace,
    Config,
}

enum ChangeRowOutcome {
    None,
    Preview,
    Rollback,
    Open,
}

fn card_style(t: &Theme) -> Style {
    Style::column()
        .w_fill()
        .gap(9)
        .bg(t.surface)
        .border(1, t.border)
        .rounded(12)
        .px(12)
        .py(11)
}

fn hairline(ui: &mut Ui, t: &Theme) {
    ui.container(Style::default().w_fill().h(1).bg(t.border))
        .children(|_| {});
}

fn dot(ui: &mut Ui, color: Color) {
    ui.container(Style::row().w(7).h(7).rounded(4).bg(color))
        .children(|_| {});
}

fn overview_kv(ui: &mut Ui, t: &Theme, label: &str, value: &str) {
    ui.row().w_fill().items_start().gap(8).children(|ui| {
        ui.text(label)
            .text_size(12.0)
            .text_color(t.muted_foreground)
            .w(68.0);
        ui.text(value)
            .text_size(12.5)
            .text_color(t.foreground)
            .w_fill()
            .truncate();
    });
}

fn legend_row(ui: &mut Ui, _t: &Theme, color: Color, label: &str, value: &str) {
    ui.row().w_fill().items_center().gap(5).children(|ui| {
        dot(ui, color);
        ui.text(label).text_size(11.5).muted();
        ui.spacer();
        ui.text(value).text_size(11.5).muted();
    });
}

fn stat_block(ui: &mut Ui, label: &str, value: &str, color: Option<Color>) {
    ui.column().w_fill().gap(2).children(|ui| {
        ui.text(label).text_size(11.0).muted().truncate();
        let mut text = ui.text(value).text_size(15.0).font_semibold();
        if let Some(color) = color {
            text = text.text_color(color);
        }
        text.truncate();
    });
}

fn overview_change_row(
    ui: &mut Ui,
    t: &Theme,
    label: &str,
    count: usize,
    added: usize,
    removed: usize,
) {
    ui.row().w_fill().items_center().gap(6).children(|ui| {
        ui.text(label).text_size(11.5).muted().w(58.0);
        ui.text(format!("{count} 个文件"))
            .text_size(13.0)
            .font_semibold();
        ui.spacer();
        ui.text(format_args!("+{added}"))
            .text_size(12.0)
            .text_color(t.success)
            .font_medium();
        ui.text(format_args!("-{removed}"))
            .text_size(12.0)
            .text_color(t.danger)
            .font_medium();
    });
}

fn segmented_bar(ui: &mut Ui, height: f32, segments: &[(f64, Color)]) {
    let active: Vec<(f64, Color)> = segments
        .iter()
        .copied()
        .filter(|(fraction, _)| *fraction > 0.0)
        .collect();
    ui.canvas(Sizing::FILL, height).paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.0 {
            return;
        }
        let t = p.theme();
        p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, t.muted);
        if active.is_empty() {
            return;
        }
        let gap = if active.len() > 1 { 2.0 } else { 0.0 };
        let mut x = 0.0f32;
        let remaining: f64 = active.iter().map(|(fraction, _)| *fraction).sum();
        for (index, (fraction, color)) in active.iter().enumerate() {
            let weight = if remaining > 0.0 {
                *fraction / remaining
            } else {
                0.0
            };
            let mut width = (weight * w as f64) as f32;
            if index + 1 == active.len() {
                width = (w - x).max(0.0);
            }
            if width <= 0.0 {
                continue;
            }
            let drawn = (width - gap).max(1.0);
            p.rounded(Rect::new(x, 0.0, drawn, h), h / 2.0, *color);
            x += width;
        }
    });
}

fn hint(ui: &mut Ui, text: &str) {
    ui.text(text)
        .text_size(12.0)
        .muted()
        .line_height(19.0)
        .w_fill();
}

/// Human-readable image byte size for the inspector details: `512 B`, `1.2 KB`, `3.4 MB`.
fn format_image_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

/// Fits `(width, height)` within `max_w` × `max_h`, scaling up small images to `max_w` when
/// `allow_upscale` is true so the inspector preview stays readable.
fn fit_image_size_in((width, height): (u32, u32), max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (max_w.min(64.0), max_h.min(64.0));
    }
    let scale = (max_w / width as f32).min(max_h / height as f32);
    (
        (width as f32 * scale).max(1.0),
        (height as f32 * scale).max(1.0),
    )
}

/// Right-panel text action: ghost button with hover/pressed feedback and a pointer cursor.
fn inspector_link_button(ui: &mut Ui, label: &str) -> bool {
    inspector_ghost_button(ui, label)
}

fn inspector_ghost_button(ui: &mut Ui, label: &str) -> bool {
    let resp = ui.button(label).ghost().small().response();
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn inspector_outline_button(ui: &mut Ui, label: &str, disabled: bool) -> bool {
    let resp = ui
        .button(label)
        .outline()
        .small()
        .disabled(disabled)
        .response();
    if resp.hovered() && !disabled {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn inspector_tab(
    ui: &mut Ui,
    label: &str,
    count: Option<u32>,
    failures: u32,
    selected: bool,
) -> bool {
    let t = ui.theme();
    let base = Style::row()
        .h(28)
        .px(8)
        .gap(5)
        .items_center()
        .rounded(8)
        .bg(if selected {
            t.foreground
        } else {
            theme::transparent()
        });
    let (_, resp) = ui
        .container(base)
        .hover(|s| {
            if selected {
                s
            } else {
                s.bg(t.muted)
            }
        })
        .active(|s| {
            if selected {
                s
            } else {
                s.bg(t.border)
            }
        })
        .children_with_response(|ui| {
            let color = if selected { t.background } else { t.muted_foreground };
            ui.text(label)
                .text_size(12.5)
                .font_medium()
                .text_color(color);
            if let Some(count) = count {
                if count > 0 {
                    ui.text(format_args!("{count}"))
                        .text_size(11.0)
                        .text_color(if selected {
                            t.background.mix(t.foreground, 0.25)
                        } else {
                            t.muted_foreground
                        });
                }
            }
            if failures > 0 {
                ui.container(
                    Style::row()
                        .h(18)
                        .px(5)
                        .items_center()
                        .rounded(5)
                        .bg(theme::soft(&t, t.danger)),
                )
                .children(|ui| {
                    ui.text(format!("{failures} 失败"))
                        .text_size(10.5)
                        .text_color(t.danger)
                        .font_medium();
                });
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn changes_turn_header(
    ui: &mut Ui,
    t: &Theme,
    info: &TurnHeaderInfo,
    collapsed: bool,
) -> Response {
    let title = if info.index == 0 {
        "会话".to_string()
    } else {
        format!("第 {} 轮", info.index)
    };
    let prompt = info.prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .h(30)
                .px(8)
                .gap(6)
                .items_center()
                .rounded(8)
                .bg(theme::soft(t, t.accent))
                .border(1, t.accent.mix(t.surface, 0.76)),
        )
        .hover(|s| s.bg(theme::softer(t, t.accent)))
        .active(|s| s.bg(t.accent.mix(t.surface, 0.66)))
        .children_with_response(|ui| {
            ui.icon(if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .size(13)
            .text_color(t.muted_foreground);
            ui.text(title)
                .text_size(12.5)
                .font_semibold()
                .truncate()
                .layout_priority(1.0);
            if prompt.is_empty() {
                ui.spacer();
            } else {
                ui.text(util::truncate_chars(&prompt, 36))
                    .text_size(11.5)
                    .muted()
                    .w_fill()
                    .truncate();
            }
            ui.text(format!("{} 个文件", info.file_count))
                .text_size(10.5)
                .muted();
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, if collapsed { "展开本轮" } else { "收起本轮" });
    resp
}

/// Pins the header of the turn currently scrolled past at the top of the Changes list.
fn changes_sticky_turn_overlay(
    ui: &mut Ui,
    t: &Theme,
    scroll: &Response,
    headers: &[(usize, Rect)],
    turn_views: &[(TurnHeaderInfo, Vec<(String, ChangedFile, Option<usize>)>)],
    collapsed_turns: &HashSet<usize>,
) -> Option<usize> {
    if headers.is_empty() {
        return None;
    }
    let viewport = scroll.rect();
    if viewport.w <= 0.0 || viewport.h <= 0.0 {
        return None;
    }
    if ui.scroll_offset(scroll) <= 0.5 {
        return None;
    }
    let active = headers
        .iter()
        .filter(|(_, rect)| rect.w > 0.0 && rect.y <= viewport.y + 0.5)
        .max_by(|a, b| a.1.y.total_cmp(&b.1.y))?;
    if active.1.y >= viewport.y - 0.5 {
        return None;
    }
    let (index, rect) = *active;
    let info = turn_views
        .iter()
        .find(|(info, _)| info.index == index)
        .map(|(info, _)| info)?;
    let collapsed = collapsed_turns.contains(&index);
    let bg = theme::sidebar_bg(t);
    let mut clicked = false;
    ui.overlay(Place::At(rect.x, viewport.y - 1.0))
        .w(rect.w)
        .h(rect.h.max(30.0) + 2.0)
        .bg(bg)
        .children(|ui| {
            if changes_turn_header(ui, t, info, collapsed).clicked() {
                clicked = true;
            }
        });
    clicked.then_some(index)
}

#[allow(clippy::too_many_arguments)]
fn change_row(
    ui: &mut Ui,
    t: &Theme,
    workspace: &Path,
    file: &ChangedFile,
    previewed: bool,
    hovered: bool,
    can_rollback: bool,
) -> (ChangeRowOutcome, Rect) {
    let display = workspace_relative(&file.path, workspace);
    let (name, dir) = split_path(&display);
    let display = display.replace('\\', "/");
    let clickable = file.has_success;
    let bg = if previewed {
        theme::soft(t, t.accent)
    } else {
        theme::transparent()
    };
    let mut rollback_clicked = false;
    let mut open_clicked = false;
    let (_, row) = ui
        .container(
            Style::row()
                .w_fill()
                .h(30)
                .px(7)
                .gap(6)
                .items_center()
                .rounded(7)
                .bg(bg),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.icon(IconName::AngleBrackets)
                .size(13)
                .text_color(if file.has_success { t.accent } else { t.muted_foreground });
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text(name)
                    .text_size(12.5)
                    .text_color(t.foreground)
                    .truncate()
                    .layout_priority(1.0);
                if !dir.is_empty() {
                    ui.text(dir).text_size(11.0).muted().truncate();
                }
            });
            if file.artifact {
                widgets::tag(ui, "过程产物", t.muted_foreground);
            }
            if file.running {
                widgets::tag(ui, "执行中", t.warning);
            }
            if file.has_success {
                if hovered {
                    if can_rollback
                        && widgets::icon_button(ui, IconName::Undo, &format!("回滚 {display}"))
                    {
                        rollback_clicked = true;
                    }
                    if widgets::icon_button(
                        ui,
                        IconName::ExternalLink,
                        &format!("打开 {display}"),
                    ) {
                        open_clicked = true;
                    }
                } else {
                    ui.text(format_args!("+{}", file.added))
                        .text_size(11.0)
                        .text_color(t.success)
                        .font_medium();
                    ui.text(format_args!("-{}", file.removed))
                        .text_size(11.0)
                        .text_color(t.danger)
                        .font_medium();
                }
                ui.text(kind_letter(file.kind))
                    .text_size(11.0)
                    .text_color(kind_color(t, file.kind))
                    .font_medium();
            }
        });
    let rect = row.rect();
    if clickable && row.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if !clickable {
        return (ChangeRowOutcome::None, rect);
    }
    if rollback_clicked {
        return (ChangeRowOutcome::Rollback, rect);
    }
    if open_clicked {
        return (ChangeRowOutcome::Open, rect);
    }
    if row.double_clicked() {
        return (ChangeRowOutcome::Open, rect);
    }
    if row.clicked() {
        return (ChangeRowOutcome::Preview, rect);
    }
    (ChangeRowOutcome::None, rect)
}

fn render_inline_diff(ui: &mut Ui, t: &Theme, old: &str, new: &str) {
    let lines = file_diff::diff_lines(old, new, 3);
    if lines.is_empty() {
        ui.container(Style::default().w_fill().px(12).py(10))
            .children(|ui| {
                hint(ui, "没有可显示的差异内容。");
            });
        return;
    }
    let max_lines = 200usize;
    ui.column().w_fill().py(4).gap(0).children(|ui| {
        for line in lines.iter().take(max_lines) {
            let (bg, marker, fg) = match line.kind {
                DiffLineKind::Hunk => (theme::soft(t, t.accent), " ", t.accent),
                DiffLineKind::Added => (t.success.mix(t.surface, 0.86), "+", t.foreground),
                DiffLineKind::Removed => (t.danger.mix(t.surface, 0.86), "-", t.foreground),
                DiffLineKind::Context => (theme::transparent(), " ", t.secondary_foreground),
            };
            ui.container(
                Style::row()
                    .w_fill()
                    .items_start()
                    .bg(bg)
                    .px(8)
                    .h(18),
            )
            .children(|ui| {
                let old_num = line
                    .old_line
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let new_num = line
                    .new_line
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                ui.container(Style::row().w(26).justify_end()).children(|ui| {
                    ui.text(old_num).mono().text_size(10.5).muted();
                });
                ui.container(Style::row().w(26).justify_end()).children(|ui| {
                    ui.text(new_num).mono().text_size(10.5).muted();
                });
                ui.container(Style::row().w(12)).children(|ui| {
                    ui.text(marker)
                        .mono()
                        .text_size(11.0)
                        .text_color(if line.kind == DiffLineKind::Hunk {
                            t.accent
                        } else if line.kind == DiffLineKind::Added {
                            t.success
                        } else if line.kind == DiffLineKind::Removed {
                            t.danger
                        } else {
                            t.muted_foreground
                        });
                });
                ui.text(&line.text)
                    .mono()
                    .text_size(11.5)
                    .line_height(18.0)
                    .text_color(fg)
                    .w_fill()
                    .truncate();
            });
        }
        if lines.len() > max_lines {
            ui.container(Style::default().w_fill().px(12).py(5)).children(|ui| {
                hint(
                    ui,
                    &format!("… 还有 {} 行差异，点击「在编辑器打开」查看完整内容", lines.len() - max_lines),
                );
            });
        }
    });
}

fn filter_chip(
    ui: &mut Ui,
    label: &str,
    count: u32,
    selected: bool,
    danger: bool,
) -> bool {
    let t = ui.theme();
    let (_, resp) = ui
        .container(
            Style::row()
                .h(26)
                .px(8)
                .gap(4)
                .items_center()
                .rounded(7)
                .bg(if selected {
                    t.foreground
                } else {
                    theme::transparent()
                }),
        )
        .hover(|s| {
            if selected {
                s
            } else {
                s.bg(t.muted)
            }
        })
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(12.0)
                .font_medium()
                .text_color(if selected { t.background } else { t.secondary_foreground });
            if count > 0 {
                ui.text(format_args!("{count}"))
                    .text_size(10.5)
                    .text_color(if selected {
                        t.background.mix(t.foreground, 0.3)
                    } else if danger {
                        t.danger
                    } else {
                        t.muted_foreground
                    });
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn trace_event_row(ui: &mut Ui, t: &Theme, event: &TraceEventView, open: bool) -> bool {
    let (icon, color) = match event.kind {
        TraceEventKind::Thinking => (IconName::Lightbulb, t.warning),
        TraceEventKind::Tool if event.failed => (IconName::Warning, t.danger),
        TraceEventKind::Tool => (IconName::AngleBrackets, t.muted_foreground),
    };
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .px(6)
                .py(5)
                .gap(7)
                .items_start()
                .rounded(8)
                .bg(theme::transparent()),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.container(
                Style::row()
                    .size(20.0, 20.0)
                    .center()
                    .rounded(6)
                    .bg(theme::soft(t, color)),
            )
            .children(|ui| {
                ui.icon(icon).size(12).text_color(color);
            });
            ui.text(&event.title)
                .text_size(12.5)
                .text_color(if event.failed {
                    t.danger
                } else {
                    t.secondary_foreground
                })
                .w_fill()
                .truncate();
            ui.icon(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(12)
            .text_color(t.muted_foreground);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn trace_event_body(ui: &mut Ui, t: &Theme, event: &TraceEventView) {
    ui.container(Style::column().w_fill().pl(33).pr(8).pb(6).gap(4)).children(|ui| {
        match event.kind {
            TraceEventKind::Thinking => {
                ui.text(&event.body)
                    .text_size(12.0)
                    .muted()
                    .line_height(19.0)
                    .selectable()
                    .w_fill();
            }
            TraceEventKind::Tool => {
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(4)
                        .bg(theme::code_bg(t))
                        .border(1, t.border)
                        .rounded(8)
                        .px(8)
                        .py(6),
                )
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("输出").text_size(11.0).muted().font_medium();
                        ui.spacer();
                        if inspector_ghost_button(ui, "复制") {
                            ui.copy_text(&event.body);
                            ui.toast("已复制工具输出");
                        }
                    });
                    let body = if event.body.trim().is_empty() {
                        if event.detail.trim().is_empty() {
                            "（无输出）".to_string()
                        } else {
                            event.detail.clone()
                        }
                    } else {
                        util::truncate_chars(event.body.trim(), 4000)
                    };
                    ui.text(&body)
                        .mono()
                        .text_size(11.5)
                        .line_height(17.0)
                        .text_color(if event.failed { t.danger } else { t.muted_foreground })
                        .selectable()
                        .w_fill();
                });
            }
        }
    });
}

fn prompt_section_row(
    ui: &mut Ui,
    t: &Theme,
    title: &str,
    value: Option<String>,
    open: bool,
) -> bool {
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .h(30)
                .px(4)
                .gap(6)
                .items_center()
                .rounded(7)
                .bg(theme::transparent()),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.icon(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(12)
            .text_color(t.muted_foreground);
            ui.text(title).text_size(12.5).font_medium();
            if let Some(value) = value {
                ui.spacer();
                ui.text(value)
                    .text_size(11.0)
                    .muted()
                    .truncate();
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn kind_color(t: &Theme, kind: FileChangeKind) -> Color {
    match kind {
        FileChangeKind::Added => t.success,
        FileChangeKind::Modified => t.accent,
        FileChangeKind::Deleted => t.danger,
    }
}

// ---- trace timeline helpers -------------------------------------------------------------

fn trace_counts(session: &Session) -> (u32, u32) {
    let timeline = build_trace_timeline(session, None);
    let total = timeline.iter().map(|turn| turn.events.len()).sum::<usize>() as u32;
    let failures = timeline
        .iter()
        .flat_map(|turn| turn.events.iter())
        .filter(|event| event.failed)
        .count() as u32;
    (total, failures)
}

fn build_trace_timeline(session: &Session, live: Option<&RunUi>) -> Vec<TraceTurnView> {
    let mut turns: Vec<TraceTurnView> = Vec::new();
    let mut counter = 0usize;
    let mut next_id = || {
        let id = format!("trace:{counter}");
        counter += 1;
        id
    };
    let mut current_turn = 0usize;
    for (index, message) in session.messages.iter().enumerate() {
        match message {
            AgentMessage::User(user) => {
                current_turn += 1;
                turns.push(TraceTurnView {
                    index: current_turn,
                    prompt: session::user_message_text(user),
                    events: Vec::new(),
                });
            }
            AgentMessage::Assistant(assistant) => {
                if turns.last().is_none_or(|turn| turn.index != current_turn) {
                    turns.push(TraceTurnView {
                        index: current_turn.max(1),
                        prompt: String::new(),
                        events: Vec::new(),
                    });
                }
                let turn = turns.last_mut().expect("turn exists");
                for block in &assistant.content {
                    match block {
                        Content::Thinking(thinking) => {
                            let body = thinking.thinking.trim();
                            if body.is_empty() {
                                continue;
                            }
                            let title = trace_title(body);
                            turn.events.push(TraceEventView {
                                id: next_id(),
                                kind: TraceEventKind::Thinking,
                                title,
                                detail: String::new(),
                                body: body.to_string(),
                                failed: false,
                            });
                        }
                        Content::ToolCall(call) => {
                            let label = crate::app::tool_label_owned(&call.name);
                            let summary = crate::app::tool_summary(&call.name, &call.arguments);
                            let title = if summary.trim().is_empty() {
                                label
                            } else {
                                format!("{label} {}", summary.trim())
                            };
                            let result = find_tool_result(&session.messages, index + 1, &call.id);
                            let failed = result.is_some_and(|result| result.is_error);
                            let body = result
                                .map(|result| content_blocks_text(&result.content))
                                .unwrap_or_default();
                            turn.events.push(TraceEventView {
                                id: call.id.clone(),
                                kind: TraceEventKind::Tool,
                                title: util::truncate_chars(title.trim(), 140),
                                detail: util::truncate_chars(
                                    &serde_json::to_string_pretty(&call.arguments)
                                        .unwrap_or_default(),
                                    1200,
                                ),
                                body,
                                failed,
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    // Live streaming content of a running turn.
    if let Some(run) = live {
        if let Some(streaming) = &run.streaming {
            if turns.is_empty() || turns.last().is_some_and(|turn| turn.events.is_empty() && turn.prompt.is_empty()) {
                if turns.is_empty() {
                    turns.push(TraceTurnView {
                        index: 1,
                        prompt: String::new(),
                        events: Vec::new(),
                    });
                }
            }
            let turn = turns.last_mut().expect("turn exists");
            for block in &streaming.content {
                match block {
                    Content::Thinking(thinking) => {
                        let body = thinking.thinking.trim();
                        if body.is_empty() {
                            continue;
                        }
                        turn.events.push(TraceEventView {
                            id: next_id(),
                            kind: TraceEventKind::Thinking,
                            title: trace_title(body),
                            detail: String::new(),
                            body: body.to_string(),
                            failed: false,
                        });
                    }
                    Content::ToolCall(call) => {
                        let label = crate::app::tool_label_owned(&call.name);
                        let summary = crate::app::tool_summary(&call.name, &call.arguments);
                        let title = if summary.trim().is_empty() {
                            label
                        } else {
                            format!("{label} {}", summary.trim())
                        };
                        let tool = run.tools.get(&call.id);
                        let failed = tool.is_some_and(|tool| tool.status == ToolStatus::Error);
                        let body = tool.map(|tool| tool.output.clone()).unwrap_or_default();
                        turn.events.push(TraceEventView {
                            id: call.id.clone(),
                            kind: TraceEventKind::Tool,
                            title: util::truncate_chars(title.trim(), 140),
                            detail: util::truncate_chars(
                                &serde_json::to_string_pretty(&call.arguments).unwrap_or_default(),
                                1200,
                            ),
                            body,
                            failed,
                        });
                    }
                    _ => {}
                }
            }
        }
    }
    turns.retain(|turn| !turn.events.is_empty() || !turn.prompt.is_empty());
    // Stable unique ids for events that may have come from live content.
    let mut seen = std::collections::HashSet::new();
    for turn in &mut turns {
        for event in &mut turn.events {
            if !seen.insert(event.id.clone()) {
                event.id = next_id();
            }
        }
    }
    turns
}

fn trace_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    util::truncate_chars(&line.split_whitespace().collect::<Vec<_>>().join(" "), 120)
}

fn trace_event_matches(
    event: &TraceEventView,
    prompt: &str,
    filter: TraceFilter,
    needle: &str,
) -> bool {
    let kind_ok = match filter {
        TraceFilter::All => true,
        TraceFilter::Thinking => event.kind == TraceEventKind::Thinking,
        TraceFilter::Tool => event.kind == TraceEventKind::Tool,
        TraceFilter::Failed => event.failed,
    };
    if !kind_ok {
        return false;
    }
    if needle.is_empty() {
        return true;
    }
    event.title.to_lowercase().contains(needle)
        || event.body.to_lowercase().contains(needle)
        || event.detail.to_lowercase().contains(needle)
        || prompt.to_lowercase().contains(needle)
}

fn turn_prompt<'a>(
    timeline: &'a [TraceTurnView],
    event: &TraceEventView,
    _session: &Session,
) -> &'a str {
    timeline
        .iter()
        .find(|turn| turn.events.iter().any(|candidate| candidate.id == event.id))
        .map(|turn| turn.prompt.as_str())
        .unwrap_or("")
}

// ---- changes collection -----------------------------------------------------------------

#[derive(Debug, Clone)]
struct FileAccumulator {
    path: String,
    first_old: String,
    first_existed: bool,
    last_new: String,
    last_existed_after: bool,
    first_kind: Option<FileChangeKind>,
    last_kind: Option<FileChangeKind>,
    all_snapshots: bool,
    summed_added: usize,
    summed_removed: usize,
    running: bool,
    has_success: bool,
}

struct TurnAccumulator {
    index: usize,
    prompt: String,
    files: Vec<FileAccumulator>,
}

struct PreparedSnapshot {
    old: String,
    new: String,
    existed_before: bool,
    existed_after: bool,
}

struct PreparedSuccess {
    kind: FileChangeKind,
    added: usize,
    removed: usize,
    snapshot: Option<PreparedSnapshot>,
}

struct PreparedOp {
    failed: bool,
    running: bool,
    success: Option<PreparedSuccess>,
}

fn prepare_op(
    tool_name: &str,
    args: &serde_json::Value,
    result: Option<&ToolResultMessage>,
    paths: &onez_core::AppPaths,
    session_id: Option<&str>,
    call_id: &str,
    live: bool,
) -> PreparedOp {
    if result.is_some_and(|result| result.is_error) {
        return PreparedOp {
            failed: true,
            running: false,
            success: None,
        };
    }
    if result.is_none() && live {
        return PreparedOp {
            failed: false,
            running: true,
            success: None,
        };
    }
    let snapshot = session_id.and_then(|id| file_diff::load_snapshot(paths, id, call_id));
    let success = if let Some(snapshot) = snapshot {
        let (added, removed) = file_diff::line_changes(&snapshot.old, &snapshot.new);
        PreparedSuccess {
            kind: snapshot.kind(),
            added,
            removed,
            snapshot: Some(PreparedSnapshot {
                old: snapshot.old,
                new: snapshot.new,
                existed_before: snapshot.meta.existed_before,
                existed_after: snapshot.meta.existed_after,
            }),
        }
    } else {
        let (added, removed) = fallback_counts(tool_name, args, result);
        let kind = fallback_kind(tool_name, args, added, removed);
        let snapshot = file_diff::fallback_snapshot(tool_name, args);
        PreparedSuccess {
            kind,
            added,
            removed,
            snapshot: Some(PreparedSnapshot {
                old: snapshot.old,
                new: snapshot.new,
                existed_before: snapshot.meta.existed_before,
                existed_after: snapshot.meta.existed_after,
            }),
        }
    };
    PreparedOp {
        failed: false,
        running: false,
        success: Some(success),
    }
}

fn apply_prepared(acc: &mut FileAccumulator, op: &PreparedOp) {
    if op.running {
        acc.running = true;
        return;
    }
    let Some(success) = &op.success else {
        return;
    };
    if let Some(snapshot) = &success.snapshot {
        if !acc.has_success {
            acc.first_old = snapshot.old.clone();
            acc.first_existed = snapshot.existed_before;
        }
        acc.last_new = snapshot.new.clone();
        acc.last_existed_after = snapshot.existed_after;
    } else {
        acc.all_snapshots = false;
    }
    acc.has_success = true;
    acc.summed_added += success.added;
    acc.summed_removed += success.removed;
    if acc.first_kind.is_none() {
        acc.first_kind = Some(success.kind);
    }
    acc.last_kind = Some(success.kind);
}

fn accumulator_for<'a>(
    accumulators: &'a mut Vec<FileAccumulator>,
    path: &str,
) -> &'a mut FileAccumulator {
    if let Some(index) = accumulators.iter().position(|file| file.path == path) {
        return &mut accumulators[index];
    }
    accumulators.push(FileAccumulator {
        path: path.to_string(),
        first_old: String::new(),
        first_existed: false,
        last_new: String::new(),
        last_existed_after: true,
        first_kind: None,
        last_kind: None,
        all_snapshots: true,
        summed_added: 0,
        summed_removed: 0,
        running: false,
        has_success: false,
    });
    accumulators.last_mut().expect("just pushed")
}

fn collect_changes(
    session: Option<&Session>,
    paths: &onez_core::AppPaths,
    session_id: Option<&str>,
    live: bool,
) -> (Vec<ChangedFile>, Vec<ChangedTurn>) {
    let Some(session) = session else {
        return (Vec::new(), Vec::new());
    };
    let workspace = PathBuf::from(&session.workspace);
    let context = ArtifactContext::collect(session, &workspace);
    let mut overall: Vec<FileAccumulator> = Vec::new();
    let mut turns: Vec<TurnAccumulator> = Vec::new();
    let mut current_turn = 0usize;
    for (index, message) in session.messages.iter().enumerate() {
        if let AgentMessage::User(user) = message {
            current_turn += 1;
            turns.push(TurnAccumulator {
                index: current_turn,
                prompt: session::user_message_text(user),
                files: Vec::new(),
            });
            continue;
        }
        let AgentMessage::Assistant(assistant) = message else {
            continue;
        };
        for block in &assistant.content {
            let Content::ToolCall(call) = block else {
                continue;
            };
            if !matches!(call.name.as_str(), "write" | "edit") {
                continue;
            }
            let Some(path) = call.arguments.get("path").and_then(|value| value.as_str()) else {
                continue;
            };
            let result = find_tool_result(&session.messages, index + 1, &call.id);
            let prepared = prepare_op(
                &call.name,
                &call.arguments,
                result,
                paths,
                session_id,
                &call.id,
                live,
            );
            if prepared.failed {
                continue;
            }
            apply_prepared(accumulator_for(&mut overall, path), &prepared);
            if turns.last().is_none_or(|turn| turn.index != current_turn) {
                turns.push(TurnAccumulator {
                    index: current_turn,
                    prompt: String::new(),
                    files: Vec::new(),
                });
            }
            let turn = turns.last_mut().expect("turn accumulator exists");
            apply_prepared(accumulator_for(&mut turn.files, path), &prepared);
        }
    }
    let mut overall: Vec<ChangedFile> = overall.into_iter().map(finalize_changed_file).collect();
    // Files created and removed again within the session leave no net change.
    overall.retain(|file| !(!file.existed_before && !file.existed_after));
    classify_artifacts(&mut overall, &workspace, &context);
    let kept: HashSet<String> = overall.iter().map(|file| file.path.clone()).collect();
    let flags: HashMap<String, bool> = overall
        .iter()
        .map(|file| (file.path.clone(), file.artifact))
        .collect();
    let turns = turns
        .into_iter()
        .map(|turn| ChangedTurn {
            index: turn.index,
            prompt: turn.prompt,
            files: turn
                .files
                .into_iter()
                .map(finalize_changed_file)
                .filter(|file| kept.contains(&file.path))
                .map(|mut file| {
                    if let Some(artifact) = flags.get(&file.path) {
                        file.artifact = *artifact;
                    }
                    file
                })
                .collect(),
        })
        .filter(|turn: &ChangedTurn| !turn.files.is_empty())
        .collect();
    (overall, turns)
}

fn finalize_changed_file(acc: FileAccumulator) -> ChangedFile {
    let (added, removed, kind) = if acc.has_success && acc.all_snapshots {
        let (added, removed) = file_diff::line_changes(&acc.first_old, &acc.last_new);
        let kind = if !acc.first_existed && acc.last_existed_after {
            FileChangeKind::Added
        } else if acc.first_existed && (!acc.last_existed_after || acc.last_new.is_empty()) {
            FileChangeKind::Deleted
        } else {
            FileChangeKind::Modified
        };
        (added, removed, kind)
    } else {
        let first = acc.first_kind.unwrap_or(FileChangeKind::Modified);
        let last = acc.last_kind.unwrap_or(first);
        let kind = if first == FileChangeKind::Added && last != FileChangeKind::Deleted {
            FileChangeKind::Added
        } else if last == FileChangeKind::Deleted {
            FileChangeKind::Deleted
        } else {
            FileChangeKind::Modified
        };
        (acc.summed_added, acc.summed_removed, kind)
    };
    ChangedFile {
        path: acc.path,
        added,
        removed,
        kind,
        running: acc.running,
        has_success: acc.has_success,
        old: acc.first_old,
        new: acc.last_new,
        existed_before: acc.first_existed,
        existed_after: acc.last_existed_after,
        artifact: false,
    }
}

/// Signals taken from the session transcript for telling run artifacts from real edits.
struct ArtifactContext {
    prompt_text: String,
    shell_text: String,
    read_paths: Vec<String>,
}

impl ArtifactContext {
    fn collect(session: &Session, workspace: &Path) -> Self {
        let mut prompt_text = String::new();
        let mut shell_text = String::new();
        let mut read_paths = Vec::new();
        for message in &session.messages {
            match message {
                AgentMessage::User(user) => {
                    prompt_text.push_str(&session::user_message_text(user).to_lowercase());
                    prompt_text.push('\n');
                }
                AgentMessage::Assistant(assistant) => {
                    for block in &assistant.content {
                        let Content::ToolCall(call) = block else {
                            continue;
                        };
                        if is_shell_tool(&call.name) {
                            shell_text
                                .push_str(&call.arguments.to_string().to_lowercase().replace('\\', "/"));
                            shell_text.push('\n');
                        } else if call.name == "read" {
                            if let Some(path) =
                                call.arguments.get("path").and_then(|value| value.as_str())
                            {
                                read_paths.push(normalize_rel(path, workspace));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        ArtifactContext {
            prompt_text,
            shell_text,
            read_paths,
        }
    }

    fn mentions_prompt(&self, rel: &str, name: &str, stem: &str) -> bool {
        self.prompt_text.contains(rel)
            || self.prompt_text.contains(name)
            || (stem.chars().count() >= 4 && self.prompt_text.contains(stem))
    }

    /// Whether a shell or read tool call referenced this file during the run.
    fn tool_consumed(&self, rel: &str, name: &str, _stem: &str) -> bool {
        if self.shell_text.contains(rel) || self.shell_text.contains(name) {
            return true;
        }
        self.read_paths.iter().any(|path| {
            path == rel || path == name || path.ends_with(&format!("/{rel}"))
        })
    }
}

fn is_shell_tool(name: &str) -> bool {
    matches!(
        name,
        "bash" | "fastsh" | "powershell" | "shell" | "cmd" | "exec"
    )
}

/// Marks newly created files that look like the agent's own scratch/verification output.
///
/// Instead of guessing from directories or extensions, this uses provenance that the session
/// already records: project `.gitignore` rules (whatever they cover), the `.1z/tmp` scratch
/// convention, whether the file was mentioned by the user or referenced by another changed
/// file, and whether a shell/read tool consumed it during the run. Files that already existed
/// before the session are never treated as artifacts.
fn classify_artifacts(files: &mut [ChangedFile], workspace: &Path, context: &ArtifactContext) {
    let ignored = git_ignored_paths(workspace, files);
    let count = files.len();
    let mut artifacts = vec![false; count];
    for index in 0..count {
        let file = &files[index];
        if file.existed_before || file.kind != FileChangeKind::Added {
            continue;
        }
        let rel = normalize_rel(&file.path, workspace);
        let name = file_basename(&file.path).to_lowercase();
        let stem = file_stem(&name).to_string();
        let scratch_dir =
            rel == ".1z/tmp" || rel.starts_with(".1z/tmp/") || rel.contains("/.1z/tmp/");
        if scratch_dir || ignored.contains(&rel) {
            artifacts[index] = true;
            continue;
        }
        if context.mentions_prompt(&rel, &name, &stem) {
            continue;
        }
        let referenced = files.iter().enumerate().any(|(other, candidate)| {
            other != index && references_file(&candidate.new, &rel, &name, &stem)
        });
        if referenced {
            continue;
        }
        artifacts[index] = context.tool_consumed(&rel, &name, &stem);
    }
    for (file, artifact) in files.iter_mut().zip(artifacts) {
        file.artifact = artifact;
    }
}

fn references_file(content: &str, rel: &str, name: &str, stem: &str) -> bool {
    if content.is_empty() {
        return false;
    }
    let text = content.to_lowercase();
    if text.contains(rel) || text.contains(name) {
        return true;
    }
    if stem.chars().count() >= 4 {
        let module = rel
            .strip_suffix(".py")
            .map(|path| path.replace('/', "."))
            .unwrap_or_default();
        let patterns = [
            format!("import {stem}"),
            format!("from {stem}"),
            format!("use {stem}"),
            format!("mod {stem}"),
            format!("\"{stem}\""),
            format!("'{stem}'"),
            format!("/{stem}\""),
            format!("/{stem}'"),
        ];
        if patterns.iter().any(|pattern| text.contains(pattern)) {
            return true;
        }
        if !module.is_empty()
            && (text.contains(&format!("import {module}"))
                || text.contains(&format!("from {module}")))
        {
            return true;
        }
    }
    false
}

fn git_ignored_paths(workspace: &Path, files: &[ChangedFile]) -> HashSet<String> {
    let mut ignored = HashSet::new();
    if !workspace.join(".git").exists() {
        return ignored;
    }
    let mut candidates = Vec::new();
    for file in files {
        if file.existed_before {
            continue;
        }
        let rel = workspace_relative(&file.path, workspace).replace('\\', "/");
        let rel = rel.trim_start_matches("./").to_string();
        if rel.is_empty()
            || rel.starts_with("../")
            || rel.starts_with('/')
            || Path::new(&rel).is_absolute()
        {
            continue;
        }
        candidates.push(rel);
    }
    if candidates.is_empty() {
        return ignored;
    }
    let mut command = Command::new("git");
    command
        .current_dir(workspace)
        .args(["check-ignore", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return ignored;
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        for path in &candidates {
            let _ = writeln!(stdin, "{path}");
        }
    }
    if let Ok(output) = child.wait_with_output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let path = line.trim().replace('\\', "/").to_lowercase();
            if !path.is_empty() {
                ignored.insert(path);
            }
        }
    }
    ignored
}

fn normalize_rel(path: &str, workspace: &Path) -> String {
    workspace_relative(path, workspace)
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_lowercase()
}

fn file_stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

fn fallback_counts(
    tool_name: &str,
    args: &serde_json::Value,
    result: Option<&ToolResultMessage>,
) -> (usize, usize) {
    if let Some((added, removed)) = details_line_changes(result) {
        return (added, removed);
    }
    if tool_name == "write" {
        return (file_diff::parse_write_content(args).lines().count(), 0);
    }
    file_diff::parse_edit_pairs(args)
        .iter()
        .fold((0, 0), |(added, removed), pair| {
            let (pair_added, pair_removed) = file_diff::line_changes(&pair.old, &pair.new);
            (added + pair_added, removed + pair_removed)
        })
}

fn details_line_changes(result: Option<&ToolResultMessage>) -> Option<(usize, usize)> {
    let changes = result?.details.as_ref()?.get("line_changes")?;
    let added = changes.get("added")?.as_u64()? as usize;
    let removed = changes.get("removed")?.as_u64()? as usize;
    Some((added, removed))
}

fn fallback_kind(
    tool_name: &str,
    args: &serde_json::Value,
    added: usize,
    removed: usize,
) -> FileChangeKind {
    if tool_name == "write" {
        if file_diff::parse_write_content(args).is_empty() && removed > 0 {
            FileChangeKind::Deleted
        } else if removed == 0 && added > 0 {
            FileChangeKind::Added
        } else {
            FileChangeKind::Modified
        }
    } else {
        FileChangeKind::Modified
    }
}

fn file_key(file: &ChangedFile, turn: Option<usize>) -> String {
    match turn {
        Some(turn) => format!("t{turn}:{}", file.path),
        None => file.path.clone(),
    }
}

fn file_basename(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

fn resolve_workspace_path(workspace: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    }
}

fn split_path(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(index) => (&trimmed[index + 1..], &trimmed[..index]),
        None => (trimmed, ""),
    }
}

/// Shows files inside the workspace relative to it, so the list stays short even when the
/// tool used an absolute path.
fn workspace_relative(path: &str, workspace: &Path) -> String {
    let ws = workspace.to_string_lossy();
    let prefix = ws.trim_end_matches(['/', '\\']);
    if prefix.is_empty() {
        return path.to_string();
    }
    let prefix_chars = prefix.chars().count();
    let head: String = path.chars().take(prefix_chars).collect();
    let norm = |value: &str| value.replace('\\', "/").to_lowercase();
    if head.chars().count() == prefix_chars && norm(&head) == norm(prefix) {
        let rest: String = path.chars().skip(prefix_chars).collect();
        let trimmed_rest = rest.trim_start_matches(['/', '\\']);
        if trimmed_rest.len() < rest.len() && !trimmed_rest.is_empty() {
            return trimmed_rest.to_string();
        }
    }
    path.to_string()
}

fn kind_letter(kind: FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Added => "A",
        FileChangeKind::Modified => "M",
        FileChangeKind::Deleted => "D",
    }
}

/// Splits the assembled system prompt into top-level sections for the Config tab.
fn split_prompt_sections(prompt: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    let mut buffer = String::new();
    let mut flush = |current: &mut Option<String>, buffer: &mut String| {
        let body = buffer.trim().to_string();
        if !body.is_empty() {
            let title = current.take().unwrap_or_else(|| "基础提示".to_string());
            sections.push((title, body));
        } else {
            *current = None;
        }
        buffer.clear();
    };
    for line in prompt.lines() {
        let trimmed = line.trim();
        let heading = if let Some(rest) = trimmed.strip_prefix("## ") {
            Some(rest.trim().to_string())
        } else if trimmed == "Working style:" {
            Some("Working style".to_string())
        } else if trimmed == "Reply style:" {
            Some("Reply style".to_string())
        } else {
            None
        };
        if let Some(title) = heading {
            flush(&mut current, &mut buffer);
            current = Some(title);
        } else {
            buffer.push_str(line);
            buffer.push('\n');
        }
    }
    flush(&mut current, &mut buffer);
    sections
}

fn launch_diff(
    template: &str,
    old_path: &Path,
    new_path: &Path,
    diff_path: &Path,
) -> Result<(), String> {
    let old = old_path.to_string_lossy();
    let new = new_path.to_string_lossy();
    let diff = diff_path.to_string_lossy();
    let template = template.trim();
    if template.is_empty() {
        return open_with_system(&diff);
    }
    let (program, mut args) = file_diff::build_launch_command(template, &old, &new, &diff)
        .ok_or_else(|| "Diff 打开程序为空".to_string())?;
    strip_winc_wait_flag(&program, &mut args);
    let mut command = Command::new(&program);
    command.args(&args);
    spawn_detached(&mut command).map_err(|err| format!("{program}: {err}"))
}

/// `winc --wait` is a one-off invocation that opens its own instance. 1z launches diffs detached
/// and wants Winc's single-instance channel to forward the diff tab to an already running Winc,
/// so drop the wait flag from Winc diff commands.
fn strip_winc_wait_flag(program: &str, args: &mut Vec<String>) {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let is_winc = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("winc"));
    if is_winc && args.iter().any(|arg| arg == "-d" || arg == "--diff") {
        args.retain(|arg| arg != "-w" && arg != "--wait");
    }
}

/// Opens a single file with the configured editor program. When the template contains `{file}`
/// it is substituted; otherwise the configured program is launched with the file path as its
/// only argument (for example `winc.exe -d {old} {new}` opens the file in Winc). An empty
/// template falls back to the system default program.
pub(crate) fn open_file_with_editor(
    template: &str,
    path: &Path,
) -> Result<(), String> {
    let file = path.to_string_lossy().to_string();
    let template = template.trim();
    if template.is_empty() {
        return open_with_system(&file);
    }
    let tokens = file_diff::split_command_line(template);
    let Some(program) = tokens.first() else {
        return open_with_system(&file);
    };
    let (program, args) = if tokens.iter().any(|token| token.contains("{file}")) {
        let program = program.replace("{file}", &file);
        let args: Vec<String> = tokens[1..]
            .iter()
            .map(|token| token.replace("{file}", &file))
            .collect();
        (program, args)
    } else {
        (program.clone(), vec![file])
    };
    let mut command = Command::new(&program);
    command.args(&args);
    spawn_detached(&mut command).map_err(|err| format!("{program}: {err}"))
}

pub(crate) fn open_with_system(path: &str) -> Result<(), String> {
    let mut command = if cfg!(target_os = "windows") {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", "", path]);
        command
    } else if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(path);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    };
    spawn_detached(&mut command).map_err(|err| err.to_string())
}

fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(path: &str, existed_before: bool, kind: FileChangeKind, new: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            added: 1,
            removed: 0,
            kind,
            running: false,
            has_success: true,
            old: String::new(),
            new: new.into(),
            existed_before,
            existed_after: true,
            artifact: false,
        }
    }

    #[test]
    fn artifacts_use_provenance_not_extensions_or_directories() {
        let workspace = PathBuf::from(r"D:\proj\game");
        let mut files = vec![
            // Scratch script in the project root, run via shell, never referenced: hidden.
            changed("tmp_probe.py", false, FileChangeKind::Added, "print(1)\n"),
            // New real module referenced by an edited file: kept.
            changed("pkg/feature.py", false, FileChangeKind::Added, "def run(): pass\n"),
            // New script the user explicitly asked for by name: kept even if executed.
            changed("tool/fix.py", false, FileChangeKind::Added, "print(2)\n"),
            // Scratch directory convention: hidden even when referenced.
            changed(".1z/tmp/check.py", false, FileChangeKind::Added, "print(3)\n"),
            // Pre-existing files are never artifacts.
            changed("src/main.py", true, FileChangeKind::Modified, "import pkg.feature\n"),
        ];
        let context = ArtifactContext {
            prompt_text: "please write tool/fix.py to clean data".into(),
            shell_text: "python tmp_probe.py && python tool/fix.py && python .1z/tmp/check.py".into(),
            read_paths: Vec::new(),
        };
        classify_artifacts(&mut files, &workspace, &context);
        let hidden: Vec<&str> = files
            .iter()
            .filter(|file| file.artifact)
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(hidden, vec!["tmp_probe.py", ".1z/tmp/check.py"]);
    }

    #[test]
    fn net_zero_changes_are_dropped_from_collection() {
        let workspace = PathBuf::from(r"D:\proj\game");
        let mut files = vec![
            changed("scratch.py", false, FileChangeKind::Deleted, ""),
        ];
        files[0].existed_after = false;
        let kept: Vec<_> = files
            .into_iter()
            .filter(|file| !(!file.existed_before && !file.existed_after))
            .collect();
        assert!(kept.is_empty());
        let _ = workspace;
    }

    #[test]
    fn gitignore_marked_new_files_are_artifacts() {
        let workspace = PathBuf::from(r"D:\proj\game");
        let mut files = vec![changed("build/out.py", false, FileChangeKind::Added, "x")];
        let mut ignored = HashSet::new();
        ignored.insert("build/out.py".to_string());
        files[0].artifact = ignored.contains(&normalize_rel(&files[0].path, &workspace));
        assert!(files[0].artifact);
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn winc_diff_drops_wait_flag_to_reuse_running_instance() {
        let mut short = args(&["-w", "-d", "old.txt", "new.txt"]);
        strip_winc_wait_flag(r"C:\Tools\winc.exe", &mut short);
        assert_eq!(short, vec!["-d", "old.txt", "new.txt"]);

        let mut long = args(&["--wait", "--diff", "old.txt", "new.txt"]);
        strip_winc_wait_flag("winc.exe", &mut long);
        assert_eq!(long, vec!["--diff", "old.txt", "new.txt"]);

        // Non-diff invocations and other programs keep their arguments untouched.
        let mut file = args(&["-w", "notes.txt"]);
        strip_winc_wait_flag("winc.exe", &mut file);
        assert_eq!(file, vec!["-w", "notes.txt"]);
        let mut other = args(&["-w", "-d", "a", "b"]);
        strip_winc_wait_flag("other.exe", &mut other);
        assert_eq!(other, vec!["-w", "-d", "a", "b"]);
    }
}
