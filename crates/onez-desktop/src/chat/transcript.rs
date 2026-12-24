//! Conversation grouping, compacted history, user bubbles and linked images.

use super::{approx_base64_bytes, format_image_bytes, ProcessHeaderInfo};
use crate::app::{OnezApp, RunUi};
use crate::markdown_view::render_markdown;
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::session::user_message_images;
use onez_core::skills::{display_user_text, skill_invocation_display};
use onez_core::types::{AgentMessage, ImageContent};
use onez_core::util;
use std::time::Duration;

impl OnezApp {
    pub(super) fn transcript(&mut self, ui: &mut Ui, sticky_headers: &mut Vec<ProcessHeaderInfo>) {
        let t = ui.theme();
        let Some(session) = self.session.clone() else {
            return;
        };
        let session_id = session.id.clone();
        let run: Option<RunUi> = self.runs.get(&session_id).cloned();
        let running = run.is_some();
        if running {
            // Keep the "执行中 Ns" timer and spinner ticking.
            ui.request_repaint_after(Duration::from_millis(500));
        }
        let mut regenerate_at: Option<usize> = None;
        let mut fork_reply_at: Option<usize> = None;
        let mut edit_at: Option<usize> = None;
        let total = session.messages.len();
        let mut index = 0;
        while index < total {
            if onez_core::compact::is_compaction_summary(&session.messages[index]) {
                self.compaction_card(ui, &session_id, index, &session.messages[index]);
                index += 1;
                continue;
            }
            // The session context message is model-only state fixed at session start.
            if onez_core::compact::is_session_context(&session.messages[index]) {
                index += 1;
                continue;
            }
            if !matches!(session.messages[index], AgentMessage::User(_)) {
                index += 1;
                continue;
            }
            // Collect the assistant messages that follow this user message.
            let mut next = index + 1;
            let mut assistant_indices: Vec<usize> = Vec::new();
            while next < total
                && !matches!(session.messages[next], AgentMessage::User(_))
                && !onez_core::compact::is_compaction_summary(&session.messages[next])
                && !onez_core::compact::is_session_context(&session.messages[next])
            {
                if matches!(session.messages[next], AgentMessage::Assistant(_)) {
                    assistant_indices.push(next);
                }
                next += 1;
            }
            let is_last_turn = next >= total;
            let active_turn = running && is_last_turn;
            let streaming = if active_turn {
                run.as_ref().and_then(|run| run.streaming.as_ref())
            } else {
                None
            };
            ui.column().w_fill().gap(10).children(|ui| {
                self.user_bubble(ui, &session, index, &mut edit_at);
                self.turn_block(
                    ui,
                    &session,
                    &session_id,
                    index,
                    &assistant_indices,
                    streaming,
                    run.as_ref(),
                    active_turn,
                    &mut regenerate_at,
                    &mut fork_reply_at,
                    sticky_headers,
                );
            });
            index = next;
        }

        if let Some(run) = run.as_ref() {
            for message in &run.pending_steers {
                self.pending_steer_bubble(ui, message);
            }
        }

        // Run error banner.
        if let Some(err) = self.run_errors.get(&session_id).cloned() {
            ui.container(
                Style::column()
                    .w_fill()
                    .bg(theme::soft(&t, t.danger))
                    .border(1, t.danger.mix(t.surface, 0.65))
                    .rounded(10)
                    .px(14)
                    .py(10),
            )
            .children(|ui| {
                ui.row().gap(8).items_start().children(|ui| {
                    ui.icon(IconName::Warning).size(16).text_color(t.danger);
                    ui.column().gap(2).children(|ui| {
                        ui.text("运行未完成")
                            .font_medium()
                            .text_sm()
                            .text_color(t.danger);
                        ui.text(&err).text_sm().muted().selectable();
                    });
                });
            });
        }

        if let Some(index) = edit_at {
            self.begin_edit_message(index);
        }
        if let Some(index) = fork_reply_at {
            self.fork_from_reply(index);
        }
        if let Some(index) = regenerate_at {
            self.regenerate_from_turn(index);
        }
    }

