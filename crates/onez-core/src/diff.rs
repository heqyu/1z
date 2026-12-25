//! File-change snapshots for the Changes inspector.
//!
//! Every successful `write` / `edit` tool call captures the file before and after the mutation
//! under `<home>/diffs/snapshots/<session>/<call>/` (`old.txt`, `new.txt`, `meta.json`). The
//! inspector summarizes the net change per file and writes `old.txt` / `new.txt` / `change.diff`
//! on demand when the user opens a diff.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::Tool;
use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use tokio_util::sync::CancellationToken;

use crate::engine::{
    AgentError, AgentTool, AgentToolResult, ToolExecutionMode, ToolResultPartial,
};
use crate::paths::AppPaths;

/// Kind of change derived from whether the file existed before and after the mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

impl ChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            ChangeKind::Added => "新增",
            ChangeKind::Modified => "修改",
            ChangeKind::Deleted => "删除",
        }
    }
}

/// Whether the file existed before and after the mutation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub existed_before: bool,
    pub existed_after: bool,
}

/// Captured contents of one file mutation.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub meta: SnapshotMeta,
    pub old: String,
    pub new: String,
}

impl Snapshot {
    pub fn kind(&self) -> ChangeKind {
        classify(
            self.meta.existed_before,
            self.meta.existed_after,
            &self.new,
        )
    }
}

/// Classifies a mutation from its before/after existence and final content.
pub fn classify(existed_before: bool, existed_after: bool, new: &str) -> ChangeKind {
    if !existed_before && existed_after {
        ChangeKind::Added
    } else if existed_before && (!existed_after || new.is_empty()) {
        ChangeKind::Deleted
    } else {
        ChangeKind::Modified
    }
}

/// Makes `value` safe as a single path component.
pub fn sanitize_component(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Directory holding one tool call's before/after snapshots. Snapshots belong to the workspace
/// rather than a conversation session, so forks and session deletion do not affect them.
pub fn snapshot_dir(paths: &AppPaths, _session_id: &str, tool_call_id: &str) -> PathBuf {
    paths
        .home
        .join("diffs")
        .join("snapshots")
        .join(sanitize_component(tool_call_id))
}

/// Directory where generated diff files are written for one changed file.
pub fn open_dir(paths: &AppPaths, session_id: &str, file_path: &str) -> PathBuf {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in file_path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let base = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    let name = if base.is_empty() { "file" } else { base };
    paths
        .home
        .join("diffs")
        .join("open")
        .join(sanitize_component(session_id))
        .join(format!("{}-{:08x}", sanitize_component(name), hash as u32))
}

/// Writes a snapshot for `tool_call_id`. Missing files are recorded as empty text with
/// `existed_* = false` in `meta.json`.
pub fn save_snapshot(
    paths: &AppPaths,
    session_id: &str,
    tool_call_id: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> std::io::Result<()> {
    let dir = snapshot_dir(paths, session_id, tool_call_id);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("old.txt"), before.unwrap_or(""))?;
    fs::write(dir.join("new.txt"), after.unwrap_or(""))?;
    let meta = SnapshotMeta {
        existed_before: before.is_some(),
        existed_after: after.is_some(),
    };
    fs::write(dir.join("meta.json"), serde_json::to_vec(&meta)?)?;
    Ok(())
}

/// Loads the snapshot of a tool call, if it was captured.
pub fn load_snapshot(paths: &AppPaths, session_id: &str, tool_call_id: &str) -> Option<Snapshot> {
    let dir = snapshot_dir(paths, session_id, tool_call_id);
    let meta: SnapshotMeta =
        serde_json::from_str(&fs::read_to_string(dir.join("meta.json")).ok()?).ok()?;
    let old = fs::read_to_string(dir.join("old.txt")).unwrap_or_default();
    let new = fs::read_to_string(dir.join("new.txt")).unwrap_or_default();
    Some(Snapshot { meta, old, new })
}

/// One old/new replacement pair from an `edit` tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditPair {
    pub old: String,
    pub new: String,
}

