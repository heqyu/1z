//! Default model, provider cards and provider editor.

use super::{setting_row, settings_card, settings_group_header};
use crate::app::{OnezApp, ProviderFormEdit};
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::config::{
    format_thinking_levels, provider_ids, thinking_level_label, ProviderModelForm, API_STYLES,
};
use onez_core::util;
use onez_core::ThinkingLevel;

struct ProviderCard {
    id: String,
    title: String,
    ready: bool,
    custom: bool,
    api_label: String,
    detail: String,
}

impl OnezApp {
    pub(super) fn settings_model(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let catalog = self.catalog.clone();
        let diags = self.catalog_diags.clone();
        settings_card(ui, &t, "当前模型", |ui| {
            let current = self.selected_model_key().unwrap_or_default();
            let options: Vec<(String, String)> = catalog
                .iter()
                .map(|model| {
                    let label = if model.ready {
                        format!("{} · {}", model.provider, model.id)
                    } else {
                        format!("{} · {}（未配置凭证）", model.provider, model.id)
                    };
                    (model.key(), label)
                })
                .collect();
            if options.is_empty() {
                ui.text("还没有可用模型。请在「模型服务商」中添加服务商并填写 API Key。")
                    .text_sm()
                    .muted();
            } else {
                let mut selected = current;
                if ui.combobox(&mut selected, &options).w_fill().changed() {
                    self.select_model(&selected);
                }
            }
            for diag in &diags {
                ui.text(diag).text_size(11.5).muted();
            }
            // Thinking strength and context length follow this model's configuration.
            if let Some(info) = self.selected_model_info() {
                setting_row(
                    ui,
                    &t,
                    "思考强度",
                    "仅提供该模型配置中声明的思考档位",
                    |ui| {
                        if !info.supports_thinking() {
                            ui.text("该模型不支持思考").text_sm().muted();
                        } else {
                            let levels = info.thinking_levels.clone();
                            let mut chosen = self.thinking_level_for(&info);
                            let options: Vec<(ThinkingLevel, String)> = levels
                                .iter()
                                .map(|level| (*level, thinking_level_label(*level)))
                                .collect();
                            if ui.select(&mut chosen, &options).w(180).changed() {
                                self.set_model_thinking(&info, chosen);
                            }
                        }
                    },
                );
                setting_row(
                    ui,
                    &t,
                    "上下文窗口",
                    "模型配置为上限，可在此选择更小的预算（最低 32K）",
                    |ui| {
                        if info.context_window > 0 {
                            let current = self.context_window_for(&info);
                            let stops = onez_core::config::context_window_stops(
                                info.context_window,
                                current,
                            );
                            if stops.len() > 1 {
                                let max = info.context_window;
                                let options: Vec<(u64, String)> = stops
                                    .iter()
                                    .map(|tokens| {
                                        let label = if *tokens >= max {
                                            format!(
                                                "{}（模型上限）",
                                                util::format_token_count(*tokens)
                                            )
                                        } else {
                                            util::format_token_count(*tokens)
                                        };
                                        (*tokens, label)
                                    })
                                    .collect();
                                let mut chosen = current;
                                if ui.select(&mut chosen, &options).w(190).changed() {
                                    self.set_model_context_window(&info, chosen);
                                }
                            } else {
                                ui.text(format!("{} tokens", util::format_token_count(current)))
                                    .text_sm()
                                    .muted();
                            }
                        } else {
                            ui.text(
                                "未配置（请在「模型服务商」中编辑服务商，为该模型填写上下文窗口）",
                            )
                            .text_sm()
                            .muted();
                        }
                    },
                );
            }
        });
        settings_card(ui, &t, "代码审查子智能体", |ui| {
            let saved_model = self
                .config
                .subagent
                .review
                .model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let matched_info = self.review_subagent_model_info();
            let current_review = matched_info
                .as_ref()
                .map(|info| info.key())
                .or_else(|| saved_model.clone());
            let mut review_options: Vec<(Option<String>, String)> = Vec::with_capacity(catalog.len() + 2);
            review_options.push((None, "跟随当前会话模型".to_string()));
            for model in &catalog {
                let label = if model.ready {
                    format!("{} · {}", model.provider, model.id)
                } else {
                    format!("{} · {}（未配置凭证）", model.provider, model.id)
                };
                review_options.push((Some(model.key()), label));
            }
            if matched_info.is_none() {
                if let Some(stale) = &saved_model {
                    review_options.push((
                        Some(stale.clone()),
                        format!("{stale}（未在服务商中找到，运行时将回退当前会话模型）"),
                    ));
                }
            }
            setting_row(
                ui,
                &t,
                "Review 默认模型",
                "仅用于 kind: \"review\" 只读代码审查；未指定或不可用时自动回退到当前会话模型",
                |ui| {
                    let mut selected = current_review.clone();
                    if ui.combobox(&mut selected, &review_options).w(300).changed() {
                        self.set_review_subagent_model(selected);
                    }
                },
            );
            if let Some(info) = self.review_subagent_model_info() {
                if !info.ready {
                    ui.text("该模型所属服务商尚未配置凭证，触发 review 时将自动回退到当前会话模型。")
                        .text_size(11.5)
                        .muted();
                }
                setting_row(
                    ui,
                    &t,
                    "Review 思考强度",
                    "仅覆盖代码审查子智能体；留默认时沿用该模型的思考设置",
                    |ui| {
                        if !info.supports_thinking() {
                            ui.text("该模型不支持思考").text_sm().muted();
                        } else {
                            let mut options: Vec<(Option<ThinkingLevel>, String)> =
                                Vec::with_capacity(info.thinking_levels.len() + 1);
                            options.push((None, "跟随模型默认".to_string()));
                            for level in &info.thinking_levels {
                                options.push((Some(*level), thinking_level_label(*level)));
                            }
                            let mut chosen = self
                                .config
                                .subagent
                                .review
                                .thinking_level
                                .as_deref()
                                .and_then(onez_core::config::parse_thinking_level)
                                .filter(|level| info.thinking_levels.contains(level));
                            if ui.select(&mut chosen, &options).w(180).changed() {
                                self.set_review_subagent_thinking(chosen);
                            }
                        }
                    },
                );
            } else if saved_model.is_some() {
                ui.text("当前配置的 review 模型未在已配置服务商中找到，触发 review 时将自动回退到当前会话模型。")
                    .text_size(11.5)
                    .muted();
            }
        });
    }