    fn compaction_card(
        &mut self,
        ui: &mut Ui,
        session_id: &str,
        index: usize,
        message: &AgentMessage,
    ) {
        let t = ui.theme();
        let summary = onez_core::compact::compaction_summary_text(message);
        let timestamp = match message {
            AgentMessage::Custom(custom) => custom.timestamp,
            _ => 0,
        };
        let key = format!("{session_id}:compaction:{index}");
        let open = self.expanded_items.contains(&key);
        let preview: String = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        let preview = util::truncate_chars(&preview, 150);
        let mut toggle = false;
        let mut link_target: Option<String> = None;
        ui.container(
            Style::column()
                .w_fill()
                .gap(6)
                .bg(theme::soft(&t, t.accent))
                .border(1, t.accent.mix(t.surface, 0.7))
                .rounded(12)
                .px(14)
                .py(10),
        )
        .children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Archive).size(14).text_color(t.accent);
                ui.text("上下文已压缩").text_sm().font_medium();
                ui.text("以上对话仍保留可见；模型后续只使用此摘要及之后的消息继续")
                    .text_size(11.5)
                    .muted()
                    .truncate();
                ui.spacer();
                ui.text(util::format_relative_time(timestamp))
                    .text_size(11.5)
                    .muted();
                if ui
                    .button(if open { "收起摘要" } else { "查看摘要" })
                    .icon(if open {
                        IconName::ChevronUp
                    } else {
                        IconName::FileText
                    })
                    .icon_only()
                    .ghost()
                    .small()
                    .tooltip(if open {
                        "收起压缩摘要"
                    } else {
                        "查看压缩摘要"
                    })
                    .clicked()
                {
                    toggle = true;
                }
            });
            if open {
                if summary.is_empty() {
                    ui.text("（摘要为空）").text_sm().muted();
                } else {
                    link_target = render_markdown(ui, &summary);
                }
            } else if !preview.is_empty() {
                ui.text(&preview).text_size(11.5).muted().line_clamp(2);
            }
        });
        if let Some(target) = link_target {
            self.open_markdown_link(&target);
        }
        if toggle {
            if open {
                self.expanded_items.remove(&key);
            } else {
                self.expanded_items.insert(key);
            }
        }
    }

    fn pending_steer_bubble(&self, ui: &mut Ui, message: &AgentMessage) {
        let t = ui.theme();
        let AgentMessage::User(user) = message else {
            return;
        };
        let shown = display_user_text(&onez_core::session::user_message_display_text(user));
        let raw = shown.clone();
        let invoked = skill_invocation_display(&raw);
        let skill_name = invoked
            .as_deref()
            .and_then(|text| text.strip_prefix('/'))
            .map(|text| text.split_whitespace().next().unwrap_or(text).to_string());
        ui.column().w_fill().gap(4).items_end().children(|ui| {
            ui.container(
                Style::column()
                    .bg(theme::user_bubble(&t))
                    .rounded(14)
                    .px(14)
                    .py(10)
                    .max_w(640),
            )
            .children(|ui| {
                if let Some(name) = &skill_name {
                    ui.row().gap(6).items_center().pb(4).children(|ui| {
                        widgets::tag(ui, "技能", t.accent);
                        ui.text(name).text_sm().font_medium().muted();
                    });
                }
                if !shown.trim().is_empty() {
                    ui.text(&shown)
                        .selectable()
                        .line_height(22.0)
                        .font(theme::CHAT_FONT)
                        .w_fill();
                }
            });
            ui.row().gap(4).items_center().children(|ui| {
                ui.icon(IconName::Send).size(11).text_color(t.muted);
                ui.text("待注入").text_size(11.0).muted();
            });
        });
    }

    fn user_bubble(
        &mut self,
        ui: &mut Ui,
        session: &onez_core::Session,
        index: usize,
        edit_at: &mut Option<usize>,
    ) {
        let t = ui.theme();
        let Some(AgentMessage::User(user)) = session.messages.get(index) else {
            return;
        };
        let shown = display_user_text(&onez_core::session::user_message_display_text(user));
        let raw = shown.clone();
        let images = user_message_images(user);
        let has_text = !shown.trim().is_empty();
        let invoked = skill_invocation_display(&raw);
        let skill_name = invoked
            .as_deref()
            .and_then(|text| text.strip_prefix('/'))
            .map(|text| text.split_whitespace().next().unwrap_or(text).to_string());
        let (_, bubble) = ui
            .column()
            .w_fill()
            .gap(2)
            .items_end()
            .children_with_response(|ui| {
                ui.container(
                    Style::column()
                        .bg(theme::user_bubble(&t))
                        .rounded(14)
                        .px(14)
                        .py(10)
                        .max_w(640),
                )
                .children(|ui| {
                    if let Some(name) = &skill_name {
                        ui.row().gap(6).items_center().pb(4).children(|ui| {
                            widgets::tag(ui, "技能", t.accent);
                            ui.text(name).text_sm().font_medium().muted();
                        });
                    }
                    if !images.is_empty() {
                        ui.flow()
                            .gap(6)
                            .max_w(560.0)
                            .pb(if has_text { 6.0 } else { 0.0 })
                            .children(|ui| {
                                for (image_index, image) in images.iter().enumerate() {
                                    let key = format!(
                                        "user:{}:{}:{}:{}:{}",
                                        session.id,
                                        index,
                                        image_index,
                                        image.mime_type,
                                        image.data.len()
                                    );
                                    let ext =
                                        onez_core::image::extension_for_mime(&image.mime_type);
                                    let label = if image_index == 0 {
                                        format!("image.{ext}")
                                    } else {
                                        format!("image_{image_index}.{ext}")
                                    };
                                    self.conversation_image_link(
                                        ui,
                                        &key,
                                        image,
                                        &label,
                                        "用户发送",
                                    );
                                }
                            });
                    }
                    if has_text {
                        ui.text(&shown)
                            .selectable()
                            .line_height(22.0)
                            .font(theme::CHAT_FONT)
                            .w_fill();
                    }
                });
                ui.row().gap(2).items_center().children(|ui| {
                    if has_text
                        && ui
                            .button("复制")
                            .icon(IconName::Copy)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip("复制这条消息")
                            .clicked()
                    {
                        ui.copy_text(&shown);
                        ui.toast("已复制");
                    }
                    if ui
                        .button("修改")
                        .icon(IconName::Edit)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("修改这条消息并在当前对话中重新生成（之后的消息会被替换）")
                        .clicked()
                    {
                        *edit_at = Some(index);
                    }
                });
            });
        if self.pending_scroll_user == Some(index) {
            ui.scroll_into_view(&bubble);
            self.pending_scroll_user = None;
        }
    }

    /// Renders one image in the conversation as a link: click selects it in the right inspector,
    /// hovering shows its details (name, format, dimensions, size and a small preview).
    pub(super) fn conversation_image_link(
        &mut self,
        ui: &mut Ui,
        key: &str,
        image: &ImageContent,
        label: &str,
        source: &'static str,
    ) {
        let resp = ui
            .button(label)
            .icon(IconName::Image)
            .link()
            .small()
            .tooltip("点击在右侧查看图片，悬停查看详情")
            .response();
        if resp.hovered() {
            ui.set_cursor(cpui::CursorIcon::Pointer);
        }
        if resp.clicked() {
            self.select_image(key, image, label, source);
        }
        ui.hover_card(&resp).children(|ui| {
            // Decode the preview and metadata only while the card is open.
            let thumbnail =
                self.cached_image_bitmap(key, image, onez_core::image::PREVIEW_MAX_SIDE);
            let info = self.cached_image_info(key, image);
            ui.column().gap(6).children(|ui| {
                if let Some(bitmap) = &thumbnail {
                    let (w, h) = fit_image_size(bitmap.size(), 280.0, 180.0);
                    ui.image(bitmap).size(w, h).alt("图片预览");
                }
                let t = ui.theme();
                ui.text(label).text_sm().font_medium().truncate();
                ui.text(format_args!("来源：{source}"))
                    .text_size(11.5)
                    .muted();
                match &info {
                    Some(info) => {
                        ui.text(format_args!(
                            "{} × {} · {} · {}",
                            info.width,
                            info.height,
                            info.mime_type,
                            format_image_bytes(info.byte_len)
                        ))
                        .text_size(11.5)
                        .text_color(t.muted_foreground);
                    }
                    None => {
                        ui.text(format_args!(
                            "{} · {}",
                            image.mime_type,
                            format_image_bytes(approx_base64_bytes(image.data.len()))
                        ))
                        .text_size(11.5)
                        .text_color(t.muted_foreground);
                    }
                }
            });
        });
    }
}

/// Scales an image's pixel dimensions to fit within `max_w` × `max_h` without upscaling.
fn fit_image_size((width, height): (u32, u32), max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (max_w.min(64.0), max_h.min(64.0));
    }
    let scale = (max_w / width as f32)
        .min(max_h / height as f32)
        .clamp(0.001, 1.0);
    (
        (width as f32 * scale).max(1.0),
        (height as f32 * scale).max(1.0),
    )
}