/// Extracts old/new replacement pairs from `edit` arguments (array, JSON string or legacy
/// top-level `oldText`/`newText`).
pub fn parse_edit_pairs(args: &serde_json::Value) -> Vec<EditPair> {
    let mut pairs = Vec::new();
    let mut push_pair = |item: &serde_json::Value| {
        let old = item
            .get("oldText")
            .or_else(|| item.get("old_text"))
            .and_then(|value| value.as_str());
        let new = item
            .get("newText")
            .or_else(|| item.get("new_text"))
            .and_then(|value| value.as_str());
        if let (Some(old), Some(new)) = (old, new) {
            pairs.push(EditPair {
                old: old.to_string(),
                new: new.to_string(),
            });
        }
    };
    match args.get("edits") {
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                push_pair(item);
            }
        }
        Some(serde_json::Value::String(text)) => {
            if let Ok(serde_json::Value::Array(items)) =
                serde_json::from_str::<serde_json::Value>(text)
            {
                for item in &items {
                    push_pair(item);
                }
            }
        }
        _ => push_pair(args),
    }
    pairs
}

/// Content written by a `write` tool call.
pub fn parse_write_content(args: &serde_json::Value) -> &str {
    args.get("content")
        .and_then(|value| value.as_str())
        .unwrap_or("")
}

