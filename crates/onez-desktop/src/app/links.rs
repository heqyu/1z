//! Clickable Markdown links: classify a link target and open it with the configured external
//! editor (files, at the referenced line) or the system browser (web URLs).

use super::OnezApp;
use crate::inspector::EditorLocation;
use onez_core::paths::display_path;
use std::path::{Path, PathBuf};

/// What a clicked Markdown link points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MarkdownLinkTarget {
    /// A web or mail URL, opened in the system browser.
    Url(String),
    /// A file opened with the external editor configured in settings.
    File {
        path: PathBuf,
        location: Option<EditorLocation>,
    },
}

/// Classifies a Markdown link target. Relative paths resolve against `workspace`.
///
/// A position inside the file may be written as `#L12`, `#L12C5`, `#L12-L30` (GitHub anchors),
/// or as `:12`, `:12:5`, `:10-20` (editor style); it is reported alongside the path so clicking
/// the link opens the editor at that line instead of the top of the file.
pub(crate) fn parse_markdown_link(workspace: &Path, target: &str) -> Option<MarkdownLinkTarget> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return Some(MarkdownLinkTarget::Url(target.to_string()));
    }
    let (path_part, fragment) = match target.split_once('#') {
        Some((path, fragment)) => (path.trim(), Some(fragment)),
        None => (target, None),
    };
    // `#L12` alone is a line anchor with no file.
    if path_part.is_empty() || path_part.starts_with(':') {
        return None;
    }
    let location = parse_line_anchor(fragment).or_else(|| parse_line_suffix(path_part).1);
    let path_part = parse_line_suffix(path_part).0.trim();
    if path_part.is_empty() {
        return None;
    }
    let path = Path::new(path_part);
    let path = if path.is_absolute() || workspace.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    Some(MarkdownLinkTarget::File { path, location })
}

/// Parses a GitHub-style fragment: `L12`, `L12C5`, `L12-L30`.
fn parse_line_anchor(fragment: Option<&str>) -> Option<EditorLocation> {
    let (start, end) = match fragment?.trim().split_once('-') {
        Some((start, end)) => (start, Some(end)),
        None => (fragment?.trim(), None),
    };
    let (line, column) = parse_anchor_part(start)?;
    let end_line = match end {
        Some(end) => Some(parse_anchor_part(end)?.0),
        None => None,
    };
    Some(EditorLocation {
        line,
        column,
        end_line,
    })
}

/// `L12` / `L12C5` → `(12, column)`.
fn parse_anchor_part(text: &str) -> Option<(u32, Option<u32>)> {
    let body = text.trim().strip_prefix(['L', 'l'])?;
    let (line, column) = match body.split_once(['C', 'c']) {
        Some((line, column)) => (line, Some(parse_line_number(column)?)),
        None => (body, None),
    };
    Some((parse_line_number(line)?, column))
}

/// Splits a trailing `:12`, `:12:5` or `:10-20` line suffix off a path. Returns the path without
/// the suffix and the parsed location. A Windows drive colon (`C:\path`) never matches because
/// what follows it is not a number.
fn parse_line_suffix(path: &str) -> (&str, Option<EditorLocation>) {
    // Left to right: `path:12:5` must be tried before its `:5` tail.
    for (index, _) in path.match_indices(':') {
        if index < 2 {
            continue;
        }
        if let Some(location) = parse_location_suffix(&path[index + 1..]) {
            return (&path[..index], Some(location));
        }
    }
    (path, None)
}

/// `12`, `12:5` or `10-20` → a location.
fn parse_location_suffix(suffix: &str) -> Option<EditorLocation> {
    if let Some((line, column)) = suffix.split_once(':') {
        return Some(EditorLocation {
            line: parse_line_number(line)?,
            column: Some(parse_line_number(column)?),
            end_line: None,
        });
    }
    if let Some((start, end)) = suffix.split_once('-') {
        let line = parse_line_number(start)?;
        let end_line = parse_line_number(end)?;
        return (end_line > line).then_some(EditorLocation {
            line,
            column: None,
            end_line: Some(end_line),
        });
    }
    Some(EditorLocation {
        line: parse_line_number(suffix)?,
        column: None,
        end_line: None,
    })
}

fn parse_line_number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|value| *value > 0)
}

