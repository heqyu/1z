//! General, work mode, appearance and keyboard preferences.

use super::{setting_row, setting_row_with_reset, settings_card};
use crate::app::OnezApp;
use crate::widgets;
use cpui::Ui;
use onez_core::config::PresetLevel;
use onez_core::paths::display_path;
use onez_core::WorkMode;

impl OnezApp {
    pub(super) fn settings_general(&mut self, ui: &mut Ui, default_name: &str) {
        let t = ui.theme();
        settings_card(ui, &t, "通用", |ui| {
            let mut reset_name = false;
            setting_row_with_reset(
                ui,
                &t,
                "显示名称",
                "显示在欢迎语和侧栏中",
                self.config.user_name != default_name,
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.user_name)
                        .aria_label("显示名称")
                        .w(240)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_name = true,
            );
            if reset_name {
                self.config.user_name = default_name.to_string();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_editor = false;
            setting_row_with_reset(
                ui,
                &t,
                "外部编辑器",
                "用于打开文件与工作区目录；支持 {path} / {file} / {dir} 占位符，点击 Markdown 链接时按 {path}:{line} 定位行号（也可写 {line} / {column} / {end_line} / {goto}）；留空用系统默认程序",
                !self.config.editor_command.is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.editor_command)
                        .aria_label("外部编辑器")
                        .placeholder(r"E:\aigc\Winc\target\release\winc.exe")
                        .w(300)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_editor = true,
            );
            if reset_editor {
                self.config.editor_command.clear();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_diff = false;
            setting_row_with_reset(
                ui,
                &t,
                "Diff 打开程序",
                "用于打开外部 Diff；支持 {old} / {new} / {diff} 占位符（也可直接写 old.txt / new.txt）；留空用系统默认程序",
                !self.config.diff_command.is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.diff_command)
                        .aria_label("Diff 打开程序")
                        .placeholder(r"E:\aigc\Winc\target\release\winc.exe -d {old} {new}")
                        .w(300)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_diff = true,
            );
            if reset_diff {
                self.config.diff_command.clear();
                self.save_config();
            }
            widgets::hairline(ui);
            setting_row(
                ui,
                &t,
                "展示过程",
                "运行中自动展开思考与工具调用（等同点击状态条展开的效果），完成后自动折叠",
                |ui| {
                    let mut enabled = self.config.show_process;
                    if ui.switch(&mut enabled, "").aria_label("展示过程").changed() {
                        self.config.show_process = enabled;
                        self.save_config();
                    }
                },
            );
        });
    }

    pub(super) fn settings_modes(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        settings_card(ui, &t, "工作模式", |ui| {
            setting_row(
                ui,
                &t,
                "新会话的工作模式",
                "新建会话时使用；开始对话前可在输入框工具栏里切换",
                |ui| {
                    let options: Vec<(WorkMode, &str)> = WorkMode::MENU_ORDER
                        .iter()
                        .map(|mode| (*mode, mode.label()))
                        .collect();
                    let mut mode = self.config.last_mode;
                    if ui.select(&mut mode, &options).w(160).changed() {
                        self.config.last_mode = mode;
                        self.save_config();
                    }
                },
            );
            widgets::hairline(ui);
            let mut reset_role = false;
            setting_row_with_reset(
                ui,
                &t,
                "我的职责",
                "写清你负责什么、不负责什么；人机协作模式据此决定哪些事自己做、哪些事转述给同事",
                !self.config.role.trim().is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.role)
                        .multiline(3)
                        .max_rows(6)
                        .aria_label("我的职责")
                        .placeholder("例如：游戏客户端开发，负责 Unity 客户端代码；不负责美术资源、服务端、策划配置")
                        .w(320)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_role = true,
            );
            if reset_role {
                self.config.role.clear();
                self.save_config();
            }
            let role_file = onez_core::mode::workspace_role_file(&self.workspace);
            if role_file.is_file() {
                ui.text(format!(
                    "当前工作区的 {} 存在且非空时优先于这里的设置",
                    display_path(&role_file)
                ))
                .text_size(11.5)
                .muted();
            }
        });
    }

    pub(super) fn settings_appearance(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        settings_card(ui, &t, "外观与字体", |ui| {
            setting_row(
                ui,
                &t,
                "外观",
                "跟随系统或在深浅色之间切换",
                |ui| {
                    let mut index = match self.config.appearance {
                        onez_core::AppearancePref::System => 0usize,
                        onez_core::AppearancePref::Light => 1,
                        onez_core::AppearancePref::Dark => 2,
                    };
                    let options = [(0usize, "跟随系统"), (1, "浅色"), (2, "深色")];
                    if ui.select(&mut index, &options).w(160).changed() {
                        let pref = match index {
                            1 => onez_core::AppearancePref::Light,
                            2 => onez_core::AppearancePref::Dark,
                            _ => onez_core::AppearancePref::System,
                        };
                        self.set_appearance_pref(ui, pref);
                    }
                },
            );
            widgets::hairline(ui);
            let mut reset_ui_font = false;
            setting_row_with_reset(
                ui,
                &t,
                "界面字体",
                "字体名称或字体文件路径（.ttf/.otf/.ttc）；留空使用系统默认字体，重启后生效",
                !self.config.ui_font.trim().is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.ui_font)
                        .aria_label("界面字体")
                        .placeholder("系统默认")
                        .w(240)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_ui_font = true,
            );
            if reset_ui_font {
                self.config.ui_font.clear();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_chat_font = false;
            setting_row_with_reset(
                ui,
                &t,
                "对话字体",
                "用于用户消息与 Markdown 回复；留空使用 Markdown 默认预览字体（Noto Sans SC 等），重启后生效",
                !self.config.chat_font.trim().is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.chat_font)
                        .aria_label("对话字体")
                        .placeholder("Noto Sans SC（Markdown 默认）")
                        .w(240)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_chat_font = true,
            );
            if reset_chat_font {
                self.config.chat_font.clear();
                self.save_config();
            }
        });
    }

    pub(super) fn settings_shortcuts(
        &mut self,
        ui: &mut Ui,
        defaults: &onez_core::config::ShortcutConfig,
    ) {
        let t = ui.theme();
        settings_card(ui, &t, "快捷键", |ui| {
            let mut reset_settings = false;
            setting_row_with_reset(
                ui,
                &t,
                "打开设置",
                "默认 Ctrl+,；支持 Ctrl+, / Mod+Shift+P 等写法，留空禁用",
                self.config.shortcuts.settings != defaults.settings,
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.shortcuts.settings)
                        .aria_label("打开设置")
                        .placeholder("Ctrl+,")
                        .w(200)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_settings = true,
            );
            if reset_settings {
                self.config.shortcuts.settings = defaults.settings.clone();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_new_task = false;
            setting_row_with_reset(
                ui,
                &t,
                "新建对话",
                "默认 Ctrl+N；按 Middle 预设新建任务，留空禁用",
                self.config.shortcuts.new_task != defaults.new_task,
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.shortcuts.new_task)
                        .aria_label("新建对话")
                        .placeholder("Ctrl+N")
                        .w(200)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_new_task = true,
            );
            if reset_new_task {
                self.config.shortcuts.new_task = defaults.new_task.clone();
                self.save_config();
            }
            for level in PresetLevel::ALL {
                widgets::hairline(ui);
                let description = format!(
                    "默认 {}；按 {}（{}）预设新建任务，留空禁用",
                    defaults.preset(level),
                    level.label(),
                    level.subtitle()
                );
                let placeholder = defaults.preset(level).to_string();
                let customized = self.config.shortcuts.preset(level) != defaults.preset(level);
                let mut reset = false;
                setting_row_with_reset(
                    ui,
                    &t,
                    &format!("{} 预设", level.label()),
                    &description,
                    customized,
                    |ui| {
                        let resp = ui
                            .text_input(self.config.shortcuts.preset_mut(level))
                            .aria_label(format!("{} 预设", level.label()))
                            .placeholder(&placeholder)
                            .w(200)
                            .response();
                        if resp.changed() || resp.lost_focus() {
                            self.save_config();
                        }
                    },
                    || reset = true,
                );
                if reset {
                    *self.config.shortcuts.preset_mut(level) = defaults.preset(level).to_string();
                    self.save_config();
                }
            }
        });
    }
}
