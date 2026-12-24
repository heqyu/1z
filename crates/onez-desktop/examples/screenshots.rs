//! Renders 1z's main screens offscreen to PNG files for visual review.
//!
//! ```bash
//! cargo run -p onez-desktop --example screenshots -- target/screenshots
//! ```

#![allow(clippy::field_reassign_with_default)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use onez_ai_types::*;
use onez_agent_msg::AgentMessage;
use onez_desktop::app::{
    OnezApp, Page, ProviderFormEdit, RightTab, RunUi, SettingsSection, SkillForm,
};
use onez_desktop::theme as app_theme;
use onez_core::config::{ProviderForm, ProviderModelForm};
use onez_core::paths::display_path;
use onez_core::{ModeState, WorkMode};

mod onez_ai_types {
    pub use rpi_ai::types::*;
}
mod onez_agent_msg {
    pub use rpi_agent::message::AgentMessage;
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn user(text: &str, ts: i64) -> AgentMessage {
    AgentMessage::User(UserMessage::new(
        UserContent::Text(onez_core::prompt::wrap_user_query(text, false)),
        ts,
    ))
}

fn assistant(model: &str, ts: i64, content: Vec<Content>) -> AgentMessage {
    let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "deepseek", model, ts);
    message.content = content;
    message.stop_reason = StopReason::Stop;
    AgentMessage::Assistant(Box::new(message))
}

fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Content {
    Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: id.to_string(),
        name: name.to_string(),
        arguments,
        thought_signature: None,
        namespace: None,
        recorded: None,
    })
}

fn tool_result(id: &str, name: &str, text: &str, is_error: bool, ts: i64) -> AgentMessage {
    AgentMessage::ToolResult(Box::new(ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: id.to_string(),
        tool_name: name.to_string(),
        content: vec![Content::text(text)],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error,
        timestamp: ts,
    }))
}

fn thinking(text: &str) -> Content {
    Content::Thinking(ThinkingContent {
        kind: ThinkingContentType,
        thinking: text.to_string(),
        thinking_signature: None,
        redacted: false,
    })
}

fn sample_image_png() -> Vec<u8> {
    let (width, height) = (320u32, 180u32);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let r = (60 + x * 140 / width) as u8;
            let g = (90 + y * 120 / height) as u8;
            let b = 210u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    cpui_render::png::encode(width, height, &rgba)
}

fn save_session(home: &Path, session: &onez_core::Session) {
    let mut session = session.clone();
    onez_core::session::SessionStore::at(home)
        .save(&mut session)
        .unwrap();
}