/// Reconstructs a best-effort snapshot from tool arguments when no captured snapshot exists
/// (for example sessions recorded before snapshots were introduced).
pub fn fallback_snapshot(tool_name: &str, args: &serde_json::Value) -> Snapshot {
    if tool_name == "write" {
        let content = parse_write_content(args);
        Snapshot {
            meta: SnapshotMeta {
                existed_before: false,
                existed_after: true,
            },
            old: String::new(),
            new: content.to_string(),
        }
    } else {
        let pairs = parse_edit_pairs(args);
        let old = pairs
            .iter()
            .map(|pair| pair.old.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let new = pairs
            .iter()
            .map(|pair| pair.new.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Snapshot {
            meta: SnapshotMeta {
                existed_before: true,
                existed_after: true,
            },
            old,
            new,
        }
    }
}

/// Counts added and removed lines between `old` and `new` (`(added, removed)`).
pub fn line_changes(old: &str, new: &str) -> (usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let mut added = 0;
    let mut removed = 0;
    for op in diff.ops() {
        if op.tag() != similar::DiffTag::Equal {
            added += op.new_range().len();
            removed += op.old_range().len();
        }
    }
    (added, removed)
}

/// Builds a unified diff (four lines of context) between `old` and `new`.
pub fn unified_patch(path: &str, old: &str, new: &str) -> String {
    let diff = TextDiff::from_lines(old, new);
    let mut unified = diff.unified_diff();
    unified.context_radius(4);
    unified.header(path, path);
    let mut out = Vec::new();
    let _ = unified.to_writer(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// Kind of one line in an inline diff preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Hunk,
    Context,
    Added,
    Removed,
}

/// One line of an inline diff preview with old/new line numbers where applicable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

/// Kind of one aligned row in a two-column (split) diff view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffRowKind {
    Equal,
    Delete,
    Insert,
    Replace,
}

/// One aligned row of a diff: an unchanged line, a removed line, an added line, or a removed
/// line paired with the added line that replaced it. The split view draws both sides; the inline
/// view expands deleted lines before inserted lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub kind: DiffRowKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub old_text: String,
    pub new_text: String,
}

/// Builds aligned diff rows between `old` and `new` from the underlying diff operations.
/// Line numbers are 1-based; absent sides are `None` with empty text.
pub fn diff_rows(old: &str, new: &str) -> Vec<DiffRow> {
    use similar::DiffTag;

    let diff = TextDiff::from_lines(old, new);
    let mut rows = Vec::new();
    for op in diff.ops() {
        let mut old_lines: Vec<(u32, String)> = Vec::new();
        let mut new_lines: Vec<(u32, String)> = Vec::new();
        for change in diff.iter_changes(op) {
            let text = change.value().trim_end_matches(['\n', '\r']).to_string();
            match change.tag() {
                ChangeTag::Equal => {
                    let old_line = change.old_index().map(|index| index as u32 + 1);
                    let new_line = change.new_index().map(|index| index as u32 + 1);
                    rows.push(DiffRow {
                        kind: DiffRowKind::Equal,
                        old_line,
                        new_line,
                        old_text: text.clone(),
                        new_text: text,
                    });
                }
                ChangeTag::Delete => {
                    if let Some(index) = change.old_index() {
                        old_lines.push((index as u32 + 1, text));
                    }
                }
                ChangeTag::Insert => {
                    if let Some(index) = change.new_index() {
                        new_lines.push((index as u32 + 1, text));
                    }
                }
            }
        }
        match op.tag() {
            DiffTag::Equal => {}
            DiffTag::Delete => {
                for (line, text) in old_lines {
                    rows.push(DiffRow {
                        kind: DiffRowKind::Delete,
                        old_line: Some(line),
                        new_line: None,
                        old_text: text,
                        new_text: String::new(),
                    });
                }
            }
            DiffTag::Insert => {
                for (line, text) in new_lines {
                    rows.push(DiffRow {
                        kind: DiffRowKind::Insert,
                        old_line: None,
                        new_line: Some(line),
                        old_text: String::new(),
                        new_text: text,
                    });
                }
            }
            DiffTag::Replace => {
                let count = old_lines.len().max(new_lines.len());
                for index in 0..count {
                    let old = old_lines.get(index);
                    let new = new_lines.get(index);
                    let kind = match (old, new) {
                        (Some(_), Some(_)) => DiffRowKind::Replace,
                        (Some(_), None) => DiffRowKind::Delete,
                        (None, Some(_)) => DiffRowKind::Insert,
                        (None, None) => continue,
                    };
                    rows.push(DiffRow {
                        kind,
                        old_line: old.map(|(line, _)| *line),
                        new_line: new.map(|(line, _)| *line),
                        old_text: old.map(|(_, text)| text.clone()).unwrap_or_default(),
                        new_text: new.map(|(_, text)| text.clone()).unwrap_or_default(),
                    });
                }
            }
        }
    }
    rows
}

/// Builds grouped inline diff lines between `old` and `new` with `context` unchanged lines.
pub fn diff_lines(old: &str, new: &str, context: usize) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(old, new);
    let mut out = Vec::new();
    for group in diff.grouped_ops(context) {
        let Some(first) = group.first() else {
            continue;
        };
        let last = group.last().unwrap_or(first);
        let old_start = first.old_range().start;
        let new_start = first.new_range().start;
        let old_len = last.old_range().end.saturating_sub(old_start);
        let new_len = last.new_range().end.saturating_sub(new_start);
        out.push(DiffLine {
            kind: DiffLineKind::Hunk,
            old_line: None,
            new_line: None,
            text: format!(
                "@@ -{},{} +{},{} @@",
                old_start + 1,
                old_len,
                new_start + 1,
                new_len
            ),
        });
        for op in &group {
            for change in diff.iter_changes(op) {
                let text = change
                    .value()
                    .trim_end_matches(['\n', '\r'])
                    .to_string();
                let old_line = change.old_index().map(|index| index as u32 + 1);
                let new_line = change.new_index().map(|index| index as u32 + 1);
                let kind = match change.tag() {
                    ChangeTag::Equal => DiffLineKind::Context,
                    ChangeTag::Delete => DiffLineKind::Removed,
                    ChangeTag::Insert => DiffLineKind::Added,
                };
                out.push(DiffLine {
                    kind,
                    old_line,
                    new_line,
                    text,
                });
            }
        }
    }
    out
}

