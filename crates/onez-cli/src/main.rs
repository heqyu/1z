//! Minimal CLI frontend sharing the daemon protocol with the desktop UI.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use onez_core::ask_user::{QuestionAnswer, UserQuestion};
use onez_core::daemon::{
    connect_or_spawn, stop_daemon, DaemonClient, PendingQuestionRequest, PushEvent, Request, Response,
};
use onez_core::session::Session;
use onez_core::types::{AgentMessage, Content};
use onez_core::{AppPaths, SessionModelConfig, WorkMode};

fn usage() {
    println!(
        "1z-cli — 1z command line frontend (connects to the local 1z-daemon)\n\n\
         USAGE:\n  \
         1z-cli run [--workspace <dir>] [--session <id>] [--mode <mode>] <prompt...>\n  \
         1z-cli chat [--workspace <dir>] [--session <id>] [--mode <mode>]\n  \
         1z-cli list\n  \
         1z-cli abort <session-id>\n  \
         1z-cli stop\n  \
         1z-cli ping\n\n\
         MODES (--mode / -m，省略时沿用会话自身的模式，新会话为 collab):\n  \
         collab          人机协作：{}\n  \
         ptc             PTC：{}\n  \
         blank           空白：{}\n\n\
         CHAT COMMANDS:\n  \
         /new            开始一个新会话\n  \
         /id             显示当前会话 id、工作区与工作模式\n  \
         /mode [<mode>]  查看或选择工作模式\n  \
         /exit           退出（/quit 同义）\n  \
         /help           显示帮助",
        WorkMode::Collab.description(),
        WorkMode::Ptc.description(),
        WorkMode::Blank.description(),
    );
}

fn parse_mode(value: &str) -> Result<WorkMode, String> {
    WorkMode::parse(value)
        .ok_or_else(|| format!("未知工作模式：{value}（可选 collab / ptc / blank）"))
}

fn assistant_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            Content::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn cmd_ping(client: &DaemonClient) -> Result<(), String> {
    match client.request(Request::Ping)? {
        Response::Ok => {
            println!("daemon: ok");
            Ok(())
        }
        other => Err(format!("unexpected response: {other:?}")),
    }
}

fn cmd_list(client: &DaemonClient) -> Result<(), String> {
    let sessions = client.list_sessions()?;
    if sessions.is_empty() {
        println!("no sessions");
        return Ok(());
    }
    for session in sessions {
        println!(
            "{}\t{}\t{}\t{} msgs",
            session.id,
            session.title.replace('\n', " "),
            session.workspace,
            session.message_count
        );
    }
    Ok(())
}

/// Parses a terminal reply for one question. `None` means the user chose to skip the batch.
fn parse_cli_answer(raw: &str, question: &UserQuestion) -> Option<QuestionAnswer> {
    let trimmed = raw.trim();
    if matches!(trimmed.to_ascii_lowercase().as_str(), "s" | "skip" | "/skip") {
        return None;
    }
    if trimmed.is_empty() {
        return Some(QuestionAnswer::default());
    }
    let mut selected = Vec::new();
    let mut all_indices = !trimmed.is_empty();
    for part in trimmed.split([',', '，', '、', ' ']).filter(|p| !p.is_empty()) {
        match part.parse::<usize>() {
            Ok(n) if n >= 1 && n <= question.options.len() => {
                let label = question.options[n - 1].label.clone();
                if !selected.contains(&label) {
                    selected.push(label);
                }
            }
            _ => {
                all_indices = false;
                break;
            }
        }
    }
    if all_indices && !selected.is_empty() {
        if !question.multi_select && selected.len() > 1 {
            selected.truncate(1);
        }
        return Some(QuestionAnswer {
            selected,
            custom: None,
        });
    }
    Some(QuestionAnswer {
        selected: Vec::new(),
        custom: Some(trimmed.to_string()),
    })
}

fn read_stdin_line(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
    }
}

