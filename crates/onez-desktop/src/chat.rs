//! Task page, welcome view, layout and sticky headers shared by conversation turns.

mod composer;
mod controls;
mod process;
mod queue;
mod transcript;
mod turn;

use crate::app::OnezApp;
use crate::widgets;
use cpui::{IconName, Key, Place, Rect, Response, Style, Ui};
use onez_core::util;

/// Quick-action chips shown under the greeting: (label, icon, prompt starter).
const QUICK_ACTIONS: &[(&str, IconName, &str)] = &[
    (
        "日常开发",
        IconName::Code,
        "帮我梳理这个项目的结构，并告诉我应该从哪里开始：",
    ),
    ("网站", IconName::Globe, "帮我设计并实现一个网站页面："),
    (
        "小程序",
        IconName::Smartphone,
        "帮我开发一个微信小程序功能：",
    ),
    (
        "智能体",
        IconName::Cpu,
        "帮我设计一个可复用的智能体工作流：",
    ),
    (
        "Skill 开发",
        IconName::Wrench,
        "帮我创建一个新的 Skill，名称和用途是：",
    ),
    (
        "CI/CD",
        IconName::GitBranch,
        "帮我配置这个项目的 CI/CD 流水线：",
    ),
    ("文档", IconName::FileText, "请为这个项目编写 README 文档："),
];

impl OnezApp {
    /// The Task page: either the welcome screen or the conversation.
    pub(crate) fn task_view(&mut self, ui: &mut Ui) {
        let has_messages = self
            .session
            .as_ref()
            .is_some_and(|session| !session.messages.is_empty());
        let has_error = self
            .session
            .as_ref()
            .is_some_and(|session| self.run_errors.contains_key(&session.id));
        let running = self.active_running();
        if !has_messages && !running && !has_error {
            self.welcome_view(ui);
            return;
        }
        ui.column().fill().children(|ui| {
            let mut sticky_headers: Vec<ProcessHeaderInfo> = Vec::new();
            let (_, scroll) = ui
                .scroll()
                .fill()
                .stick_to_end()
                .children_with_response(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_center()
                        .px(20)
                        .py(18)
                        .children(|ui| {
                            ui.column().w_fill().max_w(860).gap(20).children(|ui| {
                                self.transcript(ui, &mut sticky_headers);
                            });
                        });
                });
            let t = ui.theme();
            if let Some(index) = process_sticky_overlay(ui, &t, &scroll, &sticky_headers) {
                if let Some(info) = sticky_headers.get(index).cloned() {
                    if info.has_process {
                        self.toggle_turn_expanded(&info.key, info.active, info.expanded);
                    }
                }
            }
            self.composer_area(ui, false);
        });
    }

    fn welcome_view(&mut self, ui: &mut Ui) {
        let win_h = ui.window_size().1;
        let min_h = (win_h - 46.0 - 4.0).max(0.0);
        ui.scroll().fill().children(|ui| {
            ui.column()
                .w_fill()
                .min_h(min_h)
                .px(24)
                .py(20)
                .justify_center()
                .items_center()
                .children(|ui| {
                    ui.text(format!("{} {}!", self.config.user_name, util::greeting()))
                        .text_size(30.0)
                        .font_semibold();
                    ui.container(Style::default().w_fill().h(24))
                        .children(|_| {});
                    ui.flow()
                        .w_fill()
                        .justify_center()
                        .gap(8)
                        .max_w(780)
                        .children(|ui| {
                            for (label, icon, prompt) in QUICK_ACTIONS {
                                if widgets::chip(ui, *icon, label) {
                                    self.apply_quick_prompt(prompt);
                                }
                            }
                        });
                    ui.container(Style::default().w_fill().h(16))
                        .children(|_| {});
                    self.composer_area(ui, true);
                    ui.container(Style::default().w_fill().h(16))
                        .children(|_| {});
                    ui.text("内容由 AI 生成，请核实重要信息")
                        .text_size(11.5)
                        .muted();
                });
        });
    }

    fn composer_area(&mut self, ui: &mut Ui, welcome: bool) {
        let max_w = if welcome { 760.0 } else { 860.0 };
        let side_pad = if welcome { 0.0 } else { 20.0 };
        let top_pad = if welcome { 0.0 } else { 12.0 };
        let bottom_pad = if welcome { 0.0 } else { 12.0 };

        // Slash completion: handle navigation keys before the textarea sees them and render the
        // panel above the composer from the same visible entry list.
        let mut matches = self.slash_matches();
        let query = self.slash_query();
        if query != self.slash_query_seen {
            self.slash_query_seen = query;
            self.slash_index = 0;
            self.slash_expanded = false;
        }
        if !matches.is_empty() {
            let (commands, recent, skills, _) = self.slash_visible(&matches);
            let len = commands.len() + recent.len() + skills.len();
            if len > 0 {
                self.slash_index = self.slash_index.min(len - 1);
                if ui.take_key(Key::Down) {
                    self.slash_index = (self.slash_index + 1) % len;
                }
                if ui.take_key(Key::Up) {
                    self.slash_index = (self.slash_index + len - 1) % len;
                }
                if ui.input().preedit.is_empty() {
                    let tab = ui.take_key(Key::Tab);
                    let enter = ui.take_key(Key::Enter);
                    if tab || enter {
                        let entry = matches[self.slash_index].clone();
                        self.apply_slash(&entry);
                        matches = self.slash_matches();
                    }
                }
            }
        }

        ui.row()
            .w_fill()
            .justify_center()
            .px(side_pad)
            .pt(top_pad)
            .pb(bottom_pad)
            .children(|ui| {
                ui.column().w_fill().max_w(max_w).children(|ui| {
                    let (_, anchor) = ui
                        .container(Style::column().w_fill())
                        .children_with_response(|ui| {
                            self.compaction_banner(ui);
                            self.goal_banner(ui);
                            self.run_snapshot_banner(ui);
                            self.queue_section(ui);
                            self.composer_card(ui);
                            self.meta_chips(ui);
                        });
                    if !matches.is_empty() {
                        self.slash_popup(ui, &matches, &anchor);
                    }
                });
            });
    }
}