/// Splits a command line template, honouring double quotes around paths with spaces.
pub fn split_command_line(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_chars = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_chars = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_chars {
                    tokens.push(std::mem::take(&mut current));
                    has_chars = false;
                }
            }
            c => {
                current.push(c);
                has_chars = true;
            }
        }
    }
    if has_chars {
        tokens.push(current);
    }
    tokens
}

/// Builds the program and arguments from a configured diff command template.
///
/// `{old}`, `{new}` and `{diff}` placeholders are replaced wherever they appear. Without any
/// placeholder, tokens named `old.txt` / `new.txt` (or ending in those names) are replaced with the
/// generated paths, and any still-missing paths are appended at the end.
pub fn build_launch_command(
    template: &str,
    old: &str,
    new: &str,
    diff: &str,
) -> Option<(String, Vec<String>)> {
    let mut tokens = split_command_line(template);
    if tokens.is_empty() {
        return None;
    }
    let has_placeholder = tokens.iter().any(|token| {
        token.contains("{old}") || token.contains("{new}") || token.contains("{diff}")
    });
    if has_placeholder {
        for token in &mut tokens {
            *token = token
                .replace("{old}", old)
                .replace("{new}", new)
                .replace("{diff}", diff);
        }
    } else {
        let mut replaced_old = false;
        let mut replaced_new = false;
        for token in &mut tokens {
            let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
            if base == "old.txt" {
                *token = old.to_string();
                replaced_old = true;
            } else if base == "new.txt" {
                *token = new.to_string();
                replaced_new = true;
            }
        }
        if !replaced_old {
            tokens.push(old.to_string());
        }
        if !replaced_new {
            tokens.push(new.to_string());
        }
    }
    let program = tokens.remove(0);
    Some((program, tokens))
}

/// Wraps a built-in tool to capture the touched file's contents before and after execution.
pub struct SnapshotTool {
    inner: Arc<dyn AgentTool>,
    paths: AppPaths,
    workspace: PathBuf,
    session_id: String,
}

impl SnapshotTool {
    pub fn new(
        inner: Arc<dyn AgentTool>,
        paths: AppPaths,
        workspace: PathBuf,
        session_id: String,
    ) -> SnapshotTool {
        SnapshotTool {
            inner,
            paths,
            workspace,
            session_id,
        }
    }
}

#[async_trait]
impl AgentTool for SnapshotTool {
    fn schema(&self) -> &Tool {
        self.inner.schema()
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.inner.execution_mode()
    }

    fn prepare_arguments(
        &self,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        self.inner.prepare_arguments(args)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let path = params
            .get("path")
            .and_then(|value| value.as_str())
            .map(|path| resolve_in_workspace(&self.workspace, path));
        let before = path.as_deref().and_then(read_optional_text);
        let result = self
            .inner
            .execute(tool_call_id, params, signal, on_update)
            .await;
        if result.is_ok() {
            if let Some(path) = &path {
                let after = read_optional_text(path);
                let _ = save_snapshot(
                    &self.paths,
                    &self.session_id,
                    tool_call_id,
                    before.as_deref(),
                    after.as_deref(),
                );
            }
        }
        result
    }
}

fn resolve_in_workspace(workspace: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    }
}

