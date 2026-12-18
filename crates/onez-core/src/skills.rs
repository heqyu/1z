//! Skills: user-level and project-level `SKILL.md` bundles.
//!
//! Layout follows the shared `.agents` convention:
//! - project: `<workspace>/.agents/skills/<name>/SKILL.md`
//! - user: `~/.agents/skills/<name>/SKILL.md`
//!
//! A skill file is Markdown with YAML frontmatter holding `name`, `description` and optional
//! `disable-model-invocation`. Project skills override user skills with the same name.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Where a skill was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkillScope {
    Project,
    User,
}

impl SkillScope {
    pub fn label(self) -> &'static str {
        match self {
            SkillScope::Project => "项目",
            SkillScope::User => "用户",
        }
    }
}

/// A loaded skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Markdown body without the frontmatter.
    pub content: String,
    pub file_path: PathBuf,
    pub scope: SkillScope,
    /// Hidden from the model's automatic listing, still invocable by the user with `/name`.
    pub disable_model_invocation: bool,
    /// Source directory when this skill is a linked directory (symlink / Windows junction);
    /// `None` for ordinary directories and single-file skills.
    pub link_target: Option<PathBuf>,
}

impl Skill {
    /// The directory the skill lives in (for resolving relative references).
    pub fn dir(&self) -> PathBuf {
        self.file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// Whether the skill can be listed to the model in the system prompt.
    pub fn model_visible(&self) -> bool {
        !self.disable_model_invocation
    }
}

/// Result of scanning the skill roots.
#[derive(Debug, Clone, Default)]
pub struct SkillsLoad {
    pub skills: Vec<Skill>,
    pub diagnostics: Vec<String>,
}

impl SkillsLoad {
    pub fn find(&self, name: &str) -> Option<&Skill> {
        self.skills
            .iter()
            .find(|skill| skill.name.eq_ignore_ascii_case(name.trim()))
    }
}

/// Loads skills from `roots` in order; earlier roots win on name conflicts.
pub fn load_skills(roots: &[(PathBuf, SkillScope)]) -> SkillsLoad {
    let mut out = SkillsLoad::default();
    let mut seen: HashSet<String> = HashSet::new();
    for (root, scope) in roots {
        let mut files = Vec::new();
        collect_skill_files(root, root, 0, &mut files);
        files.sort();
        for file in files {
            match read_skill_file(&file, *scope) {
                Ok(skill) => {
                    if seen.insert(skill.name.to_lowercase()) {
                        out.skills.push(skill);
                    }
                }
                Err(err) => out
                    .diagnostics
                    .push(format!("{}：{err}", file.display())),
            }
        }
    }
    out
}

fn collect_skill_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let skill_md = dir.join("SKILL.md");
    if skill_md.is_file() {
        out.push(skill_md);
        // A SKILL.md marks a bundle root: do not descend into references/ or scripts/.
        return;
    }
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // Follow symlinks and junctions: workspaces often link shared skill bundles into
        // `.agents/skills` (for example from a plugin checkout). `DirEntry::file_type` reports
        // the link itself, which would skip those skills.
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_skill_files(root, &path, depth + 1, out);
        } else if metadata.is_file()
            && depth == 0
            && name.to_lowercase().ends_with(".md")
            && !name.eq_ignore_ascii_case("SKILL.md")
        {
            // A markdown file directly under the skills root is a single-file skill.
            out.push(path);
        }
    }
    let _ = root;
}

fn fallback_name(path: &Path) -> String {
    if path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
    {
        path.parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "skill".to_string())
    } else {
        path.file_stem()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "skill".to_string())
    }
}

fn read_skill_file(path: &Path, scope: SkillScope) -> Result<Skill, String> {
    let text = fs::read_to_string(path).map_err(|err| format!("读取失败：{err}"))?;
    let text = text.trim_start_matches('\u{feff}');
    let (front, body) = split_frontmatter(text);
    let meta = front.map(parse_frontmatter).unwrap_or_default();
    let name = meta
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback_name(path));
    let description = meta.description.unwrap_or_default();
    Ok(Skill {
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        content: body.trim().to_string(),
        file_path: path.to_path_buf(),
        scope,
        disable_model_invocation: meta.disable_model_invocation,
        link_target: path.parent().and_then(resolve_link_target),
    })
}

