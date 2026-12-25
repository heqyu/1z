//! 工具路径的规范化与解析：处理 `@` 前缀、Unicode 空白、`~` 与 `file://`。

use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

/// 需归一化为 ASCII 空格的 Unicode 空白字符。
const UNICODE_SPACES: &[char] = &[
    '\u{00A0}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}',
    '\u{2009}', '\u{200A}', '\u{202F}', '\u{205F}', '\u{3000}',
];

/// 模型在 AM/PM 时间戳中常写出的窄不换行空格。
const NARROW_NO_BREAK_SPACE: char = '\u{202F}';

/// 将 Unicode 空白归一化为 ASCII 空格，并剥离首个 `@` 前缀。
pub fn normalize_tool_path(path: &str) -> String {
    let mut out: String = path
        .chars()
        .map(|c| if UNICODE_SPACES.contains(&c) { ' ' } else { c })
        .collect();
    if out.starts_with('@') {
        out.remove(0);
    }
    out
}

/// 将工具传入的原始路径解析为绝对路径：展开 `~` 与 `file://`，再做词法清理。
///
/// 仅折叠 `.` 与 `..`，不解析符号链接。
pub fn resolve_workspace_path(cwd: &Path, raw: &str) -> PathBuf {
    let normalized = normalize_tool_path(raw);
    let expanded = expand_home(&normalized);
    let path = match file_url_to_path(&expanded) {
        Some(local) => local,
        None => expanded,
    };
    let candidate = PathBuf::from(path);
    if candidate.is_absolute() {
        normalize_absolute(&candidate)
    } else {
        normalize_absolute(&cwd.join(candidate))
    }
}

/// 解析 `read` 工具的路径：基础路径不存在时尝试排版变体（AM/PM 窄空格、NFD、右单引号）。
///
/// 返回首个存在的候选；均不存在时返回基础路径，交由读操作报不存在错误。
pub async fn resolve_read_path(cwd: &Path, raw: &str) -> PathBuf {
    let resolved = resolve_workspace_path(cwd, raw);
    let mut variants: Vec<PathBuf> = Vec::new();
    let text = resolved.to_string_lossy().into_owned();
    let mut push = |candidate: String| {
        let path = PathBuf::from(candidate);
        if !variants.contains(&path) {
            variants.push(path);
        }
    };
    push(text.clone());
    push(replace_am_pm_space(&text));
    push(nfd(&text));
    push(text.replace('\'', "\u{2019}"));
    push(replace_apostrophe(&nfd(&text), '\u{2019}'));
    for variant in &variants {
        if tokio::fs::try_exists(variant).await.unwrap_or(false) {
            return variant.clone();
        }
    }
    resolved
}

/// 展开 `~`、`~/...` 与 Windows 下的 `~\...`；不展开 `~user` 或环境变量。
fn expand_home(path: &str) -> String {
    let home = || {
        dirs::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    if path == "~" {
        let home = home();
        if !home.is_empty() {
            return home;
        }
        return path.to_string();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        let home = home();
        if !home.is_empty() {
            return format!("{home}/{rest}");
        }
        return path.to_string();
    }
    #[cfg(windows)]
    if let Some(rest) = path.strip_prefix("~\\") {
        let home = home();
        if !home.is_empty() {
            return format!("{home}\\{rest}");
        }
    }
    path.to_string()
}

/// 将 `file://` URL 转为本地路径；无法解析时返回 `None` 保留字面量。
fn file_url_to_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    if let Some(drive_rest) = rest.strip_prefix('/') {
        if drive_rest.len() >= 2 && drive_rest.as_bytes()[1] == b':' {
            return Some(drive_rest.to_string());
        }
        return Some(format!("/{drive_rest}"));
    }
    Some(rest.to_string())
}

/// 词法清理路径：折叠 `.` 与 `..`，不访问文件系统。
fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// 将空格紧跟 `AM.`/`PM.`（不区分大小写）替换为窄不换行空格。
fn replace_am_pm_space(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if index + 3 < bytes.len() && bytes[index] == b' ' {
            let am = bytes[index + 1].to_ascii_lowercase();
            let m = bytes[index + 2].to_ascii_lowercase();
            let dot = bytes[index + 3];
            if (am == b'a' || am == b'p') && m == b'm' && dot == b'.' {
                out.push(NARROW_NO_BREAK_SPACE);
                out.push(bytes[index + 1] as char);
                out.push(bytes[index + 2] as char);
                out.push('.');
                index += 4;
                continue;
            }
        }
        let length = utf8_char_len(bytes[index]);
        let end = (index + length).min(bytes.len());
        if let Ok(slice) = std::str::from_utf8(&bytes[index..end]) {
            out.push_str(slice);
        }
        index = end;
    }
    out
}