/// Interactively prompts for a `AskUserQuestion` batch on the terminal. Handles EOF by skipping
/// so non-interactive / piped runs never hang forever.
fn prompt_question_on_terminal(
    client: &DaemonClient,
    session_id: &str,
    request: &PendingQuestionRequest,
) -> Result<(), String> {
    println!("\n1z 向你提问：");
    let mut answers = Vec::with_capacity(request.questions.len());
    for (index, question) in request.questions.iter().enumerate() {
        println!("  [{}] {}", question.header, question.question);
        for (i, option) in question.options.iter().enumerate() {
            if option.description.trim().is_empty() {
                println!("    {}) {}", i + 1, option.label);
            } else {
                println!("    {}) {} — {}", i + 1, option.label, option.description);
            }
        }
        let hint = if question.multi_select {
            format!(
                "  第 {}/{} 题（可多选，逗号分隔序号；自定义答案直接输入文字；回车跳过本题；s 跳过整批）: ",
                index + 1,
                request.questions.len()
            )
        } else {
            format!(
                "  第 {}/{} 题（输入序号 1-{}；或自定义文字；回车跳过本题；s 跳过整批）: ",
                index + 1,
                request.questions.len(),
                question.options.len()
            )
        };
        match read_stdin_line(&hint) {
            Some(line) => match parse_cli_answer(&line, question) {
                Some(answer) => answers.push(answer),
                None => {
                    return skip_pending(client, session_id, &request.question_id);
                }
            },
            None => {
                eprintln!("\n（标准输入已关闭，自动跳过本次提问）");
                return skip_pending(client, session_id, &request.question_id);
            }
        }
    }
    match client.answer_question(session_id, &request.question_id, answers) {
        Ok(()) => Ok(()),
        Err(err) if err.contains("已处理") || err.contains("已失效") => {
            println!("  （该问题已在其他客户端作答或已结束，继续运行）");
            Ok(())
        }
        Err(err) => Err(format!("提交回答失败：{err}")),
    }
}

fn skip_pending(client: &DaemonClient, session_id: &str, question_id: &str) -> Result<(), String> {
    match client.skip_question(session_id, question_id) {
        Ok(()) => Ok(()),
        Err(err) if err.contains("已处理") || err.contains("已失效") => Ok(()),
        Err(err) => Err(format!("跳过提问失败：{err}")),
    }
}

fn run_turn(
    client: &DaemonClient,
    session: &Session,
    workspace: &Path,
    prompt: String,
    mode: Option<WorkMode>,
) -> Result<(), String> {
    let session_id = session.id.clone();
    let (tx, rx) = mpsc::channel::<PushEvent>();
    // Each interactive turn has its own receiver. Close its socket on every exit path.
    let _subscription = client.subscribe_scoped(move |push| {
        let _ = tx.send(push);
    })?;
    let mut handled_question_ids: Vec<String> = Vec::new();
    client.start_run_in_mode(
        &session_id,
        workspace,
        prompt,
        Vec::new(),
        session.mcp_overrides.clone(),
        session.disabled_skills.clone(),
        None,
        SessionModelConfig::default(),
        mode,
    )?;
    loop {
        match rx.recv_timeout(Duration::from_secs(300)) {
            Ok(PushEvent::Snapshot(snapshot)) => {
                for run in &snapshot.runs {
                    if run.session_id == session_id {
                        if let Some(request) = &run.pending_question {
                            if !handled_question_ids.contains(&request.question_id) {
                                handled_question_ids.push(request.question_id.clone());
                                prompt_question_on_terminal(client, &session_id, request)?;
                            }
                        }
                    }
                }
            }
            Ok(PushEvent::Event(wire)) => {
                use onez_core::daemon::{UiEventWire, WireAgentEvent};
                match wire {
                    UiEventWire::QuestionRequested {
                        session_id: sid,
                        request,
                    } if sid == session_id => {
                        if !handled_question_ids.contains(&request.question_id) {
                            handled_question_ids.push(request.question_id.clone());
                            prompt_question_on_terminal(client, &session_id, &request)?;
                        }
                    }
                    UiEventWire::QuestionResolved {
                        session_id: sid,
                        question_id,
                        ..
                    } if sid == session_id => {
                        handled_question_ids.retain(|id| id != &question_id);
                    }
                    UiEventWire::TurnStarted { session_id: sid, text } if sid == session_id => {
                        println!("> {text}");
                    }
                    UiEventWire::TodosUpdated {
                        session_id: sid,
                        todos,
                    } if sid == session_id => {
                        println!(
                            "  · 任务进度  {}",
                            onez_core::todo::format_todo_summary_zh(&todos)
                        );
                        let _ = std::io::stdout().flush();
                    }
                    UiEventWire::Agent { session_id: sid, event } if sid == session_id => {
                        match event {
                            WireAgentEvent::ToolExecutionStart { tool_name, .. } => {
                                println!("  · {tool_name}");
                                let _ = std::io::stdout().flush();
                            }
                            WireAgentEvent::MessageEnd {
                                message: AgentMessage::Assistant(assistant),
                            } => {
                                let text = assistant_text(&assistant.content);
                                if !text.trim().is_empty() {
                                    println!("{text}");
                                }
                            }
                            _ => {}
                        }
                    }
                    UiEventWire::RunFinished {
                        session_id: finished,
                        error,
                        aborted,
                        ..
                    } if finished == session_id => {
                        if let Some(error) = error {
                            eprintln!("error: {error}");
                            return Err(error);
                        }
                        if aborted {
                            return Err("本轮已中止".into());
                        }
                        return Ok(());
                    }
                    UiEventWire::RunFailed {
                        session_id: failed,
                        error,
                    } if failed == session_id => {
                        eprintln!("error: {error}");
                        return Err(error);
                    }
                    _ => {}
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err("等待后台运行超时".into());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("后台事件连接已断开（daemon 可能已退出）".into());
            }
        }
    }
}

fn resolve_workspace(workspace: Option<&Path>) -> Result<PathBuf, String> {
    let cwd = match workspace {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().map_err(|err| format!("无法获取当前目录：{err}"))?,
    };
    cwd.canonicalize()
        .map_err(|err| format!("无法访问工作区 {}：{err}", cwd.display()))
}

fn cmd_run(client: &DaemonClient, args: &[String]) -> Result<(), String> {
    let mut workspace: Option<PathBuf> = None;
    let mut session_id: Option<String> = None;
    let mut mode: Option<WorkMode> = None;
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--workspace" | "-C" => {
                index += 1;
                let Some(dir) = args.get(index) else {
                    return Err("--workspace 需要一个目录参数".into());
                };
                workspace = Some(PathBuf::from(dir));
            }
            "--session" | "-s" => {
                index += 1;
                let Some(id) = args.get(index) else {
                    return Err("--session 需要一个会话 id".into());
                };
                session_id = Some(id.clone());
            }
            "--mode" | "-m" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("--mode 需要一个工作模式".into());
                };
                mode = Some(parse_mode(value)?);
            }
            other => prompt_parts.push(other.to_string()),
        }
        index += 1;
    }
    let prompt = prompt_parts.join(" ");
    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err("缺少提示词".into());
    }

    let (session, workspace_path) = match session_id {
        Some(id) => {
            let session = client
                .load_session(&id)?
                .ok_or_else(|| format!("找不到会话：{id}"))?;
            let ws = session.workspace.clone();
            (session, PathBuf::from(ws))
        }
        None => {
            let cwd = resolve_workspace(workspace.as_deref())?;
            let session = Session::new(&cwd);
            (session, cwd)
        }
    };
    println!("session: {}", session.id);
    run_turn(client, &session, &workspace_path, prompt, mode)
}

fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

fn parse_chat_args(
    args: &[String],
) -> Result<(Option<PathBuf>, Option<String>, Option<WorkMode>), String> {
    let mut workspace: Option<PathBuf> = None;
    let mut session_id: Option<String> = None;
    let mut mode: Option<WorkMode> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--workspace" | "-C" => {
                index += 1;
                let Some(dir) = args.get(index) else {
                    return Err("--workspace 需要一个目录参数".into());
                };
                workspace = Some(PathBuf::from(dir));
            }
            "--session" | "-s" => {
                index += 1;
                let Some(id) = args.get(index) else {
                    return Err("--session 需要一个会话 id".into());
                };
                session_id = Some(id.clone());
            }
            "--mode" | "-m" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("--mode 需要一个工作模式".into());
                };
                mode = Some(parse_mode(value)?);
            }
            other => return Err(format!("未知参数：{other}（使用 --help 查看用法）")),
        }
        index += 1;
    }
    Ok((workspace, session_id, mode))
}

fn cmd_chat(client: &DaemonClient, args: &[String]) -> Result<(), String> {
    let (workspace, session_id, mut mode) = parse_chat_args(args)?;
    let cwd = resolve_workspace(workspace.as_deref())?;
    let mut session = match session_id {
        Some(id) => client
            .load_session(&id)?
            .ok_or_else(|| format!("找不到会话：{id}"))?,
        None => Session::new(&cwd),
    };
    let mut workspace_path = {
        let ws = session.workspace.clone();
        if ws.is_empty() {
            cwd.clone()
        } else {
            PathBuf::from(ws)
        }
    };

    println!("1z-cli chat — 输入内容开始对话，/help 查看命令，/exit 退出");
    println!(
        "session: {}  workspace: {}  mode: {}",
        session.id,
        display_path(&workspace_path),
        mode.unwrap_or(session.mode).id()
    );

    while let Some(line) = read_stdin_line("\n> ") {
        let line = line.as_str();
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        match input {
            "/exit" | "/quit" | ":q" => break,
            "/help" => {
                println!(
                    "/new  开始新会话\n/id   显示当前会话 id、工作区与工作模式\n/mode [collab|ptc|blank] 查看或选择工作模式\n/exit 退出"
                );
                continue;
            }
            "/id" => {
                println!("session: {}", session.id);
                println!("workspace: {}", display_path(&workspace_path));
                println!("mode: {}", mode.unwrap_or(session.mode).id());
                continue;
            }
            "/mode" => {
                let current = mode.unwrap_or(session.mode);
                println!("mode: {} — {}", current.id(), current.description());
                continue;
            }
            "/new" => {
                session = Session::new(&cwd);
                workspace_path = cwd.clone();
                println!("已开始新会话：{}", session.id);
                continue;
            }
            _ => {}
        }
        if let Some(value) = input.strip_prefix("/mode ") {
            match parse_mode(value) {
                Ok(target) => {
                    let current = mode.unwrap_or(session.mode);
                    if !session.messages.is_empty() && !current.can_switch_to(target) {
                        println!(
                            "已有对话的会话不能从 {} 切换到 {}，先用 /new 开始新会话",
                            current.id(),
                            target.id()
                        );
                    } else {
                        mode = Some(target);
                        println!("mode: {} — {}", target.id(), target.description());
                    }
                }
                Err(err) => println!("{err}"),
            }
            continue;
        }
        // Reload from the daemon so per-session switches (MCP / skills) stay in sync.
        if let Ok(Some(latest)) = client.load_session(&session.id) {
            if !latest.workspace.is_empty() {
                workspace_path = PathBuf::from(&latest.workspace);
            }
            session = latest;
        }
        if let Err(err) = run_turn(client, &session, &workspace_path, input.to_string(), mode) {
            eprintln!("1z-cli: {err}");
        }
    }
    println!("\nbye");
    Ok(())
}