fn clean_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Whether `path` is a directory link (a symlink, or a Windows reparse point / junction).
pub fn is_dir_link(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Source directory of a linked skill directory, resolved to an absolute clean path.
fn resolve_link_target(dir: &Path) -> Option<PathBuf> {
    if !is_dir_link(dir) {
        return None;
    }
    if let Ok(target) = fs::read_link(dir) {
        let target = if target.is_absolute() {
            target
        } else {
            dir.parent()
                .map(|parent| parent.join(&target))
                .unwrap_or(target)
        };
        if target.exists() {
            return Some(clean_path(&fs::canonicalize(&target).unwrap_or(target)));
        }
    }
    fs::canonicalize(dir).ok().map(|path| clean_path(&path))
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    disable_model_invocation: bool,
}

/// Splits leading `---` frontmatter from the body. Returns `(None, text)` when absent.
fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (None, text);
    };
    if first.trim_end() != "---" {
        return (None, text);
    }
    let start = first.len();
    let mut offset = start;
    for line in lines {
        let trimmed = line.trim_end();
        if trimmed == "---" || trimmed == "..." {
            let front = &text[start..offset];
            let body_start = offset + line.len();
            let body = text.get(body_start..).unwrap_or("");
            return (Some(front), body);
        }
        offset += line.len();
    }
    (None, text)
}

fn parse_frontmatter(front: &str) -> Frontmatter {
    let mut meta = Frontmatter::default();
    let mut block: Option<(String, Vec<String>)> = None;

    let flush = |meta: &mut Frontmatter, key: &str, lines: Vec<String>| {
        let joined = lines.join(" ").trim().to_string();
        assign_meta(meta, key, &joined);
    };

    for raw in front.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented {
            if let Some((key, lines)) = block.as_mut() {
                if !line.trim().is_empty() {
                    lines.push(line.trim().to_string());
                }
                let _ = key;
                continue;
            }
            continue;
        }
        if let Some((key, lines)) = block.take() {
            flush(&mut meta, &key, lines);
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_lowercase();
        let value = value.trim();
        if matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            block = Some((key, Vec::new()));
        } else {
            assign_meta(&mut meta, &key, value);
        }
    }
    if let Some((key, lines)) = block.take() {
        flush(&mut meta, &key, lines);
    }
    meta
}

fn assign_meta(meta: &mut Frontmatter, key: &str, value: &str) {
    let cleaned = unquote(value.trim());
    match key {
        "name" => meta.name = Some(cleaned),
        "description" => meta.description = Some(cleaned),
        "disable-model-invocation" | "disable_model_invocation" => {
            meta.disable_model_invocation = matches!(
                cleaned.to_ascii_lowercase().as_str(),
                "true" | "yes" | "1" | "on"
            );
        }
        _ => {}
    }
}

fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if value.len() >= 2 {
        let first = bytes[0] as char;
        let last = bytes[value.len() - 1] as char;
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            let inner = &value[1..value.len() - 1];
            return if first == '"' {
                inner
                    .replace("\\\"", "\"")
                    .replace("\\n", "\n")
                    .replace("\\\\", "\\")
            } else {
                inner.replace("''", "'")
            };
        }
    }
    // Strip trailing YAML comment (` # ...`) when unquoted.
    match value.find(" #") {
        Some(index) => value[..index].trim_end().to_string(),
        None => value.to_string(),
    }
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in name.trim().chars() {
        if ch.is_alphanumeric() {
            slug.extend(ch.to_lowercase());
            last_dash = false;
        } else if matches!(ch, ' ' | '-' | '_' | '/' | '\\' | '.') && !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "skill".to_string()
    } else {
        slug
    }
}

fn escape_frontmatter_value(value: &str) -> String {
    if value.contains('\n') || value.contains(':') || value.contains('"') {
        format!(
            "\"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
        )
    } else {
        value.to_string()
    }
}

