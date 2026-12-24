//! CodeBuddy-style persistent memory ("Code Body" format).
//!
//! Two memory trees are supported, each stored as plain Markdown files:
//! - user: `~/.1z/memory/`
//! - project: `<workspace>/.1z/memory/`
//!
//! Unlike CodeBuddy's per-user store (`~/.codebuddy/projects/<project-key>/memory/`), project
//! memory lives inside the workspace itself. Each tree has:
//! - `MEMORY.md`: a one-line-per-entry index (`- [Title](file.md) — description`)
//! - `*.md` topic files with optional `name` / `description` / `type` frontmatter and a body
//!
//! The `memory_read` / `memory_write` / `memory_delete` / `memory_list` tools own topic files
//! and their index lines; any other line in `MEMORY.md` is preserved. The system prompt injects
//! the indexes (capped) so full entries load on demand. Project context files (`AGENTS.md`) are read as standing instructions and shown alongside memory in the UI.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::paths::AppPaths;

/// File name of the memory index inside each memory directory.
pub const INDEX_FILE_NAME: &str = "MEMORY.md";

/// Maximum characters of memory index context injected into the system prompt.
pub const MAX_INDEX_CONTEXT_CHARS: usize = 8000;

/// Which memory tree a call targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    User,
    Project,
}

impl MemoryScope {
    pub fn label(self) -> &'static str {
        match self {
            MemoryScope::User => "用户记忆",
            MemoryScope::Project => "项目记忆",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            MemoryScope::User => "user",
            MemoryScope::Project => "project",
        }
    }

    pub fn from_slug(slug: &str) -> Option<MemoryScope> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "user" | "usr" | "global" => Some(MemoryScope::User),
            "project" | "repo" | "workspace" => Some(MemoryScope::Project),
            _ => None,
        }
    }
}

/// One memory topic file described by its frontmatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFile {
    /// File name without the `.md` extension.
    pub name: String,
    /// Frontmatter `name`, falling back to the file name.
    pub title: String,
    /// Frontmatter `description`, falling back to the first body line.
    pub description: String,
    /// Frontmatter `type` such as `feedback`, `project`, `reference`, `user`.
    pub kind: Option<String>,
    pub path: PathBuf,
    /// Topic body without frontmatter; cached so the UI never re-reads the file per frame.
    pub body: String,
}

/// Loaded memory for both levels.
#[derive(Debug, Clone, Default)]
pub struct MemoryState {
    pub user_dir: PathBuf,
    pub project_dir: PathBuf,
    pub user_index: String,
    pub project_index: String,
    pub user_files: Vec<MemoryFile>,
    pub project_files: Vec<MemoryFile>,
}

impl MemoryState {
    pub fn files(&self, scope: MemoryScope) -> &[MemoryFile] {
        match scope {
            MemoryScope::User => &self.user_files,
            MemoryScope::Project => &self.project_files,
        }
    }
}

/// Result of [`write_memory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub path: PathBuf,
    pub index_updated: bool,
}

/// Result of [`delete_memory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteOutcome {
    pub deleted: bool,
    pub index_updated: bool,
}

/// Parsed frontmatter plus the first non-empty body line of a memory topic file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMemory {
    pub name: Option<String>,
    pub description: Option<String>,
    pub kind: Option<String>,
    pub first_line: Option<String>,
}

/// A standing-instruction file found in the workspace or the app home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub title: String,
    pub content: String,
    /// True for the user-level `~/.agents/AGENTS.md` (static system prompt); the workspace file is
    /// session context.
    pub user_level: bool,
}

/// Project instruction file inside the workspace root.
pub const PROJECT_CONTEXT_FILE: &str = "AGENTS.md";