fn render(
    app: &mut OnezApp,
    out_dir: &Path,
    name: &str,
    light: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut theme = if light {
        app_theme::light_theme()
    } else {
        app_theme::dark_theme()
    };
    theme.motion = 0.0;
    let mut target = cpui::Offscreen::with_fonts(1280.0, 820.0, 1.0, &app_theme::fonts("", ""))?;
    let mut ctx = cpui::Context::new(theme);
    for _ in 0..3 {
        ctx.frame(&mut target, app);
    }
    let snapshot = target.snapshot();
    let mut rgba = Vec::with_capacity(snapshot.pixels.len() * 4);
    for &pixel in &snapshot.pixels {
        rgba.extend_from_slice(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8, 0xff]);
    }
    let bytes = cpui_render::png::encode(snapshot.width, snapshot.height, &rgba);
    let path = out_dir.join(name);
    fs::write(&path, bytes)?;
    println!("wrote {}", path.display());
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out_dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "target/screenshots".to_string()),
    );
    fs::create_dir_all(&out_dir)?;
    let root = out_dir.join("work");
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    let project = root.join("project");
    let notes = root.join("notes-app");
    let lua_client = root.join("LuaClient");
    let lua_server = root.join("LuaServer");
    let lua_shared = root.join("LuaShared");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&lua_client).unwrap();
    fs::create_dir_all(&lua_server).unwrap();
    fs::create_dir_all(&lua_shared).unwrap();

    // ---- workspace fixtures -------------------------------------------------------------
    write_file(
        &project.join("src/main.rs"),
        "fn main() {\n    println!(\"hello\");\n}\n",
    );
    write_file(
        &project.join(".git/HEAD"),
        "ref: refs/heads/dev\n",
    );
    // `objects` and `refs` make this a repository of its own, so git resolves ignore rules
    // here instead of in whatever repository contains the output directory.
    fs::create_dir_all(project.join(".git/objects")).unwrap();
    fs::create_dir_all(project.join(".git/refs")).unwrap();
    write_file(
        &project.join("AGENTS.md"),
        "# 项目约定\n- 提交前运行 `cargo test --workspace`。\n- UI 文案使用简体中文，代码标识符使用英文。\n",
    );
    write_file(
        &project.join(".1z/memory/MEMORY.md"),
        "- [UI 技术栈](ui_stack.md) — 前端只使用 CPUI，不引入 Web 前端或 GPU 渲染依赖\n- [运行时](runtime.md) — 智能体运行时基于 pi-rust（rpi-agent / rpi-ai / rpi-tools / rpi-runtime）\n",
    );
    write_file(
        &project.join(".1z/memory/ui_stack.md"),
        "---\nname: UI 技术栈\ndescription: 前端只使用 CPUI，不引入 Web 前端或 GPU 渲染依赖\ntype: project\n---\n\n前端只使用 CPUI，不引入 Web 前端或 GPU 渲染依赖。\n",
    );
    write_file(
        &project.join(".1z/memory/runtime.md"),
        "---\nname: 运行时\ndescription: 智能体运行时基于 pi-rust（rpi-agent / rpi-ai / rpi-tools / rpi-runtime）\ntype: project\n---\n\n智能体运行时基于 pi-rust（rpi-agent / rpi-ai / rpi-tools / rpi-runtime）。\n",
    );
    write_file(
        &home.join("memory/MEMORY.md"),
        "- [回答风格](reply_style.md) — 回答保持简洁，默认使用中文\n- [工作方式](workflow.md) — 改动代码前先说明计划，完成后给出验证命令\n",
    );
    write_file(
        &home.join("memory/reply_style.md"),
        "---\nname: 回答风格\ndescription: 回答保持简洁，默认使用中文\ntype: user\n---\n\n回答保持简洁，默认使用中文。\n",
    );
    write_file(
        &home.join("memory/workflow.md"),
        "---\nname: 工作方式\ndescription: 改动代码前先说明计划，完成后给出验证命令\ntype: user\n---\n\n改动代码前先说明计划，完成后给出验证命令。\n",
    );
    write_file(
        &project.join(".agents/skills/code-review/SKILL.md"),
        "---\nname: code-review\ndescription: 审查当前改动或指定文件的正确性、边界条件与可维护性，并给出可执行的修改建议。\n---\n\n# Code Review\n\n1. 使用 `bash` 运行 `git diff` 或读取指定文件。\n2. 按「正确性 → 边界条件 → 可维护性」的顺序检查。\n3. 只报告真实存在的问题，并给出具体的修改建议与位置。\n",
    );
    write_file(
        &project.join(".agents/skills/ui-polish/SKILL.md"),
        "---\nname: ui-polish\ndescription: 按照 CodeBuddy、Cursor 等主流智能体 IDE 的审美打磨 CPUI 界面：间距、层级与交互反馈。\n---\n\n# UI Polish\n\n- 保持信息密度高但呼吸感清晰。\n- 交互控件必须有 hover / active 反馈与 tooltip。\n- 颜色从主题派生，同时验证浅色与深色模式。\n",
    );
    write_file(
        &home.join(".agents/skills/commit-message/SKILL.md"),
        "---\nname: commit-message\ndescription: 根据当前改动生成清晰、符合约定式提交规范的提交信息。\n---\n\n读取 `git diff --staged`，总结变更并输出一行标题与要点列表。\n",
    );
    let shared_explain = root.join("shared-skills/explain-code");
    write_file(
        &shared_explain.join("SKILL.md"),
        "---\nname: explain-code\ndescription: 逐层解释一段代码的作用、数据流与调用链，适合快速上手陌生模块。\n---\n\n先给出整体职责，再按调用顺序解释关键函数。\n",
    );

    // ---- config -------------------------------------------------------------------------
    let paths = onez_core::AppPaths::at(&home);
    onez_core::skills::link_skill_dir(&paths.user_skills_dir(), &shared_explain).unwrap();
    let mut config = onez_core::AppConfig::default();
    config.user_name = "miraclerhe".into();
    config.appearance = onez_core::AppearancePref::Light;
    config
        .upsert_provider(&ProviderForm {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            api: "openai-completions".into(),
            base_url: "https://api.deepseek.com".into(),
            api_key: "sk-demo-key".into(),
            models: vec![
                ProviderModelForm {
                    id: "deepseek-chat".into(),
                    context_window: "1M".into(),
                    thinking_levels: "off,low,medium,high".into(),
                    supports_images: true,
                },
                ProviderModelForm {
                    id: "deepseek-reasoner".into(),
                    context_window: "1M".into(),
                    thinking_levels: "off,high".into(),
                    supports_images: true,
                },
            ],
        })
        .unwrap();
    config.add_workspace(&project);
    config.add_workspace(&notes);
    config.add_workspace(&lua_client);
    config.add_workspace(&lua_server);
    config.add_workspace(&lua_shared);
    config.last_workspace = Some(project.to_string_lossy().to_string());
    config.save(&paths).unwrap();
    // Global MCP config is reused from CodeBuddy's shared ~/.codebuddy/mcp.json.
    write_file(
        &home.join(".codebuddy").join("mcp.json"),
        r#"{
  // CodeBuddy shared MCP config (JSONC)
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "E:\\aigc\\1z"]
    },
    "browser": {
      "command": "uvx",
      "args": ["mcp-server-fetch"]
    },
    "tapd": {
      "url": "http://localhost:9000/mcp",
      "transportType": "http"
    },
    "fastsh": {
      "command": "fastsh.exe",
      "args": ["mcp"]
    }
  }
}
"#,
    );

    // ---- sessions -----------------------------------------------------------------------
    let ts = now_ms();
    for (workspace, title, age_ms) in [
        (&lua_client, "LuaClient: 角色移动同步", 30 * 60 * 1000),
        (&lua_server, "LuaClient: 房间匹配踢人", 20 * 60 * 1000),
        (&lua_shared, "LuaClient: 公共配置加载", 10 * 60 * 1000),
    ] {
        let mut session = onez_core::Session::new(workspace);
        session.title = title.into();
        session.created_at = ts - age_ms - 60_000;
        session.updated_at = ts - age_ms;
        session.messages = vec![user("检查这个模块的入口", ts - age_ms)];
        save_session(&home, &session);
    }
    let mut active = onez_core::Session::new(&project);
    active.title = "分析工程代码结构".into();
    active.mcp_overrides.insert("browser".into(), false);
    active.created_at = ts - 3 * 3600 * 1000;
    active.updated_at = ts - 120 * 1000;
    active.model = Some("deepseek/deepseek-chat".into());
    active.messages = vec![
        user("帮我梳理一下这个项目的工程结构，并说明主要模块如何协作。", ts - 600_000),
        assistant(
            "deepseek-chat",
            ts - 590_000,
            vec![
                thinking("先读取顶层目录和两个 crate 的入口文件，确认模块划分之后再给出结构说明。\n需要注意 onez-core 负责无界面的智能体运行时，onez-desktop 只做渲染。"),
                Content::text("我先看一下项目的目录结构和入口文件。"),
                tool_call("call_read_1", "read", serde_json::json!({"path": "crates/onez-core/src/lib.rs"})),
                tool_call("call_read_2", "read", serde_json::json!({"path": "crates/onez-desktop/src/main.rs"})),
            ],
        ),
        tool_result("call_read_1", "read", "//! 1z core: the headless agent runtime behind the 1z desktop app.\n\npub mod agent;\npub mod config;\npub mod markdown;\npub mod memory;\npub mod paths;\npub mod prompt;\npub mod session;\npub mod skills;\npub mod tools;\npub mod util;", false, ts - 588_000),
        tool_result("call_read_2", "read", "fn main() -> Result<(), cpui::Error> {\n    let paths = AppPaths::discover();\n    let app = OnezApp::new(paths);\n    cpui::run(options, app)\n}", false, ts - 587_000),
        assistant(
            "deepseek-chat",
            ts - 560_000,
            vec![
                Content::text("## 工程结构概览\n\n这个仓库由两个 crate 组成，职责清晰：\n\n- `crates/onez-core`：无界面的智能体内核，负责配置、技能、记忆、会话与运行服务。\n- `crates/onez-desktop`：基于 **CPUI** 的桌面界面，按帧重绘，只在状态变化时更新。\n\n核心执行链路如下：\n\n```rust\nOnezApp::send_current()\n    -> AgentService::start_run()\n    -> pi-rust Agent::prompt()\n    -> rpi-ai Provider::stream_simple()\n```\n\n> 所有模型调用都通过 `rpi-runtime` 解析凭证，界面层不需要关心协议差异。"),
                tool_call(
                    "call_edit_1",
                    "edit",
                    serde_json::json!({
                        "path": "README.md",
                        "edits": [
                            {
                                "oldText": "## 启动\n\ncargo run",
                                "newText": "## 快速开始\n\ncargo run --release -p onez-desktop"
                            }
                        ]
                    }),
                ),
            ],
        ),
        tool_result("call_edit_1", "edit", "Successfully replaced 1 block in README.md", false, ts - 558_000),
        assistant(
            "deepseek-chat",
            ts - 540_000,
            vec![Content::text("### 模块如何协作\n\n1. **界面层**：`OnezApp` 收集输入并调用 `AgentService`，通过 `UiEvent` 接收流式事件。\n2. **运行服务**：在 Tokio 运行时中驱动 pi-rust 的 `Agent`，支持运行中直接 Steer 追加消息以及停止。\n3. **扩展能力**：`skills` 与 `memory` 按用户级 / 项目级加载，每轮对话前重新组装系统提示词。\n\n已同步更新 `README.md` 的结构说明。接下来可以继续补充各模块的职责细节。")],
        ),
        user("把 README 的运行说明补全，并给出最小启动命令。", ts - 400_000),
        assistant(
            "deepseek-chat",
            ts - 390_000,
            vec![Content::text("已在 `README.md` 中补充运行说明：\n\n- **准备环境**：Rust 1.88+，以及可用的模型凭证（如 `DEEPSEEK_API_KEY`）。\n- **启动应用**：\n\n```bash\ncargo run --release -p onez-desktop\n```\n\n- **运行测试**：\n\n```bash\ncargo test --workspace\n```\n\n首次启动后，在左下角「设置 → 模型」中添加服务商与 API Key 即可开始对话。")],
        ),
    ];
    active.trace = onez_core::session::SessionTrace {
        recorded: true,
        turns: 2,
        model_ms: 26_600,
        tool_ms: 1_600,
        wait_user_ms: 0,
        first_reply_ms: vec![9_800, 12_400],
        first_token_ms: vec![1_300, 1_100],
        turn_traces: vec![
            onez_core::session::TurnTrace {
                turn: 1,
                duration_ms: 18_000,
                model_ms: 14_200,
                tool_ms: 1_600,
                first_reply_ms: Some(9_800),
                first_token_ms: Some(1_300),
                mode: None,
                events: vec![
                    onez_core::session::TraceEvent::Model {
                        at_ms: 9_800,
                        elapsed_ms: 8_900,
                        first_token_ms: Some(1_300),
                        input_tokens: 12_400,
                        output_tokens: 860,
                        tool_calls: 2,
                        stop_reason: "toolUse".into(),
                        error: None,
                    },
                    onez_core::session::TraceEvent::Tool {
                        at_ms: 10_400,
                        name: "read".into(),
                        summary: r#"{"path":"crates/onez-core/src/lib.rs"}"#.into(),
                        elapsed_ms: 620,
                        is_error: false,
                    },
                    onez_core::session::TraceEvent::Tool {
                        at_ms: 10_500,
                        name: "read".into(),
                        summary: r#"{"path":"crates/onez-desktop/src/main.rs"}"#.into(),
                        elapsed_ms: 640,
                        is_error: false,
                    },
                    onez_core::session::TraceEvent::Model {
                        at_ms: 13_500,
                        elapsed_ms: 2_300,
                        first_token_ms: Some(1_100),
                        input_tokens: 14_800,
                        output_tokens: 1_420,
                        tool_calls: 1,
                        stop_reason: "toolUse".into(),
                        error: None,
                    },
                    onez_core::session::TraceEvent::Tool {
                        at_ms: 14_000,
                        name: "edit".into(),
                        summary: r#"{"path":"README.md"}"#.into(),
                        elapsed_ms: 400,
                        is_error: false,
                    },
                    onez_core::session::TraceEvent::Model {
                        at_ms: 17_600,
                        elapsed_ms: 3_000,
                        first_token_ms: Some(1_000),
                        input_tokens: 18_200,
                        output_tokens: 1_260,
                        tool_calls: 0,
                        stop_reason: "stop".into(),
                        error: None,
                    },
                ],
            },
            onez_core::session::TurnTrace {
                turn: 2,
                duration_ms: 13_000,
                model_ms: 12_400,
                tool_ms: 0,
                first_reply_ms: Some(12_400),
                first_token_ms: Some(1_100),
                mode: None,
                events: vec![onez_core::session::TraceEvent::Model {
                    at_ms: 12_400,
                    elapsed_ms: 12_400,
                    first_token_ms: Some(1_100),
                    input_tokens: 19_400,
                    output_tokens: 1_520,
                    tool_calls: 0,
                    stop_reason: "stop".into(),
                    error: None,
                }],
            },
        ],
        ..Default::default()
    };
    // Give the assistant messages token usage so the action row shows token totals.
    let mut first_turn_tokens = 390_841_i64;
    for message in active.messages.iter_mut() {
        if let AgentMessage::Assistant(assistant) = message {
            let tokens = if assistant.content.iter().any(|block| matches!(block, Content::ToolCall(_))) {
                0
            } else if first_turn_tokens > 0 && assistant.timestamp < ts - 300_000 {
                let take = first_turn_tokens;
                first_turn_tokens = 0;
                take
            } else {
                433_021
            };
            assistant.usage.total_tokens = tokens;
            assistant.usage.input = tokens / 5;
            assistant.usage.output = tokens - tokens / 5;
        }
    }
    save_session(&home, &active);

    let mut older = onez_core::Session::new(&project);
    older.title = "提取公共的错误处理逻辑".into();
    older.created_at = ts - 26 * 3600 * 1000;
    older.updated_at = ts - 26 * 3600 * 1000;
    older.messages = vec![
        user("把重复的错误处理提取成公共函数。", ts - 26 * 3600 * 1000),
        assistant("deepseek-chat", ts - 26 * 3600 * 1000 + 8000, vec![Content::text("已完成重构，并补充了单元测试。")]),
    ];
    save_session(&home, &older);

    let mut other = onez_core::Session::new(&notes);
    other.title = "给笔记应用添加标签筛选".into();
    other.created_at = ts - 5 * 3600 * 1000;
    other.updated_at = ts - 5 * 3600 * 1000;
    other.messages = vec![
        user("给笔记列表添加标签筛选功能。", ts - 5 * 3600 * 1000),
        assistant("deepseek-chat", ts - 5 * 3600 * 1000 + 5000, vec![Content::text("已添加标签筛选栏，支持多选与清除。")]),
    ];
    save_session(&home, &other);

    let mut tool_demo = onez_core::Session::new(&project);
    tool_demo.title = "阅读入口文件并总结启动方式".into();
    tool_demo.created_at = ts - 50_000;
    tool_demo.updated_at = ts - 30_000;
    tool_demo.messages = vec![
        user("读一下 README 和入口文件，告诉我怎么启动应用。", ts - 60_000),
        assistant(
            "deepseek-chat",
            ts - 55_000,
            vec![
                thinking("需要先确认 README 里的运行说明，再看 main.rs 的启动流程。\n\n用户想知道怎么启动应用，所以先读取 README.md，看看有没有现成的运行命令。如果有 cargo run 之类的说明，就可以直接总结给用户；如果没有，再去检查 Cargo.toml 里的二进制入口以及 main.rs 的参数解析。\n\n另外也可以顺便确认依赖是否需要额外的环境变量，比如模型凭证或工作区路径配置，避免给出的启动步骤不完整。\n\n先读取文件，再根据结果决定是否需要补充其他信息。"),
                Content::text("我先读取两个关键文件。"),
                tool_call("demo_read_1", "read", serde_json::json!({"path": "README.md"})),
                tool_call("demo_bash_1", "bash", serde_json::json!({"command": "cargo metadata --no-deps --format-version 1"})),
            ],
        ),
        tool_result("demo_read_1", "read", "# 1z\n\n基于 pi-rust 与 CPUI 的桌面智能体应用。\n\n## 启动\n\ncargo run --release -p onez-desktop", false, ts - 53_000),
        tool_result("demo_bash_1", "bash", "error: could not find `Cargo.toml` in current directory", true, ts - 52_000),
        assistant(
            "deepseek-chat",
            ts - 40_000,
            vec![Content::text("启动方式很简单：在仓库根目录执行下面的命令即可。\n\n```bash\ncargo run --release -p onez-desktop\n```\n\n- 首次启动会自动读取 `~/.1z/config.json`。\n- 在「设置 → 模型」里添加服务商和 API Key 后即可开始对话。")],
        ),
    ];
    save_session(&home, &tool_demo);

    config.last_session = Some(active.id.clone());
    config.save(&paths).unwrap();

    // ---- screenshots --------------------------------------------------------------------
    let mut app = OnezApp::new(paths.clone());
    // Multiple workspaces with badges in the sidebar (some with colliding folder names).
    for ws in [&lua_client, &lua_server, &lua_shared] {
        app.expanded_ws.insert(ws.to_string_lossy().to_string());
    }
    render(&mut app, &out_dir, "00_workspaces_light.png", true)?;
    render(&mut app, &out_dir, "00_workspaces_dark.png", false)?;
    // Time grouping repeats the workspace badge on each conversation row.
    app.sidebar_mode = onez_desktop::app::SidebarMode::ByTime;
    render(&mut app, &out_dir, "00_workspaces_time_light.png", true)?;

    // 01/02: welcome screen.
    app.sidebar_mode = onez_desktop::app::SidebarMode::ByWorkspace;
    app.new_task();
    app.page = Page::Task;
    render(&mut app, &out_dir, "01_welcome_light.png", true)?;
    render(&mut app, &out_dir, "02_welcome_dark.png", false)?;

    // 03/04: conversation screen.
    app.open_session(&active.id);
    app.right_tab = RightTab::Overview;
    render(&mut app, &out_dir, "03_chat_light.png", true)?;
    render(&mut app, &out_dir, "04_chat_dark.png", false)?;

    // 16: an image attached to the composer, ready to send with the next prompt.
    app.attach_image_bytes(&sample_image_png(), "layout-preview.png")
        .unwrap();
    app.input = "帮我看看这个页面布局有什么问题".into();
    render(&mut app, &out_dir, "16_image_light.png", true)?;
    app.pending_images.clear();
    app.input.clear();

    // 17: a conversation with an image the user sent earlier.
    let mut image_session = onez_core::Session::new(&project);
    image_session.title = "检查页面布局截图".into();
    image_session.created_at = ts - 40_000;
    image_session.updated_at = ts - 20_000;
    let image = onez_core::image::image_content_from_bytes(&sample_image_png()).unwrap();
    image_session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Blocks(vec![
                Content::text("帮我看看这个页面布局有什么问题"),
                Content::Image(image),
            ]),
            ts - 35_000,
        )),
        assistant(
            "deepseek-chat",
            ts - 25_000,
            vec![Content::text(
                "从截图看，主要问题有三点：\n\n1. 左侧边栏与主内容区之间的间距偏窄，标题行显得拥挤。\n2. 顶部工具栏按钮没有按功能分组，视觉上缺少层级。\n3. 卡片圆角与内边距比例不一致，建议统一为 `12px` 圆角与 `16px` 内边距。",
            )],
        ),
    ];
    save_session(&home, &image_session);
    app.open_session(&image_session.id);
    app.right_tab = RightTab::Overview;
    render(&mut app, &out_dir, "17_image_chat_light.png", true)?;
    app.open_session(&active.id);
    app.right_tab = RightTab::Overview;

    // 03b: conversation with folded process (thinking + tool calls collapsed into one line).
    app.open_session(&tool_demo.id);
    render(&mut app, &out_dir, "03b_tool_cards_light.png", true)?;
    // 03c: the same turn with the process expanded. Thinking and the tool calls stay folded as
    // one-line rows; clicking a row reveals its reasoning, arguments or output.
    app.expanded_turns.insert(format!("{}:0", tool_demo.id));
    render(&mut app, &out_dir, "03c_process_expanded_light.png", true)?;
    app.expanded_turns.clear();
    app.open_session(&active.id);
    app.right_tab = RightTab::Overview;

    // 05: a turn in progress: "执行中 12s" header with the streaming answer below, plus a
    // pending steered follow-up waiting to be injected.
    if let Some(session) = app.session.as_mut() {
        session.messages.push(user(
            "把刚才提到的模块协作关系整理成一张流程图",
            ts - 12_000,
        ));
    }
    app.input = "顺便在 README 里补一段架构说明".into();
    let mut run = RunUi::default();
    run.pending_steers = vec![user("再补充一段 README 运行说明", ts - 2_000)];
    let mut streaming = AssistantMessage::empty(
        Api::OpenaiCompletions,
        "deepseek",
        "deepseek-chat",
        ts,
    );
    streaming.content = vec![
        thinking("先运行整个工作区的测试确认当前基线，再把模块协作关系整理成流程图，最后补充 README 的运行说明。"),
        Content::text("## 模块协作流程\n\n界面层与运行服务通过事件队列解耦，**执行过程与思考过程默认折叠**，界面只展示正式回答；"),
    ];
    run.streaming = Some(streaming);
    app.runs.insert(active.id.clone(), run);
    render(&mut app, &out_dir, "05_running_queue_light.png", true)?;
    app.runs.clear();
    app.input.clear();
    // Restore the persisted session (drop the temporary user message and run state).
    app.open_session(&active.id);

    // 06: inspector changes tab.
    app.right_tab = RightTab::Changes;
    render(&mut app, &out_dir, "06_changes_light.png", true)?;
    // 06b: inspector prompt tab showing the assembled system prompt.
    app.right_tab = RightTab::Config;
    render(&mut app, &out_dir, "14_prompt_light.png", true)?;
    // 15: inspector trace tab showing recorded durations, turns, tools and tokens.
    app.right_tab = RightTab::Trace;
    render(&mut app, &out_dir, "15_trace_light.png", true)?;
    app.right_tab = RightTab::Overview;

    // 07: skills page.
    app.page = Page::Skills;
    render(&mut app, &out_dir, "07_skills_light.png", true)?;

    // 08: memory page.
    app.page = Page::Memory;
    render(&mut app, &out_dir, "08_memory_light.png", true)?;

    // 09: settings page.
    app.page = Page::Settings;
    render(&mut app, &out_dir, "09_settings_light.png", true)?;

    // 10/11: slash completion and active skill hint on the welcome composer.
    app.new_task();
    app.page = Page::Task;
    // Preview the recent section, compact Skills preview and "show more" row on this screenshot.
    let saved_skills = app.context.skills.skills.clone();
    let saved_recent = app.config.recent_skills.clone();
    app.config.recent_skills = vec!["code-review".into()];
    for (name, description) in [
        (
            "frontend-design",
            "Create distinctive, production-grade frontend interfaces with high design quality.",
        ),
        (
            "wecom-unified",
            "企业微信全能套件，覆盖通讯录、文档、在线表格、智能表格、日程与会议。",
        ),
        (
            "8000-software-compliance",
            "企业内部「软件合规风险」统一处理技能，覆盖巡检提醒后的全部典型场景。",
        ),
    ] {
        app.context.skills.skills.push(onez_core::skills::Skill {
            name: name.into(),
            description: description.into(),
            content: String::new(),
            file_path: project.join(".agents").join("skills").join(name).join("SKILL.md"),
            scope: onez_core::skills::SkillScope::User,
            disable_model_invocation: false,
            link_target: None,
        });
    }
    app.input = "/".into();
    render(&mut app, &out_dir, "10_slash_light.png", true)?;
    app.context.skills.skills = saved_skills;
    app.config.recent_skills = saved_recent;
    app.input = "/code-review 帮我检查 crates/onez-core/src/agent.rs".into();
    render(&mut app, &out_dir, "11_skill_hint_light.png", true)?;
    app.input.clear();

    // 12: skill editor dialog.
    let edited_skill = app
        .context
        .skills
        .skills
        .iter()
        .find(|skill| skill.name == "code-review")
        .cloned()
        .unwrap_or_else(|| app.context.skills.skills[0].clone());
    app.skill_form = Some(SkillForm {
        name: edited_skill.name.clone(),
        description: edited_skill.description.clone(),
        instructions: edited_skill.content.clone(),
        error: None,
        skill: edited_skill,
    });
    render(&mut app, &out_dir, "12_skill_dialog_light.png", true)?;
    app.skill_form = None;

    // 13: provider dialog.
    app.page = Page::Settings;
    app.provider_form = Some(ProviderFormEdit {
        editing: false,
        form: ProviderForm {
            id: "openrouter".into(),
            name: "OpenRouter".into(),
            api: "openai-completions".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: "sk-or-demo".into(),
            models: vec![
                ProviderModelForm {
                    id: "anthropic/claude-sonnet-4.5".into(),
                    context_window: "200K".into(),
                    thinking_levels: "off,low,medium,high".into(),
                    supports_images: true,
                },
                ProviderModelForm {
                    id: "openai/gpt-5".into(),
                    context_window: "400K".into(),
                    thinking_levels: "off,minimal,low,medium,high".into(),
                    supports_images: true,
                },
            ],
        },
        error: None,
    });
    render(&mut app, &out_dir, "13_provider_dialog_light.png", true)?;
    app.provider_form = None;

    // 18: work mode settings.
    app.settings_section = SettingsSection::Modes;
    app.config.role = "游戏客户端开发：负责战斗模块的客户端逻辑与表现".into();
    render(&mut app, &out_dir, "18_settings_modes_light.png", true)?;

    // 19: PTC conversation with a snapshot and rollback confirmation.
    app.page = Page::Task;
    app.open_session(&active.id);
    let checkpoint = onez_core::checkpoint::create(&paths, &project, &active.id)?;
    write_file(&project.join("tools/scan_assets.py"), "print('scan')\n");
    write_file(&project.join("README.md"), "# demo\n\n整理后的说明。\n");
    if let Some(session) = app.session.as_mut() {
        session.mode = WorkMode::Ptc;
        session.mode_state = ModeState {
            checkpoint: Some(checkpoint.commit.clone()),
            rolled_back: false,
        };
    }
    app.right_tab = RightTab::Changes;
    render(&mut app, &out_dir, "23_ptc_changes_light.png", true)?;

    // 22: rollback confirmation.
    app.begin_rollback_run();
    render(&mut app, &out_dir, "22_rollback_dialog_light.png", true)?;
    app.cancel_rollback_run();

    // 24: blank mode has no system prompt.
    if let Some(session) = app.session.as_mut() {
        session.mode = WorkMode::Blank;
        session.mode_state = ModeState::default();
    }
    app.right_tab = RightTab::Config;
    render(&mut app, &out_dir, "24_blank_prompt_light.png", true)?;

    println!(
        "fixtures in {} (workspace {})",
        display_path(&home),
        display_path(&project)
    );
    Ok(())
}