/// Renders a complete `SKILL.md` document.
pub fn render_skill_markdown(name: &str, description: &str, instructions: &str) -> String {
    format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        escape_frontmatter_value(name.trim()),
        escape_frontmatter_value(description.trim()),
        instructions.trim_end()
    )
}

fn validate_skill_fields(name: &str, description: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("请填写技能名称".into());
    }
    if name.chars().count() > 64 {
        return Err("技能名称不能超过 64 个字符".into());
    }
    if name.contains('\n') || name.contains('\r') {
        return Err("技能名称不能包含换行".into());
    }
    if description.chars().count() > 1024 {
        return Err("技能描述不能超过 1024 个字符".into());
    }
    Ok(())
}

/// Result of linking existing skill folders into a skills root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkOutcome {
    /// Folder names newly linked under the skills root.
    pub linked: Vec<String>,
    /// Folder names already linked to the same source directory.
    pub already_linked: Vec<String>,
}

impl LinkOutcome {
    /// Short user-facing summary for toasts.
    pub fn message(&self) -> String {
        let list = |names: &[String]| names.join("、");
        match (self.linked.is_empty(), self.already_linked.is_empty()) {
            (false, true) => format!("已链接技能：{}", list(&self.linked)),
            (true, false) => format!("技能已链接：{}", list(&self.already_linked)),
            (false, false) => format!(
                "已链接技能：{}；已存在：{}",
                list(&self.linked),
                list(&self.already_linked)
            ),
            (true, true) => "没有可链接的技能".to_string(),
        }
    }
}

/// Links an existing skill folder (or a folder whose immediate subfolders are skills) into the
/// skills root `root`.
///
/// On Unix a directory symlink is created; on Windows a directory symlink is attempted first and
/// a directory junction is used when symlink creation is unavailable (no Developer Mode /
/// privilege required). Links point at the source folder, so edits in either location stay in
/// sync; deleting the skill only removes the link. Existing links to the same source are skipped,
/// and any other name collision fails before anything is created.
pub fn link_skill_dir(root: &Path, picked: &Path) -> Result<LinkOutcome, String> {
    let picked = fs::canonicalize(picked).map_err(|err| format!("无法读取所选文件夹：{err}"))?;
    let picked = clean_path(&picked);
    if !picked.is_dir() {
        return Err("所选路径不是文件夹".into());
    }
    let sources: Vec<PathBuf> = if picked.join("SKILL.md").is_file() {
        vec![picked]
    } else {
        let entries = fs::read_dir(&picked).map_err(|err| format!("无法读取所选文件夹：{err}"))?;
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir() && path.join("SKILL.md").is_file())
            .map(|path| clean_path(&fs::canonicalize(&path).unwrap_or(path)))
            .collect();
        dirs.sort();
        dirs.dedup();
        if dirs.is_empty() {
            return Err(
                "所选文件夹中没有 SKILL.md（请选择技能文件夹，或包含技能文件夹的目录）".into(),
            );
        }
        dirs
    };

    fs::create_dir_all(root).map_err(|err| format!("无法创建技能目录：{err}"))?;
    let root_canon =
        clean_path(&fs::canonicalize(root).map_err(|err| format!("无法读取技能目录：{err}"))?);
    let mut outcome = LinkOutcome::default();
    let mut plan: Vec<(PathBuf, PathBuf, String)> = Vec::new();
    let mut seen_names = HashSet::new();
    for source in sources {
        let name = source
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("技能文件夹名称无效：{}", source.display()))?;
        if name.starts_with('.') {
            return Err(format!("技能文件夹名称不能以 . 开头：{name}"));
        }
        if !seen_names.insert(name.to_lowercase()) {
            return Err(format!("所选文件夹中存在同名技能：{name}"));
        }
        if source == root_canon || source.starts_with(&root_canon) {
            return Err(format!(
                "所选技能文件夹已在目标技能目录中：{}",
                source.display()
            ));
        }
        let target = root.join(&name);
        if fs::symlink_metadata(&target).is_ok() {
            if is_dir_link(&target) {
                let existing = fs::canonicalize(&target)
                    .map(|path| clean_path(&path))
                    .unwrap_or_default();
                if existing == source {
                    outcome.already_linked.push(name);
                    continue;
                }
            }
            return Err(format!("目标位置已存在同名技能：{}", target.display()));
        }
        plan.push((source, target, name));
    }
    for (source, target, name) in plan {
        create_dir_link(&source, &target)?;
        outcome.linked.push(name);
    }
    Ok(outcome)
}