fn read_optional_text(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_tools::{create_write_tool, ExecutionToolContext, OsExecutionEnv};

    #[test]
    fn snapshots_roundtrip_and_classify_changes() {
        let root = std::env::temp_dir().join(format!("1z-diff-test-{}", crate::util::new_id("t")));
        let paths = AppPaths::at(root.join("home"));
        save_snapshot(&paths, "s-1", "call-1", None, Some("one\ntwo\n")).unwrap();
        let added = load_snapshot(&paths, "s-1", "call-1").unwrap();
        assert!(!added.meta.existed_before);
        assert!(added.meta.existed_after);
        assert_eq!(added.old, "");
        assert_eq!(added.new, "one\ntwo\n");
        assert_eq!(added.kind(), ChangeKind::Added);

        save_snapshot(&paths, "s-1", "call-2", Some("one\ntwo\n"), Some("one\nthree\n")).unwrap();
        assert_eq!(load_snapshot(&paths, "s-1", "call-2").unwrap().kind(), ChangeKind::Modified);

        save_snapshot(&paths, "s-1", "call-3", Some("one\n"), Some("")).unwrap();
        assert_eq!(load_snapshot(&paths, "s-1", "call-3").unwrap().kind(), ChangeKind::Deleted);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn line_changes_and_patch_describe_the_edit() {
        let old = "a\nb\nc\n";
        let new = "a\nB\nc\nd\n";
        assert_eq!(line_changes(old, new), (2, 1));
        let patch = unified_patch("note.txt", old, new);
        assert!(patch.starts_with("--- note.txt\n+++ note.txt\n"));
        assert!(patch.contains("-b\n"));
        assert!(patch.contains("+B\n"));
        assert!(patch.contains("+d\n"));
    }

    #[test]
    fn launch_command_supports_placeholders_and_old_new_names() {
        let (program, args) = build_launch_command(
            r#""E:\aigc\Winc\target\release\winc.exe" -w -d {old} {new}"#,
            r"C:\tmp\old.txt",
            r"C:\tmp\new.txt",
            r"C:\tmp\change.diff",
        )
        .unwrap();
        assert_eq!(program, r"E:\aigc\Winc\target\release\winc.exe");
        assert_eq!(
            args,
            vec![
                "-w".to_string(),
                "-d".to_string(),
                r"C:\tmp\old.txt".to_string(),
                r"C:\tmp\new.txt".to_string()
            ]
        );

        // The literal example from the settings hint keeps working.
        let (program, args) = build_launch_command(
            r"E:\aigc\Winc\target\release\winc.exe -w -d old.txt new.txt",
            "/tmp/old.txt",
            "/tmp/new.txt",
            "/tmp/change.diff",
        )
        .unwrap();
        assert_eq!(program, r"E:\aigc\Winc\target\release\winc.exe");
        assert_eq!(
            args,
            vec![
                "-w".to_string(),
                "-d".to_string(),
                "/tmp/old.txt".to_string(),
                "/tmp/new.txt".to_string()
            ]
        );

        // A bare program gets the two files appended.
        let (program, args) =
            build_launch_command("meld", "/tmp/old.txt", "/tmp/new.txt", "/tmp/change.diff").unwrap();
        assert_eq!(program, "meld");
        assert_eq!(args, vec!["/tmp/old.txt".to_string(), "/tmp/new.txt".to_string()]);
    }

    #[test]
    fn diff_rows_align_replacements_and_expose_line_numbers() {
        let rows = diff_rows("a\nb\nc\n", "a\nB\nC\nd\n");
        let kinds: Vec<DiffRowKind> = rows.iter().map(|row| row.kind).collect();
        assert_eq!(
            kinds,
            vec![
                DiffRowKind::Equal,
                DiffRowKind::Replace,
                DiffRowKind::Replace,
                DiffRowKind::Insert
            ]
        );
        assert_eq!(rows[0].old_text, "a");
        assert_eq!((rows[0].old_line, rows[0].new_line), (Some(1), Some(1)));
        assert_eq!(rows[1].old_text, "b");
        assert_eq!(rows[1].new_text, "B");
        assert_eq!((rows[1].old_line, rows[1].new_line), (Some(2), Some(2)));
        assert_eq!(rows[2].old_text, "c");
        assert_eq!(rows[2].new_text, "C");
        assert_eq!(rows[3].old_line, None);
        assert_eq!(rows[3].new_line, Some(4));
        assert_eq!(rows[3].new_text, "d");

        // A pure deletion pairs an old line with an empty new side.
        let deleted = diff_rows("a\nb\n", "a\n");
        assert_eq!(deleted.len(), 2);
        assert_eq!(deleted[1].kind, DiffRowKind::Delete);
        assert_eq!(deleted[1].old_line, Some(2));
        assert_eq!(deleted[1].new_line, None);
        assert_eq!(deleted[1].old_text, "b");
        assert!(deleted[1].new_text.is_empty());
    }

    #[test]
    fn inline_diff_lines_keep_line_numbers_and_hunks() {
        let lines = diff_lines("a\nb\nc\n", "a\nB\nc\nd\n", 3);
        assert_eq!(lines[0].kind, DiffLineKind::Hunk);
        assert_eq!(lines[0].text, "@@ -1,3 +1,4 @@");
        assert!(lines
            .iter()
            .any(|line| line.kind == DiffLineKind::Removed
                && line.text == "b"
                && line.old_line == Some(2)));
        assert!(lines
            .iter()
            .any(|line| line.kind == DiffLineKind::Added
                && line.text == "B"
                && line.new_line == Some(2)));
        let added = lines
            .iter()
            .find(|line| line.kind == DiffLineKind::Added && line.text == "d")
            .unwrap();
        assert_eq!(added.new_line, Some(4));
        assert_eq!(added.old_line, None);
    }

    #[test]
    fn edit_pairs_parse_array_string_and_legacy_arguments() {
        assert_eq!(
            parse_edit_pairs(&serde_json::json!({
                "edits": [{"oldText": "a", "newText": "b"}]
            })),
            vec![EditPair { old: "a".into(), new: "b".into() }]
        );
        assert_eq!(
            parse_edit_pairs(&serde_json::json!({
                "edits": "[{\"old_text\": \"c\", \"new_text\": \"d\"}]"
            })),
            vec![EditPair { old: "c".into(), new: "d".into() }]
        );
        assert_eq!(
            parse_edit_pairs(&serde_json::json!({"oldText": "x", "newText": "y"})),
            vec![EditPair { old: "x".into(), new: "y".into() }]
        );
    }

    #[tokio::test]
    async fn snapshot_tool_records_before_and_after_contents() {
        let root = std::env::temp_dir().join(format!("1z-diff-tool-{}", crate::util::new_id("t")));
        let home = root.join("home");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(&home);
        let env = Arc::new(OsExecutionEnv::with_cwd(workspace.clone()));
        let ctx = ExecutionToolContext::new(env.clone(), Some(env));
        let tool = SnapshotTool::new(
            crate::agent::adapt_builtin_tool(create_write_tool(&ctx)),
            paths.clone(),
            workspace.clone(),
            "s-snap".into(),
        );
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});

        let result = tool
            .execute(
                "call-first",
                serde_json::json!({"path": "note.txt", "content": "one\ntwo\n"}),
                CancellationToken::new(),
                noop.clone(),
            )
            .await;
        assert!(result.is_ok());
        let snap = load_snapshot(&paths, "s-snap", "call-first").expect("first snapshot");
        assert_eq!(snap.kind(), ChangeKind::Added);
        assert_eq!(snap.new, "one\ntwo\n");

        let result = tool
            .execute(
                "call-second",
                serde_json::json!({"path": "note.txt", "content": "one\nthree\n"}),
                CancellationToken::new(),
                noop,
            )
            .await;
        assert!(result.is_ok());
        let snap = load_snapshot(&paths, "s-snap", "call-second").expect("second snapshot");
        assert_eq!(snap.kind(), ChangeKind::Modified);
        assert_eq!(snap.old, "one\ntwo\n");
        assert_eq!(snap.new, "one\nthree\n");
        let _ = fs::remove_dir_all(&root);
    }
}
