//! Automatic session titles: the rename prompt lives in a Markdown file loaded on every new
//! session (user override `~/.1z/rename.md`, repository `prompts/rename.md`, built-in fallback),
//! so edits apply without rebuilding or restarting.

use std::path::PathBuf;

use crate::llm::provider::{CacheRetention, SimpleStreamOptions};
use crate::llm::types::{Content, Context, Message, StopReason, UserContent, UserMessage};

use crate::agent::RunBinding;
use crate::paths::AppPaths;
use crate::util::{now_ms, truncate_chars};

/// Built-in fallback used when no rename template file can be read from disk.
pub const DEFAULT_RENAME_TEMPLATE: &str = include_str!("../../../prompts/rename.md");

/// Default placeholder title of a brand-new session.
pub const UNTITLED_SESSION_TITLE: &str = "新任务";

/// Maximum characters kept from a generated title.
pub const MAX_TITLE_CHARS: usize = 32;

/// User-level override file (`~/.1z/rename.md`); takes precedence over the repository template.
pub fn user_rename_template_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("rename.md")
}

/// The rename template file currently in effect, or `None` when the built-in fallback is used.
pub fn rename_prompt_template_path(paths: &AppPaths) -> Option<PathBuf> {
    let user = user_rename_template_file(paths);
    if user.is_file() {
        return Some(user);
    }
    crate::prompt::repo_template_path("rename.md")
}

/// Reads the rename prompt template from disk so edits apply to the next new session without
/// rebuilding or restarting; falls back to the built-in Markdown copy when unavailable.
pub fn load_rename_prompt_template(paths: &AppPaths) -> String {
    rename_prompt_template_path(paths)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RENAME_TEMPLATE.to_string())
}

/// Whether `title` is still the default/untitled placeholder.
pub fn is_untitled(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.is_empty() || trimmed == UNTITLED_SESSION_TITLE
}

/// Title derived from the first user message when an automatic title is not available yet.
pub fn fallback_title_from_session(session: &crate::session::Session) -> Option<String> {
    let first = session.messages.iter().find_map(|message| match message {
        crate::engine::AgentMessage::User(user) => Some(user),
        _ => None,
    })?;
    let text = crate::skills::display_user_text(&crate::session::user_message_display_text(first));
    if text.trim().is_empty() && !crate::session::user_message_images(first).is_empty() {
        Some("图片".to_string())
    } else {
        Some(crate::util::title_from_prompt(&text))
    }
}

/// An auto-generated title may replace only the placeholder title or the fallback title derived
/// from the first message; a title the user renamed by hand is never overwritten.
pub fn should_apply_auto_title(
    session: &crate::session::Session,
    new_title: &str,
    fallback: &str,
) -> bool {
    let new_title = new_title.trim();
    if new_title.is_empty() {
        return false;
    }
    is_untitled(&session.title)
        || session.title == fallback.trim()
        || fallback_title_from_session(session).is_some_and(|current| session.title == current)
}

/// Whether the persisted session `session_id` still carries the default title (or does not exist
/// yet), meaning the next message is the first one of a new session.
pub fn session_is_untitled(paths: &AppPaths, session_id: &str) -> bool {
    match crate::session::SessionStore::from_paths(paths).load(session_id) {
        Some(session) => is_untitled(&session.title),
        None => true,
    }
}

/// Fills the rename template: `{{prompt}}` (or `{{message}}`) is replaced with the user's first
/// message; templates without a placeholder get the message appended.
pub fn build_rename_prompt(template: &str, prompt: &str) -> String {
    let template = template.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(template.len() + prompt.len());
    let mut rest = template.as_str();
    let mut filled = false;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find("}}") {
            let name = after_open[..close].trim();
            if name == "prompt" || name == "message" {
                out.push_str(prompt);
                filled = true;
                rest = &after_open[close + 2..];
                continue;
            }
        }
        out.push('{');
        rest = &rest[open + 1..];
    }
    out.push_str(rest);
    if !filled {
        format!("{}\n\n{prompt}", out.trim_end())
    } else {
        out.trim().to_string()
    }
}

/// Makes raw model output safe to store as a session title.
pub fn clean_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut text = line.trim_start_matches(|c: char| matches!(c, '#' | '>' | '-' | '*' | ' '));
    for prefix in [
        "会话标题：",
        "会话标题:",
        "标题：",
        "标题:",
        "Title:",
        "title:",
        "TITLE:",
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim_start();
            break;
        }
    }
    let text = text.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\''
                | '`'
                | '*'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '「'
                | '」'
                | '『'
                | '』'
                | '《'
                | '》'
        )
    });
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed = collapsed.trim_end_matches(['。', '.', '：', ':']).trim();
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(collapsed, MAX_TITLE_CHARS))
}