/// A turn's process header in transcript coordinates, used to pin the last scrolled-past header
/// at the top of the conversation area (sticky scroll).
#[derive(Clone)]
struct ProcessHeaderInfo {
    key: String,
    label: String,
    expanded: bool,
    active: bool,
    retry_notice: Option<String>,
    has_process: bool,
    rect: Rect,
}

/// Pins the process header of the scrolled-past turn at the top of the transcript scroll area
/// only while its process is expanded. Returns the header index that was clicked so the caller
/// can toggle its process fold.
fn process_sticky_overlay(
    ui: &mut Ui,
    t: &cpui::Theme,
    scroll: &Response,
    headers: &[ProcessHeaderInfo],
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
    let (index, active) = headers
        .iter()
        .enumerate()
        .filter(|(_, header)| {
            header.has_process
                && header.expanded
                && header.rect.w > 0.0
                && header.rect.y <= viewport.y + 0.5
        })
        .max_by(|a, b| a.1.rect.y.total_cmp(&b.1.rect.y))?;
    if active.rect.y >= viewport.y - 0.5 {
        return None;
    }
    let height = active.rect.h.max(30.0) + 2.0;
    let mut clicked = false;
    ui.overlay(Place::At(active.rect.x, viewport.y - 1.0))
        .w(active.rect.w)
        .h(height)
        .bg(t.background)
        .children(|ui| {
            ui.row()
                .w_fill()
                .h(height)
                .items_center()
                .gap(4)
                .children(|ui| {
                    if active.active {
                        ui.spinner().size(13);
                    }
                    let arrow = if active.expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    if ui
                        .button(&active.label)
                        .ghost()
                        .small()
                        .icon_end(arrow)
                        .tooltip(if active.expanded {
                            "收起执行过程"
                        } else {
                            "展开查看执行过程"
                        })
                        .clicked()
                        && active.has_process
                    {
                        clicked = true;
                    }
                    if active.active {
                        if let Some(notice) = &active.retry_notice {
                            ui.text(notice).text_sm().muted().truncate();
                        }
                    }
                });
        });
    clicked.then_some(index)
}

/// Human-readable image byte size: `512 B`, `1.2 KB`, `3.4 MB`.
pub(crate) fn format_image_bytes(bytes: usize) -> String {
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

/// Approximate decoded byte size of a base64 payload.
pub(crate) fn approx_base64_bytes(base64_len: usize) -> usize {
    base64_len / 4 * 3
}