fn normalize_newlines(text: &str) -> String {
    text.trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// Index file path inside one memory directory.
pub fn index_file(memory_dir: &Path) -> PathBuf {
    memory_dir.join(INDEX_FILE_NAME)
}

/// Topic file path inside one memory directory.
pub fn memory_file(memory_dir: &Path, name: &str) -> PathBuf {
    memory_dir.join(format!("{name}.md"))
}

/// Memory directory for a scope.
pub fn memory_dir_for(paths: &AppPaths, workspace: &Path, scope: MemoryScope) -> PathBuf {
    match scope {
        MemoryScope::User => paths.user_memory_dir(),
        MemoryScope::Project => AppPaths::project_memory_dir(workspace),
    }
}

/// Reads one text file, treating a missing file as empty.
pub fn read_text_or_empty(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(normalize_newlines(&text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(format!("无法读取记忆文件：{err}")),
    }
}

/// Writes one UTF-8 text file atomically (temp file + rename), creating parent directories.
pub fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("无法创建目录：{err}"))?;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "memory".to_string());
    let temp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    fs::write(&temp, content).map_err(|err| format!("无法写入记忆文件：{err}"))?;
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法写入记忆文件：{err}"));
    }
    Ok(())
}

/// Validates a memory file name: letters/digits/_/-, starting with a letter or digit, no path
/// separators. A trailing `.md` is stripped.
pub fn validate_memory_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("记忆名称不能为空".into());
    }
    let name = if trimmed.len() >= 3 && trimmed[trimmed.len() - 3..].eq_ignore_ascii_case(".md") {
        &trimmed[..trimmed.len() - 3]
    } else {
        trimmed
    };
    let mut chars = name.chars();
    let valid_start = chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if !valid_start || !valid_rest {
        return Err(format!(
            "无效的记忆文件名：{raw:?}；只能使用字母、数字、_ 或 -，不能包含路径分隔符"
        ));
    }
    Ok(name.to_string())
}

fn strip_wrapping(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Returns the body of a memory topic file without its leading frontmatter block.
pub fn topic_body(content: &str) -> String {
    let text = normalize_newlines(content);
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            return rest[end + 4..].trim().to_string();
        }
    }
    trimmed.trim().to_string()
}

/// Parses leading `---` frontmatter plus the first non-empty body line.
pub fn parse_frontmatter(content: &str) -> ParsedMemory {
    let text = content.replace("\r\n", "\n");
    let mut parsed = ParsedMemory::default();
    let mut body = text.as_str();
    if let Some(after_open) = text.strip_prefix("---") {
        if let Some(offset) = after_open.find("\n---") {
            let block = &after_open[..offset];
            for line in block.split('\n') {
                let Some((key, raw_value)) = line.split_once(':') else {
                    continue;
                };
                let key = key.trim();
                let valid_key = key
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                    && key
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
                if !valid_key {
                    continue;
                }
                let value = strip_wrapping(raw_value.trim());
                if value.is_empty() {
                    continue;
                }
                match key {
                    "name" => parsed.name = Some(value.to_string()),
                    "description" => parsed.description = Some(value.to_string()),
                    "type" => parsed.kind = Some(value.to_string()),
                    _ => {}
                }
            }
            body = after_open.get(offset + 4..).unwrap_or("");
        }
    }
    if let Some(line) = body.split('\n').map(str::trim).find(|line| !line.is_empty()) {
        parsed.first_line = Some(line.trim_start_matches('#').trim_start().to_string());
    }
    parsed
}

/// Derives the default index line from parsed frontmatter and body.
pub fn index_line_for(name: &str, parsed: &ParsedMemory) -> String {
    let title = parsed.name.as_deref().unwrap_or(name);
    let description = parsed
        .description
        .as_deref()
        .or(parsed.first_line.as_deref())
        .unwrap_or("");
    if description.is_empty() {
        format!("- [{title}]({name}.md)")
    } else {
        format!("- [{title}]({name}.md) — {description}")
    }
}

/// Whether an index line links to `name.md` (same rule as CodeBuddy: `(name.md)` or `/name.md)`).
fn line_references_file(line: &str, name: &str) -> bool {
    line.contains(&format!("({name}.md)")) || line.contains(&format!("/{name}.md)"))
}

/// Upserts one file's line in index text, preserving all other lines.
pub fn upsert_index_line(current: &str, name: &str, line: &str) -> String {
    let normalized = normalize_newlines(current);
    let mut kept: Vec<&str> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized
            .split('\n')
            .filter(|existing| !line_references_file(existing, name))
            .collect()
    };
    while kept.last() == Some(&"") {
        kept.pop();
    }
    kept.push(line);
    format!("{}\n", kept.join("\n"))
}