/// Asks the run's model to generate a session title for the first user message.
pub async fn generate_title(
    binding: &RunBinding,
    template: &str,
    prompt: &str,
    session_id: &str,
    request_id: &str,
) -> Result<String, String> {
    let rendered = build_rename_prompt(template, prompt);
    let context = Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::new(
            UserContent::Text(rendered),
            now_ms(),
        ))],
        tools: Vec::new(),
    };
    let mut options = SimpleStreamOptions {
        cache_retention: CacheRetention::None,
        max_retries: Some(1),
        ..SimpleStreamOptions::default()
    };
    crate::request_trace::apply_request_headers(
        &mut options,
        session_id,
        request_id,
        &binding.model.id,
    );
    let stream = binding
        .provider
        .stream_simple(&binding.model, &context, &options)
        .await;
    let message = stream
        .result()
        .await
        .map_err(|err| format!("会话标题请求中断：{err}"))?;
    match message.stop_reason {
        StopReason::Error => Err(message
            .error_message
            .unwrap_or_else(|| "会话标题请求失败".to_string())),
        StopReason::Aborted => Err("会话标题请求已取消".to_string()),
        _ => {
            let text = Content::text_only(&message.content, "\n");
            clean_title(&text).ok_or_else(|| "模型没有返回会话标题".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::RunBinding;
    use crate::llm::providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep};
    use std::sync::{Arc, Mutex};

    #[test]
    fn rename_template_is_loaded_from_disk_and_reloads_without_rebuild() {
        assert!(DEFAULT_RENAME_TEMPLATE.contains("{{prompt}}"));
        let root = std::env::temp_dir().join(format!(
            "1z-rename-template-{}",
            crate::util::new_id("t")
        ));
        let paths = AppPaths::at(root.join("home"));
        std::fs::create_dir_all(&paths.home).unwrap();
        let file = user_rename_template_file(&paths);
        std::fs::write(&file, "FIRST RENAME\n\n{{prompt}}\n").unwrap();
        assert_eq!(rename_prompt_template_path(&paths), Some(file.clone()));
        assert!(load_rename_prompt_template(&paths).starts_with("FIRST RENAME"));
        std::fs::write(&file, "SECOND RENAME\n\n{{prompt}}\n").unwrap();
        let second = load_rename_prompt_template(&paths);
        assert!(second.starts_with("SECOND RENAME"));
        assert!(!second.contains("FIRST RENAME"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn build_rename_prompt_fills_placeholder_and_appends_when_missing() {
        let filled = build_rename_prompt("Title: {{prompt}}", "fix the login bug");
        assert_eq!(filled, "Title: fix the login bug");
        let alias = build_rename_prompt("{{message}}", "hello");
        assert_eq!(alias, "hello");
        let appended = build_rename_prompt("NAME THIS\n", "hello world");
        assert_eq!(appended, "NAME THIS\n\nhello world");
    }

    #[test]
    fn clean_title_strips_quotes_prefixes_and_truncates() {
        assert_eq!(clean_title("\"Fix login bug\""), Some("Fix login bug".into()));
        assert_eq!(clean_title("标题：修复登录问题。"), Some("修复登录问题".into()));
        assert_eq!(clean_title("Title: **Add tests**"), Some("Add tests".into()));
        assert_eq!(clean_title("  “修复登录 bug”  \nextra"), Some("修复登录 bug".into()));
        assert_eq!(clean_title("   \n  "), None);
        let long = clean_title(&"长".repeat(40)).unwrap();
        assert_eq!(long.chars().count(), MAX_TITLE_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn should_apply_auto_title_only_replaces_placeholder_or_fallback() {
        let mut session = crate::Session::new(std::path::Path::new("/ws"));
        session.messages = vec![crate::engine::AgentMessage::User(
            crate::llm::types::UserMessage::new(
                crate::llm::types::UserContent::Text(crate::prompt::wrap_user_query(
                    "login is broken",
                    false,
                )),
                1,
            ),
        )];
        // The brand-new placeholder is replaced.
        assert!(should_apply_auto_title(&session, "修复登录", "login is broken"));
        // The fallback derived from the first prompt is replaced.
        session.title = "login is broken".into();
        assert!(should_apply_auto_title(&session, "修复登录", "login is broken"));
        assert!(should_apply_auto_title(&session, "修复登录", "whatever"));
        // A manual rename is kept.
        session.title = "我的任务".into();
        assert!(!should_apply_auto_title(&session, "修复登录", "login is broken"));
        // Empty generated titles are ignored.
        session.title = UNTITLED_SESSION_TITLE.into();
        assert!(!should_apply_auto_title(&session, "   ", "login is broken"));
    }

    #[tokio::test]
    async fn generate_title_calls_the_model_with_the_template_and_user_prompt() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_step = seen.clone();
        let script = FauxScript::new();
        script.set_responses(vec![FauxStep::factory(move |ctx| {
            let text = ctx
                .messages
                .iter()
                .find_map(|message| match message {
                    Message::User(user) => match &user.content {
                        UserContent::Text(text) => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_default();
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(text);
            }
            faux_assistant_message("“修复登录 bug”", StopReason::Stop)
        })]);
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let binding = RunBinding {
            provider,
            model,
            thinking_level: crate::llm::ThinkingLevel::Off,
        };
let title = generate_title(
            &binding,
            "MARKER {{prompt}}",
            "login is broken",
            "s-title-test",
            "req-title-test",
        )
        .await
        .unwrap();
        assert_eq!(title, "修复登录 bug");
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("MARKER login is broken"));
    }
}