#[cfg(windows)]
fn create_dir_link(source: &Path, target: &Path) -> Result<(), String> {
    match std::os::windows::fs::symlink_dir(source, target) {
        Ok(()) => Ok(()),
        Err(symlink_err) => {
            // Directory junctions work without Developer Mode or admin privileges.
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(target)
                .arg(source)
                .output()
                .map_err(|err| {
                    format!("无法创建目录链接（{symlink_err}），启动 junction 失败：{err}")
                })?;
            if output.status.success() && target.exists() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let detail = if stderr.is_empty() { stdout } else { stderr };
                Err(format!(
                    "无法创建目录链接：{symlink_err}；junction 失败：{}",
                    if detail.is_empty() {
                        "未知错误".to_string()
                    } else {
                        detail
                    }
                ))
            }
        }
    }
}

#[cfg(unix)]
fn create_dir_link(source: &Path, target: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(source, target).map_err(|err| format!("无法创建软链接：{err}"))
}

#[cfg(not(any(windows, unix)))]
fn create_dir_link(_source: &Path, _target: &Path) -> Result<(), String> {
    Err("当前平台不支持目录链接".into())
}

fn remove_dir_link(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::remove_file(path).map_err(|err| format!("无法移除技能链接：{err}"))
    }
    #[cfg(windows)]
    {
        if fs::remove_dir(path).is_ok() {
            return Ok(());
        }
        fs::remove_file(path).map_err(|err| format!("无法移除技能链接：{err}"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err("当前平台不支持目录链接".into())
    }
}

/// Creates a new skill bundle under `root` (`<root>/<slug>/SKILL.md`).
/// Fails when a skill with that name already exists.
pub fn create_skill(
    root: &Path,
    name: &str,
    description: &str,
    instructions: &str,
) -> Result<PathBuf, String> {
    validate_skill_fields(name, description)?;
    if instructions.trim().is_empty() {
        return Err("请填写技能说明（智能体执行时遵循的指令）".into());
    }
    let slug = slugify(name);
    let dir = root.join(&slug);
    let file = dir.join("SKILL.md");
    if file.exists() {
        return Err(format!("技能目录已存在：{}", dir.display()));
    }
    fs::create_dir_all(&dir).map_err(|err| format!("无法创建目录：{err}"))?;
    let markdown = render_skill_markdown(name, description, instructions);
    fs::write(&file, markdown).map_err(|err| format!("无法写入技能文件：{err}"))?;
    Ok(file)
}

/// Overwrites an existing skill's `SKILL.md`.
pub fn update_skill(
    skill: &Skill,
    name: &str,
    description: &str,
    instructions: &str,
) -> Result<(), String> {
    validate_skill_fields(name, description)?;
    if instructions.trim().is_empty() {
        return Err("请填写技能说明（智能体执行时遵循的指令）".into());
    }
    let markdown = render_skill_markdown(name, description, instructions);
    fs::write(&skill.file_path, markdown).map_err(|err| format!("无法写入技能文件：{err}"))
}

/// Deletes a skill from disk. A linked skill directory only removes the link; the source folder
/// and its files are left untouched.
pub fn delete_skill(skill: &Skill) -> Result<(), String> {
    let is_bundle = skill
        .file_path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"));
    if is_bundle {
        let dir = skill.dir();
        if is_dir_link(&dir) {
            return remove_dir_link(&dir);
        }
        // Only remove directories that are a self-contained skill bundle.
        if dir.join("SKILL.md").is_file() {
            fs::remove_dir_all(&dir).map_err(|err| format!("无法删除技能目录：{err}"))?;
        }
    } else {
        fs::remove_file(&skill.file_path).map_err(|err| format!("无法删除技能文件：{err}"))?;
    }
    Ok(())
}

fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Formats the `<available_skills>` listing for the system prompt (pi-rust format).
pub fn format_skills_for_prompt(skills: &[Skill]) -> String {
    let visible: Vec<&Skill> = skills.iter().filter(|skill| skill.model_visible()).collect();
    if visible.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "The following skills provide specialized instructions for specific tasks.".to_string(),
        "Read the full skill file when the task matches its description.".to_string(),
        "When a skill file references a relative path, resolve it against the skill directory (parent of SKILL.md / dirname of the path) and use that absolute path in tool commands.".to_string(),
        String::new(),
        "<available_skills>".to_string(),
    ];
    for skill in visible {
        lines.push("  <skill>".to_string());
        lines.push(format!("    <name>{}</name>", escape_xml(&skill.name)));
        lines.push(format!(
            "    <description>{}</description>",
            escape_xml(&skill.description)
        ));
        lines.push(format!(
            "    <location>{}</location>",
            escape_xml(&skill.file_path.to_string_lossy())
        ));
        lines.push("  </skill>".to_string());
    }
    lines.push("</available_skills>".to_string());
    lines.join("\n")
}