impl OnezApp {
    /// Opens a clicked Markdown link: web URLs in the system browser, files with the external
    /// editor configured in settings (falling back to the system default handler when none is
    /// set), jumping to the referenced line when the link carries one.
    pub(crate) fn open_markdown_link(&mut self, target: &str) {
        match parse_markdown_link(&self.workspace, target) {
            Some(MarkdownLinkTarget::Url(url)) => {
                if let Err(err) = onez_core::mcp::oauth::open_url_in_browser(&url) {
                    self.pending_toast = Some(format!("无法打开链接：{err}"));
                }
            }
            Some(MarkdownLinkTarget::File { path, location }) => {
                if !path.exists() {
                    self.pending_toast = Some(format!("文件不存在：{}", display_path(&path)));
                    return;
                }
                let result = match location {
                    Some(location) => {
                        crate::inspector::open_path_at(&self.config.editor_command, &path, location)
                    }
                    None => {
                        crate::inspector::open_path_with_editor(&self.config.editor_command, &path)
                    }
                };
                if let Err(err) = result {
                    self.pending_toast = Some(format!("无法打开文件：{err}"));
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> PathBuf {
        PathBuf::from(r"E:\aigc\1z")
    }

    fn file(path: &str, location: Option<EditorLocation>) -> Option<MarkdownLinkTarget> {
        Some(MarkdownLinkTarget::File {
            path: workspace().join(path),
            location,
        })
    }

    fn at(line: u32, column: Option<u32>, end_line: Option<u32>) -> Option<EditorLocation> {
        Some(EditorLocation {
            line,
            column,
            end_line,
        })
    }

    #[test]
    fn relative_links_resolve_against_the_workspace() {
        assert_eq!(
            parse_markdown_link(&workspace(), "crates/onez-core/src/memory.rs"),
            file("crates/onez-core/src/memory.rs", None)
        );
    }

    #[test]
    fn github_anchors_address_a_line_column_and_range() {
        assert_eq!(
            parse_markdown_link(&workspace(), "crates/onez-core/src/memory.rs#L73"),
            file("crates/onez-core/src/memory.rs", at(73, None, None))
        );
        assert_eq!(
            parse_markdown_link(&workspace(), "crates/onez-core/src/memory.rs#L73C5"),
            file("crates/onez-core/src/memory.rs", at(73, Some(5), None))
        );
        assert_eq!(
            parse_markdown_link(&workspace(), "README.md#L12-L30"),
            file("README.md", at(12, None, Some(30)))
        );
    }

    #[test]
    fn editor_style_suffixes_address_a_line_column_and_range() {
        assert_eq!(
            parse_markdown_link(&workspace(), "crates/onez-core/src/memory.rs:73"),
            file("crates/onez-core/src/memory.rs", at(73, None, None))
        );
        assert_eq!(
            parse_markdown_link(&workspace(), "crates/onez-core/src/memory.rs:73:5"),
            file("crates/onez-core/src/memory.rs", at(73, Some(5), None))
        );
        assert_eq!(
            parse_markdown_link(&workspace(), "README.md:12-30"),
            file("README.md", at(12, None, Some(30)))
        );
    }

    #[test]
    fn a_windows_drive_colon_is_not_a_line_suffix() {
        assert_eq!(
            parse_markdown_link(&workspace(), r"E:\aigc\1z\Cargo.toml"),
            Some(MarkdownLinkTarget::File {
                path: PathBuf::from(r"E:\aigc\1z\Cargo.toml"),
                location: None,
            })
        );
        assert_eq!(
            parse_markdown_link(&workspace(), r"E:\aigc\1z\Cargo.toml:7"),
            Some(MarkdownLinkTarget::File {
                path: PathBuf::from(r"E:\aigc\1z\Cargo.toml"),
                location: at(7, None, None),
            })
        );
    }

    #[test]
    fn absolute_and_rooted_links_stay_as_they_are() {
        let absolute = workspace().join("Cargo.toml");
        assert_eq!(
            parse_markdown_link(&workspace(), &absolute.to_string_lossy()),
            Some(MarkdownLinkTarget::File {
                path: absolute,
                location: None,
            })
        );
        assert_eq!(
            parse_markdown_link(&PathBuf::new(), "crates/onez-core/src/memory.rs:73"),
            Some(MarkdownLinkTarget::File {
                path: PathBuf::from("crates/onez-core/src/memory.rs"),
                location: at(73, None, None),
            })
        );
    }

    #[test]
    fn web_urls_open_in_the_browser() {
        assert_eq!(
            parse_markdown_link(&workspace(), "https://github.com/bigfish1913/pi-rust"),
            Some(MarkdownLinkTarget::Url(
                "https://github.com/bigfish1913/pi-rust".into()
            ))
        );
        assert_eq!(
            parse_markdown_link(&workspace(), "mailto:agent@example.com"),
            Some(MarkdownLinkTarget::Url("mailto:agent@example.com".into()))
        );
    }

    #[test]
    fn anchor_only_empty_and_bad_numbers_are_ignored() {
        assert_eq!(parse_markdown_link(&workspace(), ""), None);
        assert_eq!(parse_markdown_link(&workspace(), "   "), None);
        assert_eq!(parse_markdown_link(&workspace(), "#L12"), None);
        assert_eq!(parse_markdown_link(&workspace(), ":73"), None);
        // A non-numeric suffix is part of the path, so the link still opens the file.
        assert_eq!(
            parse_markdown_link(&workspace(), "README.md:L?"),
            file("README.md:L?", None)
        );
        // Line 0 and a reversed range are not a location.
        assert_eq!(
            parse_markdown_link(&workspace(), "README.md#L0"),
            file("README.md", None)
        );
        assert_eq!(
            parse_markdown_link(&workspace(), "README.md:30-12"),
            file("README.md:30-12", None)
        );
    }
}