    pub(super) fn settings_providers(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let provider_cards = self.provider_cards();
        let mut open_provider_new = false;
        let mut edit_provider: Option<String> = None;
        let mut delete_provider: Option<String> = None;

        ui.column().w_fill().gap(8).children(|ui| {
            settings_group_header(
                ui,
                "模型服务商",
                "支持任意 OpenAI 兼容或 Anthropic 兼容接口；凭证保存在本机。",
                |ui| {
                    if ui
                        .button("添加服务商")
                        .icon(IconName::Plus)
                        .primary()
                        .small()
                        .clicked()
                    {
                        open_provider_new = true;
                    }
                },
            );
            if provider_cards.is_empty() {
                ui.container(
                    Style::column()
                        .w_fill()
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(16)
                        .py(14),
                )
                .children(|ui| {
                    ui.text(
                        "还没有配置模型服务商。点击「添加服务商」配置接口地址、API Key 与模型。",
                    )
                    .text_sm()
                    .muted();
                });
            }
            for card in &provider_cards {
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(4)
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(14)
                        .py(11),
                )
                .children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.container(
                            Style::row()
                                .size(32, 32)
                                .rounded(9)
                                .bg(theme::soft(&t, t.accent))
                                .center(),
                        )
                        .children(|ui| {
                            ui.icon(if card.custom {
                                IconName::Cloud
                            } else {
                                IconName::Server
                            })
                            .size(16)
                            .text_color(t.accent);
                        });
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(&card.title).font_medium().text_sm();
                                ui.text(&card.id).text_size(11.5).muted().mono();
                                if card.ready {
                                    widgets::tag(ui, "已就绪", t.success);
                                } else {
                                    widgets::tag(ui, "未配置凭证", t.warning);
                                }
                                if card.custom {
                                    widgets::tag(ui, &card.api_label, t.muted_foreground);
                                }
                                ui.spacer();
                                if card.custom {
                                    if widgets::icon_button(ui, IconName::Edit, "编辑服务商") {
                                        edit_provider = Some(card.id.clone());
                                    }
                                    if widgets::icon_button(ui, IconName::Trash, "删除服务商")
                                    {
                                        delete_provider = Some(card.id.clone());
                                    }
                                }
                            });
                            ui.text(&card.detail).text_size(12.0).muted().line_clamp(2);
                        });
                    });
                });
            }
        });

        if open_provider_new {
            self.provider_form = Some(ProviderFormEdit {
                editing: false,
                form: onez_core::config::blank_provider_form(),
                error: None,
            });
        }
        if let Some(id) = edit_provider {
            self.provider_form = Some(ProviderFormEdit {
                editing: true,
                form: self.config.provider_form(&id),
                error: None,
            });
        }
        if let Some(id) = delete_provider {
            self.pending_delete_provider = Some(id);
        }
    }

    fn provider_cards(&self) -> Vec<ProviderCard> {
        let ids = provider_ids(&self.config.models);
        let mut cards = Vec::new();
        for id in ids {
            let Some(cfg) = self.config.models.providers.get(&id) else {
                continue;
            };
            let models: Vec<_> = self.catalog.iter().filter(|m| m.provider == id).collect();
            let ready = models.iter().any(|m| m.ready);
            let title = cfg.name.clone().unwrap_or_else(|| id.clone());
            let api_label = match cfg.api.as_deref() {
                Some("openai-completions") => "OpenAI 兼容",
                Some("openai-responses") => "OpenAI Responses",
                Some("anthropic-messages") => "Anthropic Messages",
                _ => "",
            };
            let model_summary: Vec<String> = models
                .iter()
                .map(|m| {
                    let mut parts = Vec::new();
                    if m.context_window > 0 {
                        parts.push(util::format_token_count(m.context_window));
                    }
                    if m.supports_thinking() {
                        parts.push(format!(
                            "思考 {}",
                            format_thinking_levels(&m.thinking_levels)
                        ));
                    }
                    if parts.is_empty() {
                        m.id.clone()
                    } else {
                        format!("{}（{}）", m.id, parts.join(" · "))
                    }
                })
                .collect();
            let detail = format!(
                "{} · 模型：{}",
                cfg.base_url.as_deref().unwrap_or("默认地址"),
                if model_summary.is_empty() {
                    "未配置".to_string()
                } else {
                    model_summary.join("、")
                }
            );
            cards.push(ProviderCard {
                id,
                title,
                ready,
                custom: true,
                api_label: api_label.to_string(),
                detail,
            });
        }
        cards
    }

    pub(super) fn provider_dialog(&mut self, ui: &mut Ui) {
        if self.provider_form.is_none() {
            return;
        }
        if ui.dialog_dismissed("provider_editor") {
            self.provider_form = None;
            return;
        }
        if !ui.is_dialog_open("provider_editor") {
            ui.open_dialog("provider_editor");
        }
        let t = ui.theme();
        let mut submit = false;
        let mut cancel = false;
        let mut add_model = false;
        let mut remove_model: Option<usize> = None;
        let Some(edit) = self.provider_form.as_mut() else {
            return;
        };
        let editing = edit.editing;
        let title = if editing {
            "编辑服务商"
        } else {
            "添加服务商"
        };
        let _ = ui.dialog("provider_editor").title(title).children(|ui| {
            ui.column().w(460).gap(12).children(|ui| {
                ui.row().w_fill().gap(12).items_start().children(|ui| {
                    ui.field("服务商 ID")
                        .description("用于区分模型，例如 deepseek、openrouter")
                        .children(|ui| {
                            ui.text_input(&mut edit.form.id)
                                .placeholder("deepseek")
                                .when(editing, |input| input.read_only())
                                .w_fill();
                        });
                    ui.field("显示名称").children(|ui| {
                        ui.text_input(&mut edit.form.name)
                            .placeholder("DeepSeek")
                            .w_fill();
                    });
                });
                ui.field("接口协议").children(|ui| {
                    let options: Vec<(String, String)> = API_STYLES
                        .iter()
                        .map(|(value, label)| (value.to_string(), label.to_string()))
                        .collect();
                    ui.select(&mut edit.form.api, &options).w_fill();
                });
                ui.field("Base URL")
                    .description("例如 https://api.deepseek.com/v1 或 https://openrouter.ai/api/v1")
                    .children(|ui| {
                        ui.text_input(&mut edit.form.base_url)
                            .placeholder("https://api.example.com/v1")
                            .w_fill();
                    });
                ui.field("API Key").children(|ui| {
                    ui.text_input(&mut edit.form.api_key)
                        .placeholder("sk-…")
                        .password()
                        .revealable()
                        .w_fill();
                });
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text("模型")
                            .font_medium()
                            .text_sm();
                        ui.text("上下文长度与思考强度按各模型的实际能力配置")
                            .text_size(11.5)
                            .muted();
                    });
                    if ui
                        .button("添加模型")
                        .icon(IconName::Plus)
                        .outline()
                        .small()
                        .clicked()
                    {
                        add_model = true;
                    }
                });
                ui.row().w_fill().gap(8).px(2).children(|ui| {
                    ui.text("模型 ID").text_size(11.5).muted().w(112);
                    ui.text("上下文窗口").text_size(11.5).muted().w(76);
                    ui.text("思考强度").text_size(11.5).muted().w_fill();
                    ui.text("图片").text_size(11.5).muted().w(56);
                    ui.container(Style::default().w(28)).children(|_| {});
                });
                for (index, row) in edit.form.models.iter_mut().enumerate() {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text_input(&mut row.id)
                            .placeholder("如 hy4-flash")
                            .mono()
                            .w(112);
                        ui.text_input(&mut row.context_window)
                            .placeholder("128K")
                            .mono()
                            .w(76);
                        ui.text_input(&mut row.thinking_levels)
                            .placeholder("如 off,high")
                            .mono()
                            .w_fill();
                        ui.container(Style::row().w(56)).children(|ui| {
                            ui.checkbox(&mut row.supports_images, "图片")
                                .tooltip("模型支持图片输入：对话图片与 read 工具读取的图片会发送给模型");
                        });
                        if widgets::icon_button(ui, IconName::Trash, "移除模型") {
                            remove_model = Some(index);
                        }
                    });
                }
                ui.text("1K = 1024，1M = 1,048,576 tokens；思考强度按模型实际支持填写，逗号分隔：off / minimal / low / medium / high / xhigh / max，或厂商自定义档位（如 no_think）。留空表示不支持思考。勾选「图片」会让模型配置的 input 包含 image，图片附件与 read 工具读取的图片才能发送给模型。例：hy4-flash → 1048576、off,high、勾选图片。")
                    .text_size(11.5)
                    .muted()
                    .line_height(17.0);
                if let Some(err) = &edit.error {
                    ui.text(err).text_sm().text_color(t.danger);
                }
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").outline().clicked() {
                        cancel = true;
                    }
                    if ui.button("保存服务商").primary().clicked() {
                        submit = true;
                    }
                });
            });
        });
        if add_model {
            if let Some(edit) = self.provider_form.as_mut() {
                edit.form.models.push(ProviderModelForm::default());
            }
        }
        if let Some(index) = remove_model {
            if let Some(edit) = self.provider_form.as_mut() {
                if edit.form.models.len() > 1 {
                    edit.form.models.remove(index);
                }
            }
        }
        if cancel {
            self.provider_form = None;
            ui.close_dialog("provider_editor");
        } else if submit {
            let Some(edit) = self.provider_form.clone() else {
                return;
            };
            match self.config.upsert_provider(&edit.form) {
                Ok(()) => {
                    self.save_config();
                    self.reload_catalog();
                    self.provider_form = None;
                    ui.close_dialog("provider_editor");
                    self.pending_toast = Some(format!("服务商已保存：{}", edit.form.id.trim()));
                }
                Err(err) => {
                    if let Some(edit) = self.provider_form.as_mut() {
                        edit.error = Some(err);
                    }
                }
            }
        }
    }
}