/// Removes one file's line from index text; `""` stays `""`.
pub fn remove_index_line(current: &str, name: &str) -> String {
    let normalized = normalize_newlines(current);
    if normalized.is_empty() {
        return String::new();
    }
    let mut kept: Vec<&str> = normalized
        .split('\n')
        .filter(|existing| !line_references_file(existing, name))
        .collect();
    while kept.last() == Some(&"") {
        kept.pop();
    }
    if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n", kept.join("\n"))
    }
}

/// Reads the index (no `name`) or one topic file from a memory directory.
pub fn read_memory(memory_dir: &Path, name: Option<&str>) -> Result<(PathBuf, String), String> {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        None => {
            let path = index_file(memory_dir);
            let content = read_text_or_empty(&path)?;
            Ok((path, content))
        }
        Some(raw) => {
            let name = validate_memory_name(raw)?;
            let path = memory_file(memory_dir, &name);
            let content = read_text_or_empty(&path)?;
            Ok((path, content))
        }
    }
}

/// Creates or updates one topic file and keeps its `MEMORY.md` index line in sync.
pub fn write_memory(
    memory_dir: &Path,
    name: &str,
    content: &str,
    index_line: Option<&str>,
) -> Result<WriteOutcome, String> {
    let name = validate_memory_name(name)?;
    if content.trim().is_empty() {
        return Err("记忆内容不能为空".into());
    }
    let path = memory_file(memory_dir, &name);
    write_text_atomic(&path, content)?;
    let parsed = parse_frontmatter(content);
    let desired = match index_line.map(str::trim).filter(|line| !line.is_empty()) {
        Some(line) => line.split_whitespace().collect::<Vec<_>>().join(" "),
        None => index_line_for(&name, &parsed),
    };
    let index_path = index_file(memory_dir);
    let current = read_text_or_empty(&index_path)?;
    let next = upsert_index_line(&current, &name, &desired);
    let index_updated = next != current;
    if index_updated {
        write_text_atomic(&index_path, &next)?;
    }
    Ok(WriteOutcome {
        path,
        index_updated,
    })
}

/// Deletes one topic file and removes its line from the `MEMORY.md` index.
pub fn delete_memory(memory_dir: &Path, name: &str) -> Result<DeleteOutcome, String> {
    let name = validate_memory_name(name)?;
    let path = memory_file(memory_dir, &name);
    let deleted = match fs::remove_file(&path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(format!("无法删除记忆文件：{err}")),
    };
    let index_path = index_file(memory_dir);
    let current = read_text_or_empty(&index_path)?;
    let next = remove_index_line(&current, &name);
    let index_updated = next != current;
    if index_updated {
        write_text_atomic(&index_path, &next)?;
    }
    Ok(DeleteOutcome {
        deleted,
        index_updated,
    })
}

/// Lists `*.md` topic files directly inside one memory directory (excluding `MEMORY.md`),
/// sorted by file name.
pub fn list_memory_files(memory_dir: &Path) -> Result<Vec<MemoryFile>, String> {
    let entries = match fs::read_dir(memory_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("无法读取记忆目录：{err}")),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("无法读取记忆目录：{err}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.len() < 3 || !file_name[file_name.len() - 3..].eq_ignore_ascii_case(".md") {
            continue;
        }
        if file_name.eq_ignore_ascii_case(INDEX_FILE_NAME) {
            continue;
        }
        let name = file_name[..file_name.len() - 3].to_string();
        let content = read_text_or_empty(&path)?;
        let parsed = parse_frontmatter(&content);
        let title = parsed.name.clone().unwrap_or_else(|| name.clone());
        let description = parsed
            .description
            .clone()
            .or(parsed.first_line.clone())
            .unwrap_or_default();
        files.push(MemoryFile {
            name,
            title,
            description,
            kind: parsed.kind,
            path,
            body: topic_body(&content),
        });
    }
    files.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(files)
}

/// UI convenience: writes a one-line note as a new topic file and updates the index.
pub fn add_quick_note(memory_dir: &Path, text: &str) -> Result<String, String> {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        return Err("记忆内容不能为空".into());
    }
    let title = crate::util::truncate_chars(&single, 40);
    let description = crate::util::truncate_chars(&single, 120);
    let name = format!("note_{}", crate::util::new_id("m"));
    let content = format!(
        "---\nname: {title}\ndescription: {description}\ntype: note\n---\n\n{single}\n"
    );
    write_memory(memory_dir, &name, &content, None)?;
    Ok(name)
}