fn replace_apostrophe(text: &str, with: char) -> String {
    text.replace('\'', &with.to_string())
}

fn nfd(text: &str) -> String {
    text.nfd().collect()
}

fn utf8_char_len(first_byte: u8) -> usize {
    if first_byte < 0x80 {
        1
    } else if first_byte >> 5 == 0b110 {
        2
    } else if first_byte >> 4 == 0b1110 {
        3
    } else if first_byte >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_unicode_spaces_and_strips_at_prefix() {
        assert_eq!(normalize_tool_path("@/foo/bar"), "/foo/bar");
        assert_eq!(normalize_tool_path("\u{00A0}foo"), " foo");
        assert_eq!(normalize_tool_path("a\u{2003}b"), "a b");
        assert_eq!(normalize_tool_path("foo/bar"), "foo/bar");
    }

    #[test]
    fn resolves_relative_and_absolute_paths_lexically() {
        let cwd = Path::new("/workspace/project");
        assert_eq!(
            resolve_workspace_path(cwd, "src/../README.md"),
            PathBuf::from("/workspace/project/README.md")
        );
        assert_eq!(
            resolve_workspace_path(cwd, "./a/./b"),
            PathBuf::from("/workspace/project/a/b")
        );
        assert_eq!(
            resolve_workspace_path(cwd, "@docs/../docs/spec.md"),
            PathBuf::from("/workspace/project/docs/spec.md")
        );
    }

    #[test]
    fn expands_tilde_with_home_directory() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        assert_eq!(resolve_workspace_path(Path::new("/w"), "~"), home);
        assert_eq!(
            resolve_workspace_path(Path::new("/w"), "~/notes/a.md"),
            normalize_absolute(&home.join("notes/a.md"))
        );
        // 不展开 `~user` 形式。
        assert_eq!(
            resolve_workspace_path(Path::new("/w"), "~other/a"),
            normalize_absolute(&Path::new("/w").join("~other/a"))
        );
    }

    #[test]
    fn converts_file_urls_and_keeps_unknown_forms_literal() {
        assert_eq!(
            resolve_workspace_path(Path::new("/w"), "file:///abs/path"),
            PathBuf::from("/abs/path")
        );
        #[cfg(windows)]
        assert_eq!(
            resolve_workspace_path(Path::new("C:/w"), "file:///C:/tmp/a.txt"),
            PathBuf::from("C:/tmp/a.txt")
        );
        // 无 `file://` 前缀的字面量保持相对路径解析。
        assert_eq!(
            resolve_workspace_path(Path::new("/w"), "file:/weird"),
            PathBuf::from("/w/file:/weird")
        );
    }

    #[test]
    fn replaces_space_before_ampm_only() {
        assert_eq!(
            replace_am_pm_space("log 2024-01-01 2 PM.txt"),
            "log 2024-01-01 2\u{202F}PM.txt"
        );
        assert_eq!(
            replace_am_pm_space("log 10 AM.json"),
            "log 10\u{202F}AM.json"
        );
        assert_eq!(replace_am_pm_space("a b c.txt"), "a b c.txt");
    }

    #[test]
    fn nfd_decomposes_precomposed_characters() {
        let precomposed = "café";
        let decomposed = nfd(precomposed);
        assert_ne!(precomposed, decomposed);
        assert_eq!(decomposed.chars().count(), 5);
    }

    #[tokio::test]
    async fn read_path_falls_back_to_typographic_variant() {
        let dir = std::env::temp_dir().join(format!("1z-path-test-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        // 智能右单引号命名的文件。
        let name = "it\u{2019}s a file.txt";
        std::fs::write(dir.join(name), "content").unwrap();
        let resolved = resolve_read_path(&dir, "it's a file.txt").await;
        assert_eq!(resolved, dir.join(name));

        // NFD 命名的文件。
        let decomposed = dir.join("cafe\u{301}.txt");
        std::fs::write(&decomposed, "content").unwrap();
        let resolved = resolve_read_path(&dir, "café.txt").await;
        assert_eq!(resolved, decomposed);

        // 不存在时返回基础路径，交由读操作报不存在。
        let missing = resolve_read_path(&dir, "nope.txt").await;
        assert_eq!(missing, dir.join("nope.txt"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