/// Formats an explicit skill invocation block (full instructions, unescaped) with optional args.
pub fn format_skill_invocation(skill: &Skill, args: &str) -> String {
    let dir = skill.dir();
    let block = format!(
        "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
        skill.name,
        skill.file_path.to_string_lossy(),
        dir.to_string_lossy(),
        skill.content
    );
    let args = args.trim();
    if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }
}

/// Finds a skill by name, ignoring case.
pub fn find_skill<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill> {
    skills
        .iter()
        .find(|skill| skill.name.eq_ignore_ascii_case(name.trim()))
}

/// Expands a leading `/skill-name args` command into a full skill invocation prompt.
///
/// Returns `None` when the text does not start with `/` or the name is not a loaded skill.
pub fn expand_skill_input(text: &str, skills: &[Skill]) -> Option<String> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    let skill = find_skill(skills, name)?;
    Some(format_skill_invocation(skill, args))
}

/// Turns an expanded `<skill name="X" ...>…</skill>` invocation back into `/X args` for display.
/// Returns `None` when `text` is not an expanded invocation.
pub fn skill_invocation_display(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix("<skill name=\"")?;
    let end_quote = rest.find('"')?;
    let name = &rest[..end_quote];
    if name.is_empty() {
        return None;
    }
    let close = trimmed.find("</skill>")?;
    let after = trimmed[close + "</skill>".len()..].trim();
    let mut out = format!("/{name}");
    if !after.is_empty() {
        out.push(' ');
        out.push_str(after);
    }
    Some(out)
}