fn cmd_abort(client: &DaemonClient, args: &[String]) -> Result<(), String> {
    let Some(id) = args.first() else {
        return Err("缺少会话 id".into());
    };
    client.abort(id)?;
    println!("aborted: {id}");
    Ok(())
}

fn main() {
    let paths = AppPaths::discover();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        usage();
        return;
    };
    if matches!(command, "--help" | "-h" | "help") {
        usage();
        return;
    }
    if command == "stop" {
        match stop_daemon(&paths) {
            Ok(()) => println!("daemon stopped"),
            Err(err) => {
                eprintln!("1z-cli: {err}");
                std::process::exit(1);
            }
        }
        return;
    }
    let client = match connect_or_spawn(&paths) {
        Ok(client) => client,
        Err(err) => {
            eprintln!("1z-cli: {err}");
            std::process::exit(1);
        }
    };
    let result = match command {
        "ping" => cmd_ping(&client),
        "list" => cmd_list(&client),
        "run" => cmd_run(&client, &args[1..]),
        "chat" => cmd_chat(&client, &args[1..]),
        "abort" => cmd_abort(&client, &args[1..]),
        other => Err(format!("未知命令：{other}（使用 --help 查看用法）")),
    };
    if let Err(err) = result {
        eprintln!("1z-cli: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onez_core::ask_user::QuestionOption;

    fn question(multi: bool) -> UserQuestion {
        UserQuestion {
            question: "选哪个？".into(),
            header: "选择".into(),
            multi_select: multi,
            options: vec![
                QuestionOption {
                    label: "Alpha".into(),
                    description: String::new(),
                },
                QuestionOption {
                    label: "Beta".into(),
                    description: String::new(),
                },
            ],
        }
    }

    #[test]
    fn parses_indices_custom_and_skip() {
        assert_eq!(
            parse_cli_answer("2", &question(false)).unwrap(),
            QuestionAnswer {
                selected: vec!["Beta".into()],
                custom: None,
            }
        );
        assert_eq!(
            parse_cli_answer("1, 2", &question(true)).unwrap(),
            QuestionAnswer {
                selected: vec!["Alpha".into(), "Beta".into()],
                custom: None,
            }
        );
        assert_eq!(
            parse_cli_answer("我的自定义方案", &question(false)).unwrap(),
            QuestionAnswer {
                selected: Vec::new(),
                custom: Some("我的自定义方案".into()),
            }
        );
        assert!(parse_cli_answer("s", &question(false)).is_none());
        assert_eq!(
            parse_cli_answer("", &question(false)),
            Some(QuestionAnswer::default())
        );
    }
}