/// Loads both memory trees for `workspace`. Missing or unreadable files contribute nothing.
pub fn load_memory(paths: &AppPaths, workspace: &Path) -> MemoryState {
    let user_dir = paths.user_memory_dir();
    let project_dir = AppPaths::project_memory_dir(workspace);
    let user_index = read_text_or_empty(&index_file(&user_dir))
        .unwrap_or_default()
        .trim()
        .to_string();
    let project_index = read_text_or_empty(&index_file(&project_dir))
        .unwrap_or_default()
        .trim()
        .to_string();
    let user_files = list_memory_files(&user_dir).unwrap_or_default();
    let project_files = list_memory_files(&project_dir).unwrap_or_default();
    MemoryState {
        user_dir,
        project_dir,
        user_index,
        project_index,
        user_files,
        project_files,
    }
}

/// Loads standing-instruction context files: user-level then workspace-level.
pub fn load_context_files(paths: &AppPaths, workspace: &Path) -> Vec<ContextFile> {
    let mut out = Vec::new();
    let user_file = paths.user_context_file();
    if let Ok(content) = fs::read_to_string(&user_file) {
        let content = normalize_newlines(&content).trim().to_string();
        if !content.is_empty() {
            out.push(ContextFile {
                title: "用户指令 · AGENTS.md".to_string(),
                path: user_file,
                content,
                user_level: true,
            });
        }
    }
    let project_file = workspace.join(PROJECT_CONTEXT_FILE);
    if project_file.is_file() {
        if let Ok(content) = fs::read_to_string(&project_file) {
            let content = normalize_newlines(&content).trim().to_string();
            if !content.is_empty() {
                out.push(ContextFile {
                    title: format!("项目指令 · {PROJECT_CONTEXT_FILE}"),
                    path: project_file,
                    content,
                    user_level: false,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_parsing_and_index_line_derivation() {
        let parsed = parse_frontmatter(
            "---\nname: \"Use pnpm\"\ndescription: 'Package manager'\ntype: project\n---\n\n# Heading\nBody line\n",
        );
        assert_eq!(parsed.name.as_deref(), Some("Use pnpm"));
        assert_eq!(parsed.description.as_deref(), Some("Package manager"));
        assert_eq!(parsed.kind.as_deref(), Some("project"));
        assert_eq!(parsed.first_line.as_deref(), Some("Heading"));
        let line = index_line_for("pkg_manager", &parsed);
        assert_eq!(line, "- [Use pnpm](pkg_manager.md) — Package manager");

        let plain = parse_frontmatter("First line\nSecond");
        assert_eq!(plain.name, None);
        assert_eq!(plain.first_line.as_deref(), Some("First line"));
        assert_eq!(index_line_for("note", &plain), "- [note](note.md) — First line");
    }

    #[test]
    fn memory_names_are_validated() {
        assert_eq!(validate_memory_name("feedback_use_semble_first").unwrap(), "feedback_use_semble_first");
        assert_eq!(validate_memory_name(" topic.md ").unwrap(), "topic");
        assert!(validate_memory_name("").is_err());
        assert!(validate_memory_name("../escape").is_err());
        assert!(validate_memory_name("bad name").is_err());
        assert!(validate_memory_name("_leading").is_err());
    }

    #[test]
    fn write_read_list_delete_keep_index_in_sync() {
        let dir = std::env::temp_dir().join(format!("1z-memory-test-{}", crate::util::new_id("t")));
        let state = dir.join("memory");
        let outcome = write_memory(
            &state,
            "pkg_manager",
            "---\nname: Package manager\ndescription: Use pnpm, never npm\ntype: project\n---\n\nAlways use pnpm.\n",
            None,
        )
        .unwrap();
        assert!(outcome.index_updated);
        let index = read_text_or_empty(&index_file(&state)).unwrap();
        assert_eq!(index, "- [Package manager](pkg_manager.md) — Use pnpm, never npm\n");

        // Custom index line overrides derivation; unrelated index lines are preserved.
        write_text_atomic(&index_file(&state), "# Notes\nKeep me\n- [Package manager](pkg_manager.md) — Use pnpm, never npm\n").unwrap();
        let outcome = write_memory(
            &state,
            "pkg_manager",
            "---\nname: Package manager\ndescription: Use pnpm\ntype: project\n---\n\nAlways use pnpm.\n",
            Some("- [PNPM](pkg_manager.md) — Custom index line"),
        )
        .unwrap();
        assert!(outcome.index_updated);
        let index = read_text_or_empty(&index_file(&state)).unwrap();
        assert!(index.contains("# Notes\nKeep me\n"));
        assert!(index.contains("- [PNPM](pkg_manager.md) — Custom index line"));
        assert!(!index.contains("Use pnpm, never npm"));

        write_memory(&state, "ui_stack", "The UI is built with CPUI\n", None).unwrap();
        write_text_atomic(&state.join("ignored.txt"), "not markdown").unwrap();
        let files = list_memory_files(&state).unwrap();
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, vec!["pkg_manager", "ui_stack"]);
        assert_eq!(files[0].title, "Package manager");
        assert_eq!(files[0].kind.as_deref(), Some("project"));
        assert_eq!(files[1].title, "ui_stack");
        assert_eq!(files[1].description, "The UI is built with CPUI");

        let (_, content) = read_memory(&state, Some("ui_stack")).unwrap();
        assert!(content.contains("CPUI"));
        let (index_path, index_content) = read_memory(&state, None).unwrap();
        assert_eq!(index_path, index_file(&state));
        assert!(index_content.contains("ui_stack.md"));

        let deleted = delete_memory(&state, "ui_stack").unwrap();
        assert!(deleted.deleted);
        assert!(deleted.index_updated);
        let index = read_text_or_empty(&index_file(&state)).unwrap();
        assert!(!index.contains("ui_stack.md"));
        assert!(index.contains("pkg_manager.md"));
        let again = delete_memory(&state, "ui_stack").unwrap();
        assert!(!again.deleted);
        assert!(!again.index_updated);

        // Invalid input is rejected.
        assert!(write_memory(&state, "../bad", "x", None).is_err());
        assert!(write_memory(&state, "empty", "   ", None).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quick_notes_are_written_as_topic_files() {
        let dir = std::env::temp_dir().join(format!("1z-memory-test-{}", crate::util::new_id("t")));
        let state = dir.join("memory");
        let name = add_quick_note(&state, "Prefer concise Chinese answers").unwrap();
        assert!(validate_memory_name(&name).is_ok());
        let files = list_memory_files(&state).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, name);
        assert!(files[0].description.contains("Prefer concise Chinese answers"));
        let index = read_text_or_empty(&index_file(&state)).unwrap();
        assert!(index.contains(&format!("({name}.md)")));
        assert!(add_quick_note(&state, "  ").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn context_files_use_user_agents_and_workspace_agents_only() {
        let dir = std::env::temp_dir().join(format!("1z-ctx-test-{}", crate::util::new_id("t")));
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let paths = AppPaths::at(dir.join("home"));
        // No user file and no workspace file.
        assert!(load_context_files(&paths, &ws).is_empty());
        // Other workspace names are ignored.
        fs::write(ws.join("CLAUDE.md"), "claude instructions").unwrap();
        fs::write(ws.join("AGENTS.override.md"), "override instructions").unwrap();
        assert!(load_context_files(&paths, &ws).is_empty());
        // Workspace AGENTS.md is the project entry.
        fs::write(ws.join("AGENTS.md"), "agents instructions").unwrap();
        let files = load_context_files(&paths, &ws);
        assert_eq!(files.len(), 1);
        assert!(files[0].title.contains("AGENTS.md"));
        assert!(!files[0].user_level);
        assert_eq!(files[0].content, "agents instructions");
        // User file lives at <agents home>/AGENTS.md (next to .agents/skills).
        fs::create_dir_all(&paths.agents_home).unwrap();
        fs::write(paths.user_context_file(), "user instructions").unwrap();
        let files = load_context_files(&paths, &ws);
        assert_eq!(files.len(), 2);
        assert!(files[0].user_level);
        assert_eq!(files[0].content, "user instructions");
        assert_eq!(files[0].path, paths.agents_home.join("AGENTS.md"));
        assert!(!files[1].user_level);
        let _ = fs::remove_dir_all(dir);
    }
}