/// User-facing text of a message: expanded skill invocations are shown as `/name args`.
pub fn display_user_text(text: &str) -> String {
    skill_invocation_display(text).unwrap_or_else(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "1z-skills-test-{tag}-{}",
            crate::util::new_id("t")
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn frontmatter_parses_name_description_and_flags() {
        let text = "---\nname: code-review\ndescription: >\n  Review a diff for bugs\n  and style issues\ndisable-model-invocation: true\n---\n\n# Body\nDo the review.";
        let (front, body) = split_frontmatter(text);
        let meta = parse_frontmatter(front.unwrap());
        assert_eq!(meta.name.as_deref(), Some("code-review"));
        assert_eq!(
            meta.description.as_deref(),
            Some("Review a diff for bugs and style issues")
        );
        assert!(meta.disable_model_invocation);
        assert_eq!(body.trim(), "# Body\nDo the review.");
    }

    #[test]
    fn loads_project_and_user_skills_with_project_precedence() {
        let dir = temp_dir("precedence");
        let project = dir.join("proj-skills");
        let user = dir.join("user-skills");
        fs::create_dir_all(project.join("deploy")).unwrap();
        fs::write(
            project.join("deploy/SKILL.md"),
            "---\nname: deploy\ndescription: project deploy\n---\n\nproject steps",
        )
        .unwrap();
        fs::create_dir_all(user.join("deploy")).unwrap();
        fs::write(
            user.join("deploy/SKILL.md"),
            "---\nname: deploy\ndescription: user deploy\n---\n\nuser steps",
        )
        .unwrap();
        fs::create_dir_all(user.join("notes")).unwrap();
        fs::write(
            user.join("notes/SKILL.md"),
            "---\nname: notes\ndescription: note taker\n---\n\nwrite notes",
        )
        .unwrap();
        // single-file skill at root
        fs::write(
            user.join("quick.md"),
            "---\ndescription: quick helper\n---\n\nbe quick",
        )
        .unwrap();

        let loaded = load_skills(&[
            (project.clone(), SkillScope::Project),
            (user.clone(), SkillScope::User),
        ]);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(loaded.skills.len(), 3);
        let deploy = loaded.find("deploy").unwrap();
        assert_eq!(deploy.scope, SkillScope::Project);
        assert_eq!(deploy.description, "project deploy");
        let quick = loaded.find("quick").unwrap();
        assert_eq!(quick.scope, SkillScope::User);
        assert_eq!(quick.description, "quick helper");

        let prompt = format_skills_for_prompt(&loaded.skills);
        assert!(prompt.contains("<available_skills>"));
        assert!(prompt.contains("<name>deploy</name>"));
        assert!(prompt.contains("<description>quick helper</description>"));

        let invocation = format_skill_invocation(deploy, "to staging");
        assert!(invocation.contains("project steps"));
        assert!(invocation.ends_with("to staging"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn loads_skills_behind_symlinked_directories() {
        let dir = temp_dir("symlink");
        let package = dir.join("package");
        fs::create_dir_all(package.join("linked-skill")).unwrap();
        fs::write(
            package.join("linked-skill/SKILL.md"),
            "---\nname: linked-skill\ndescription: linked bundle\n---\n\nlinked steps",
        )
        .unwrap();
        let root = dir.join("skills");
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(
            package.join("linked-skill"),
            root.join("linked-skill"),
        );
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(
            package.join("linked-skill"),
            root.join("linked-skill"),
        );
        if linked.is_err() {
            // Symlink creation needs developer mode or privileges on Windows.
            let _ = fs::remove_dir_all(dir);
            return;
        }
        let loaded = load_skills(&[(root, SkillScope::Project)]);
        assert_eq!(loaded.skills.len(), 1, "diagnostics: {:?}", loaded.diagnostics);
        let skill = loaded.find("linked-skill").unwrap();
        assert_eq!(skill.description, "linked bundle");
        assert_eq!(skill.content, "linked steps");
        assert_eq!(skill.scope, SkillScope::Project);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn links_skill_folders_keeps_source_in_sync_and_unlinks_on_delete() {
        let dir = temp_dir("link");
        let package = dir.join("shared-skills");
        let alpha = package.join("alpha");
        let beta = package.join("beta");
        fs::create_dir_all(&alpha).unwrap();
        fs::create_dir_all(&beta).unwrap();
        fs::write(
            alpha.join("SKILL.md"),
            "---\nname: alpha\ndescription: linked alpha\n---\n\nalpha steps",
        )
        .unwrap();
        fs::write(
            beta.join("SKILL.md"),
            "---\nname: beta\ndescription: linked beta\n---\n\nbeta steps",
        )
        .unwrap();
        let root = dir.join("skills");

        // Link a single skill bundle.
        let outcome = link_skill_dir(&root, &alpha).unwrap();
        assert_eq!(outcome.linked, vec!["alpha".to_string()]);
        assert!(outcome.already_linked.is_empty());
        let loaded = load_skills(&[(root.clone(), SkillScope::User)]);
        assert_eq!(loaded.skills.len(), 1, "diagnostics: {:?}", loaded.diagnostics);
        let linked = loaded.find("alpha").unwrap();
        assert_eq!(linked.description, "linked alpha");
        let alpha_canon = clean_path(&fs::canonicalize(&alpha).unwrap());
        assert_eq!(linked.link_target.as_deref(), Some(alpha_canon.as_path()));

        // Editing through the loaded skill writes through the link to the source file.
        update_skill(linked, "alpha", "updated alpha", "new alpha body").unwrap();
        let source_text = fs::read_to_string(alpha.join("SKILL.md")).unwrap();
        assert!(source_text.contains("updated alpha"));
        assert!(source_text.contains("new alpha body"));
        // Editing the source is also picked up when reloading.
        fs::write(
            alpha.join("SKILL.md"),
            "---\nname: alpha\ndescription: source edit\n---\n\nsource body",
        )
        .unwrap();
        let reloaded = load_skills(&[(root.clone(), SkillScope::User)]);
        assert_eq!(reloaded.find("alpha").unwrap().description, "source edit");

        // Linking a folder of skills adds new ones and reports already-linked ones.
        let outcome = link_skill_dir(&root, &package).unwrap();
        assert_eq!(outcome.linked, vec!["beta".to_string()]);
        assert_eq!(outcome.already_linked, vec!["alpha".to_string()]);
        assert!(outcome.message().contains("beta"));
        let loaded = load_skills(&[(root.clone(), SkillScope::User)]);
        assert_eq!(loaded.skills.len(), 2);

        // Name collisions fail without touching the existing directory.
        let other = dir.join("other").join("alpha");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join("SKILL.md"),
            "---\nname: alpha\ndescription: other\n---\n\nother",
        )
        .unwrap();
        let err = link_skill_dir(&root, &other).unwrap_err();
        assert!(err.contains("已存在"), "{err}");
        assert!(alpha.join("SKILL.md").is_file());

        // Folders without SKILL.md are rejected.
        let empty = dir.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(link_skill_dir(&root, &empty).is_err());

        // Deleting a linked skill removes only the link; the source stays intact.
        delete_skill(reloaded.find("alpha").unwrap()).unwrap();
        assert!(!root.join("alpha").exists());
        assert!(alpha.join("SKILL.md").is_file());
        let remaining = load_skills(&[(root, SkillScope::User)]);
        assert!(remaining.find("alpha").is_none());
        assert!(remaining.find("beta").is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn create_update_delete_skill_roundtrip() {
        let dir = temp_dir("crud");
        let file = create_skill(&dir, "My Skill", "Does things: well", "Step 1\nStep 2").unwrap();
        assert!(file.ends_with("my-skill/SKILL.md"));
        assert!(create_skill(&dir, "My Skill", "dup", "x").is_err());
        let loaded = load_skills(&[(dir.clone(), SkillScope::User)]);
        assert_eq!(loaded.skills.len(), 1);
        let skill = &loaded.skills[0];
        assert_eq!(skill.name, "My Skill");
        assert_eq!(skill.description, "Does things: well");
        assert_eq!(skill.content, "Step 1\nStep 2");
        update_skill(skill, "My Skill", "Updated", "New body").unwrap();
        let loaded = load_skills(&[(dir.clone(), SkillScope::User)]);
        assert_eq!(loaded.skills[0].description, "Updated");
        delete_skill(&loaded.skills[0]).unwrap();
        assert!(load_skills(&[(dir.clone(), SkillScope::User)]).skills.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn slash_commands_expand_and_display_roundtrip() {
        let skill = Skill {
            name: "review".into(),
            description: "Review code".into(),
            content: "Check for bugs.".into(),
            file_path: PathBuf::from("/ws/.agents/skills/review/SKILL.md"),
            scope: SkillScope::Project,
            disable_model_invocation: false,
            link_target: None,
        };
        let skills = vec![skill];
        let expanded = expand_skill_input("/review src/main.rs  carefully ", &skills).unwrap();
        assert!(expanded.starts_with("<skill name=\"review\""));
        assert!(expanded.contains("Check for bugs."));
        assert!(expanded.ends_with("src/main.rs  carefully"));
        assert_eq!(
            skill_invocation_display(&expanded).as_deref(),
            Some("/review src/main.rs  carefully")
        );
        // Without arguments.
        let bare = expand_skill_input("/REVIEW", &skills).unwrap();
        assert_eq!(skill_invocation_display(&bare).as_deref(), Some("/review"));
        // Unknown skills and plain text stay untouched.
        assert!(expand_skill_input("/unknown hi", &skills).is_none());
        assert!(expand_skill_input("hello", &skills).is_none());
        assert_eq!(display_user_text("plain"), "plain");
    }
}
