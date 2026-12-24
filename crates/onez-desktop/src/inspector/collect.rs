//! Build file and turn summaries from mutation history or checkpoint contents, without rendering.

use super::{file_basename, workspace_relative, ChangedFile, ChangedTurn};
use crate::app::find_tool_result;
use onez_core::checkpoint::{CheckpointChange, CheckpointFile};
use onez_core::diff::{self as file_diff, ChangeKind as FileChangeKind};
use onez_core::session::{self, Session};
use onez_core::types::{AgentMessage, Content, ToolResultMessage};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

// ---- changes collection -----------------------------------------------------------------

#[derive(Debug, Clone)]
struct FileAccumulator {
    path: String,
    first_old: String,
    first_existed: bool,
    last_new: String,
    last_existed_after: bool,
    first_kind: Option<FileChangeKind>,
    last_kind: Option<FileChangeKind>,
    all_snapshots: bool,
    summed_added: usize,
    summed_removed: usize,
    running: bool,
    has_success: bool,
}

struct TurnAccumulator {
    index: usize,
    prompt: String,
    files: Vec<FileAccumulator>,
}

struct PreparedSnapshot {
    old: String,
    new: String,
    existed_before: bool,
    existed_after: bool,
}

struct PreparedSuccess {
    kind: FileChangeKind,
    added: usize,
    removed: usize,
    snapshot: Option<PreparedSnapshot>,
}

struct PreparedOp {
    failed: bool,
    running: bool,
    success: Option<PreparedSuccess>,
}

fn prepare_op(
    tool_name: &str,
    args: &serde_json::Value,
    result: Option<&ToolResultMessage>,
    paths: &onez_core::AppPaths,
    session_id: Option<&str>,
    call_id: &str,
    live: bool,
) -> PreparedOp {
    if result.is_some_and(|result| result.is_error) {
        return PreparedOp {
            failed: true,
            running: false,
            success: None,
        };
    }
    if result.is_none() && live {
        return PreparedOp {
            failed: false,
            running: true,
            success: None,
        };
    }
    let snapshot = session_id.and_then(|id| file_diff::load_snapshot(paths, id, call_id));
    let success = if let Some(snapshot) = snapshot {
        let (added, removed) = file_diff::line_changes(&snapshot.old, &snapshot.new);
        PreparedSuccess {
            kind: snapshot.kind(),
            added,
            removed,
            snapshot: Some(PreparedSnapshot {
                old: snapshot.old,
                new: snapshot.new,
                existed_before: snapshot.meta.existed_before,
                existed_after: snapshot.meta.existed_after,
            }),
        }
    } else {
        let (added, removed) = fallback_counts(tool_name, args, result);
        let kind = fallback_kind(tool_name, args, added, removed);
        let snapshot = file_diff::fallback_snapshot(tool_name, args);
        PreparedSuccess {
            kind,
            added,
            removed,
            snapshot: Some(PreparedSnapshot {
                old: snapshot.old,
                new: snapshot.new,
                existed_before: snapshot.meta.existed_before,
                existed_after: snapshot.meta.existed_after,
            }),
        }
    };
    PreparedOp {
        failed: false,
        running: false,
        success: Some(success),
    }
}

fn apply_prepared(acc: &mut FileAccumulator, op: &PreparedOp) {
    if op.running {
        acc.running = true;
        return;
    }
    let Some(success) = &op.success else {
        return;
    };
    if let Some(snapshot) = &success.snapshot {
        if !acc.has_success {
            acc.first_old = snapshot.old.clone();
            acc.first_existed = snapshot.existed_before;
        }
        acc.last_new = snapshot.new.clone();
        acc.last_existed_after = snapshot.existed_after;
    } else {
        acc.all_snapshots = false;
    }
    acc.has_success = true;
    acc.summed_added += success.added;
    acc.summed_removed += success.removed;
    if acc.first_kind.is_none() {
        acc.first_kind = Some(success.kind);
    }
    acc.last_kind = Some(success.kind);
}

fn accumulator_for<'a>(
    accumulators: &'a mut Vec<FileAccumulator>,
    path: &str,
) -> &'a mut FileAccumulator {
    if let Some(index) = accumulators.iter().position(|file| file.path == path) {
        return &mut accumulators[index];
    }
    accumulators.push(FileAccumulator {
        path: path.to_string(),
        first_old: String::new(),
        first_existed: false,
        last_new: String::new(),
        last_existed_after: true,
        first_kind: None,
        last_kind: None,
        all_snapshots: true,
        summed_added: 0,
        summed_removed: 0,
        running: false,
        has_success: false,
    });
    accumulators.last_mut().expect("just pushed")
}

pub(super) fn collect_changes(
    session: Option<&Session>,
    paths: &onez_core::AppPaths,
    session_id: Option<&str>,
    live: bool,
) -> (Vec<ChangedFile>, Vec<ChangedTurn>) {
    let Some(session) = session else {
        return (Vec::new(), Vec::new());
    };
    let workspace = PathBuf::from(&session.workspace);
    let context = ArtifactContext::collect(session, &workspace);
    let mut overall: Vec<FileAccumulator> = Vec::new();
    let mut turns: Vec<TurnAccumulator> = Vec::new();
    let mut current_turn = 0usize;
    for (index, message) in session.messages.iter().enumerate() {
        if let AgentMessage::User(user) = message {
            current_turn += 1;
            turns.push(TurnAccumulator {
                index: current_turn,
                prompt: session::user_message_display_text(user),
                files: Vec::new(),
            });
            continue;
        }
        let AgentMessage::Assistant(assistant) = message else {
            continue;
        };
        for block in &assistant.content {
            let Content::ToolCall(call) = block else {
                continue;
            };
            if !matches!(call.name.as_str(), "write" | "edit") {
                continue;
            }
            let Some(path) = call.arguments.get("path").and_then(|value| value.as_str()) else {
                continue;
            };
            let result = find_tool_result(&session.messages, index + 1, &call.id);
            let prepared = prepare_op(
                &call.name,
                &call.arguments,
                result,
                paths,
                session_id,
                &call.id,
                live,
            );
            if prepared.failed {
                continue;
            }
            apply_prepared(accumulator_for(&mut overall, path), &prepared);
            if turns.last().is_none_or(|turn| turn.index != current_turn) {
                turns.push(TurnAccumulator {
                    index: current_turn,
                    prompt: String::new(),
                    files: Vec::new(),
                });
            }
            let turn = turns.last_mut().expect("turn accumulator exists");
            apply_prepared(accumulator_for(&mut turn.files, path), &prepared);
        }
    }
    let mut overall: Vec<ChangedFile> = overall.into_iter().map(finalize_changed_file).collect();
    // Files created and removed again within the session leave no net change.
    overall.retain(|file| !(!file.existed_before && !file.existed_after));
    classify_artifacts(&mut overall, &workspace, &context);
    let kept: HashSet<String> = overall.iter().map(|file| file.path.clone()).collect();
    let flags: HashMap<String, bool> = overall
        .iter()
        .map(|file| (file.path.clone(), file.artifact))
        .collect();
    let turns = turns
        .into_iter()
        .map(|turn| ChangedTurn {
            index: turn.index,
            prompt: turn.prompt,
            files: turn
                .files
                .into_iter()
                .map(finalize_changed_file)
                .filter(|file| kept.contains(&file.path))
                .map(|mut file| {
                    if let Some(artifact) = flags.get(&file.path) {
                        file.artifact = *artifact;
                    }
                    file
                })
                .collect(),
        })
        .filter(|turn: &ChangedTurn| !turn.files.is_empty())
        .collect();
    (overall, turns)
}

/// Longest file list read back from a workspace snapshot for the Changes panel.
const SNAPSHOT_CHANGES_MAX_FILES: usize = 200;
/// Largest file whose content is loaded for an inline diff of a snapshot change.
const SNAPSHOT_CHANGES_MAX_BYTES: usize = 1024 * 1024;

/// Changes of a session whose files are edited through the shell: everything that differs
/// between the run's workspace snapshot and the files on disk, attributed to the latest turn.
pub(super) fn collect_snapshot_changes(
    session: &Session,
    paths: &onez_core::AppPaths,
    fallback_workspace: &Path,
    commit: &str,
) -> (Vec<ChangedFile>, Vec<ChangedTurn>) {
    let workspace = if session.workspace.is_empty() {
        fallback_workspace.to_path_buf()
    } else {
        PathBuf::from(&session.workspace)
    };
    let Ok(changed) = onez_core::checkpoint::changes(paths, &workspace, commit) else {
        return (Vec::new(), Vec::new());
    };
    let mut files: Vec<ChangedFile> = changed
        .into_iter()
        .take(SNAPSHOT_CHANGES_MAX_FILES)
        .map(|entry| snapshot_changed_file(paths, &workspace, commit, entry))
        .collect();
    classify_snapshot_artifacts(&mut files, &workspace);
    let mut turn_index = 0usize;
    let mut prompt = String::new();
    for message in &session.messages {
        if let AgentMessage::User(user) = message {
            turn_index += 1;
            prompt = session::user_message_display_text(user);
        }
    }
    let turns = if files.is_empty() || turn_index == 0 {
        Vec::new()
    } else {
        vec![ChangedTurn {
            index: turn_index,
            prompt,
            files: files.clone(),
        }]
    };
    (files, turns)
}

fn snapshot_changed_file(
    paths: &onez_core::AppPaths,
    workspace: &Path,
    commit: &str,
    entry: CheckpointFile,
) -> ChangedFile {
    let existed_before = entry.change != CheckpointChange::Added;
    let existed_after = entry.change != CheckpointChange::Deleted;
    let kind = match entry.change {
        CheckpointChange::Added => FileChangeKind::Added,
        CheckpointChange::Modified => FileChangeKind::Modified,
        CheckpointChange::Deleted => FileChangeKind::Deleted,
    };
    let old = if existed_before {
        onez_core::checkpoint::file_at(paths, workspace, commit, &entry.path)
            .and_then(snapshot_text)
    } else {
        Some(String::new())
    };
    let new = if existed_after {
        fs::read(workspace.join(&entry.path))
            .ok()
            .and_then(snapshot_text)
    } else {
        Some(String::new())
    };
    // Binary and oversized files are listed without content: no inline diff, no per-file rollback.
    let (old, new, has_success) = match (old, new) {
        (Some(old), Some(new)) => (old, new, true),
        _ => (String::new(), String::new(), false),
    };
    let (added, removed) = file_diff::line_changes(&old, &new);
    ChangedFile {
        path: entry.path,
        added,
        removed,
        kind,
        running: false,
        has_success,
        old,
        new,
        existed_before,
        existed_after,
        artifact: false,
    }
}

/// Marks new files under the scratch directory or covered by the project's ignore rules. Shell
/// provenance is no signal here: every file of such a run is written through the shell.
fn classify_snapshot_artifacts(files: &mut [ChangedFile], workspace: &Path) {
    let ignored = git_ignored_paths(workspace, files);
    for file in files.iter_mut() {
        if file.existed_before {
            continue;
        }
        let rel = normalize_rel(&file.path, workspace);
        file.artifact = rel == ".1z/tmp"
            || rel.starts_with(".1z/tmp/")
            || rel.contains("/.1z/tmp/")
            || ignored.contains(&rel);
    }
}

fn snapshot_text(bytes: Vec<u8>) -> Option<String> {
    if bytes.len() > SNAPSHOT_CHANGES_MAX_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn finalize_changed_file(acc: FileAccumulator) -> ChangedFile {
    let (added, removed, kind) = if acc.has_success && acc.all_snapshots {
        let (added, removed) = file_diff::line_changes(&acc.first_old, &acc.last_new);
        let kind = if !acc.first_existed && acc.last_existed_after {
            FileChangeKind::Added
        } else if acc.first_existed && (!acc.last_existed_after || acc.last_new.is_empty()) {
            FileChangeKind::Deleted
        } else {
            FileChangeKind::Modified
        };
        (added, removed, kind)
    } else {
        let first = acc.first_kind.unwrap_or(FileChangeKind::Modified);
        let last = acc.last_kind.unwrap_or(first);
        let kind = if first == FileChangeKind::Added && last != FileChangeKind::Deleted {
            FileChangeKind::Added
        } else if last == FileChangeKind::Deleted {
            FileChangeKind::Deleted
        } else {
            FileChangeKind::Modified
        };
        (acc.summed_added, acc.summed_removed, kind)
    };
    ChangedFile {
        path: acc.path,
        added,
        removed,
        kind,
        running: acc.running,
        has_success: acc.has_success,
        old: acc.first_old,
        new: acc.last_new,
        existed_before: acc.first_existed,
        existed_after: acc.last_existed_after,
        artifact: false,
    }
}

/// Signals taken from the session transcript for telling run artifacts from real edits.
struct ArtifactContext {
    prompt_text: String,
    shell_text: String,
    read_paths: Vec<String>,
}

impl ArtifactContext {
    fn collect(session: &Session, workspace: &Path) -> Self {
        let mut prompt_text = String::new();
        let mut shell_text = String::new();
        let mut read_paths = Vec::new();
        for message in &session.messages {
            match message {
                AgentMessage::User(user) => {
                    prompt_text.push_str(&session::user_message_display_text(user).to_lowercase());
                    prompt_text.push('\n');
                }
                AgentMessage::Assistant(assistant) => {
                    for block in &assistant.content {
                        let Content::ToolCall(call) = block else {
                            continue;
                        };
                        if is_shell_tool(&call.name) {
                            shell_text.push_str(
                                &call.arguments.to_string().to_lowercase().replace('\\', "/"),
                            );
                            shell_text.push('\n');
                        } else if call.name == "read" {
                            if let Some(path) =
                                call.arguments.get("path").and_then(|value| value.as_str())
                            {
                                read_paths.push(normalize_rel(path, workspace));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        ArtifactContext {
            prompt_text,
            shell_text,
            read_paths,
        }
    }

    fn mentions_prompt(&self, rel: &str, name: &str, stem: &str) -> bool {
        self.prompt_text.contains(rel)
            || self.prompt_text.contains(name)
            || (stem.chars().count() >= 4 && self.prompt_text.contains(stem))
    }

    /// Whether a shell or read tool call referenced this file during the run.
    fn tool_consumed(&self, rel: &str, name: &str, _stem: &str) -> bool {
        if self.shell_text.contains(rel) || self.shell_text.contains(name) {
            return true;
        }
        self.read_paths
            .iter()
            .any(|path| path == rel || path == name || path.ends_with(&format!("/{rel}")))
    }
}

fn is_shell_tool(name: &str) -> bool {
    matches!(
        name,
        "bash" | "fastsh" | "powershell" | "shell" | "cmd" | "exec"
    )
}

/// Marks newly created files that look like the agent's own scratch/verification output.
///
/// Instead of guessing from directories or extensions, this uses provenance that the session
/// already records: project `.gitignore` rules (whatever they cover), the `.1z/tmp` scratch
/// convention, whether the file was mentioned by the user or referenced by another changed
/// file, and whether a shell/read tool consumed it during the run. Files that already existed
/// before the session are never treated as artifacts.
fn classify_artifacts(files: &mut [ChangedFile], workspace: &Path, context: &ArtifactContext) {
    let ignored = git_ignored_paths(workspace, files);
    let count = files.len();
    let mut artifacts = vec![false; count];
    for index in 0..count {
        let file = &files[index];
        if file.existed_before || file.kind != FileChangeKind::Added {
            continue;
        }
        let rel = normalize_rel(&file.path, workspace);
        let name = file_basename(&file.path).to_lowercase();
        let stem = file_stem(&name).to_string();
        let scratch_dir =
            rel == ".1z/tmp" || rel.starts_with(".1z/tmp/") || rel.contains("/.1z/tmp/");
        if scratch_dir || ignored.contains(&rel) {
            artifacts[index] = true;
            continue;
        }
        if context.mentions_prompt(&rel, &name, &stem) {
            continue;
        }
        let referenced = files.iter().enumerate().any(|(other, candidate)| {
            other != index && references_file(&candidate.new, &rel, &name, &stem)
        });
        if referenced {
            continue;
        }
        artifacts[index] = context.tool_consumed(&rel, &name, &stem);
    }
    for (file, artifact) in files.iter_mut().zip(artifacts) {
        file.artifact = artifact;
    }
}

fn references_file(content: &str, rel: &str, name: &str, stem: &str) -> bool {
    if content.is_empty() {
        return false;
    }
    let text = content.to_lowercase();
    if text.contains(rel) || text.contains(name) {
        return true;
    }
    if stem.chars().count() >= 4 {
        let module = rel
            .strip_suffix(".py")
            .map(|path| path.replace('/', "."))
            .unwrap_or_default();
        let patterns = [
            format!("import {stem}"),
            format!("from {stem}"),
            format!("use {stem}"),
            format!("mod {stem}"),
            format!("\"{stem}\""),
            format!("'{stem}'"),
            format!("/{stem}\""),
            format!("/{stem}'"),
        ];
        if patterns.iter().any(|pattern| text.contains(pattern)) {
            return true;
        }
        if !module.is_empty()
            && (text.contains(&format!("import {module}"))
                || text.contains(&format!("from {module}")))
        {
            return true;
        }
    }
    false
}

fn git_ignored_paths(workspace: &Path, files: &[ChangedFile]) -> HashSet<String> {
    let mut ignored = HashSet::new();
    if !workspace.join(".git").exists() {
        return ignored;
    }
    let mut candidates = Vec::new();
    for file in files {
        if file.existed_before {
            continue;
        }
        let rel = workspace_relative(&file.path, workspace).replace('\\', "/");
        let rel = rel.trim_start_matches("./").to_string();
        if rel.is_empty()
            || rel.starts_with("../")
            || rel.starts_with('/')
            || Path::new(&rel).is_absolute()
        {
            continue;
        }
        candidates.push(rel);
    }
    if candidates.is_empty() {
        return ignored;
    }
    let mut command = Command::new("git");
    command
        .current_dir(workspace)
        .args(["check-ignore", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return ignored;
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        for path in &candidates {
            let _ = writeln!(stdin, "{path}");
        }
    }
    if let Ok(output) = child.wait_with_output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let path = line.trim().replace('\\', "/").to_lowercase();
            if !path.is_empty() {
                ignored.insert(path);
            }
        }
    }
    ignored
}

fn normalize_rel(path: &str, workspace: &Path) -> String {
    workspace_relative(path, workspace)
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_lowercase()
}

fn file_stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

fn fallback_counts(
    tool_name: &str,
    args: &serde_json::Value,
    result: Option<&ToolResultMessage>,
) -> (usize, usize) {
    if let Some((added, removed)) = details_line_changes(result) {
        return (added, removed);
    }
    if tool_name == "write" {
        return (file_diff::parse_write_content(args).lines().count(), 0);
    }
    file_diff::parse_edit_pairs(args)
        .iter()
        .fold((0, 0), |(added, removed), pair| {
            let (pair_added, pair_removed) = file_diff::line_changes(&pair.old, &pair.new);
            (added + pair_added, removed + pair_removed)
        })
}

fn details_line_changes(result: Option<&ToolResultMessage>) -> Option<(usize, usize)> {
    let changes = result?.details.as_ref()?.get("line_changes")?;
    let added = changes.get("added")?.as_u64()? as usize;
    let removed = changes.get("removed")?.as_u64()? as usize;
    Some((added, removed))
}

fn fallback_kind(
    tool_name: &str,
    args: &serde_json::Value,
    added: usize,
    removed: usize,
) -> FileChangeKind {
    if tool_name == "write" {
        if file_diff::parse_write_content(args).is_empty() && removed > 0 {
            FileChangeKind::Deleted
        } else if removed == 0 && added > 0 {
            FileChangeKind::Added
        } else {
            FileChangeKind::Modified
        }
    } else {
        FileChangeKind::Modified
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onez_core::{util, WorkMode};

    fn changed(path: &str, existed_before: bool, kind: FileChangeKind, new: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            added: 1,
            removed: 0,
            kind,
            running: false,
            has_success: true,
            old: String::new(),
            new: new.into(),
            existed_before,
            existed_after: true,
            artifact: false,
        }
    }

    #[test]
    fn snapshot_changes_compare_the_run_snapshot_with_the_workspace() {
        use onez_core::types::{UserContent, UserMessage};

        let root =
            std::env::temp_dir().join(format!("onez-desktop-snapshot-{}", util::new_id("t")));
        let workspace = root.join("project");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("src/keep.txt"), "one\ntwo\n").unwrap();
        fs::write(workspace.join("gone.txt"), "bye\n").unwrap();
        let paths = onez_core::AppPaths::at(root.join("home"));
        let mut session = Session::new(&workspace);
        session.mode = WorkMode::Ptc;
        session.messages = vec![AgentMessage::User(UserMessage::new(
            UserContent::Text(onez_core::prompt::wrap_user_query("整理文件", false)),
            1,
        ))];
        let checkpoint = onez_core::checkpoint::create(&paths, &workspace, &session.id).unwrap();
        fs::write(workspace.join("src/keep.txt"), "one\n2\nthree\n").unwrap();
        fs::remove_file(workspace.join("gone.txt")).unwrap();
        fs::write(workspace.join("new.txt"), "hello\n").unwrap();
        fs::write(workspace.join("blob.bin"), [0u8, 159, 146, 150]).unwrap();

        let (overall, turns) =
            collect_snapshot_changes(&session, &paths, &workspace, &checkpoint.commit);
        let find = |path: &str| {
            overall
                .iter()
                .find(|file| file.path == path)
                .unwrap_or_else(|| panic!("{path} missing from {:?}", paths_of(&overall)))
        };
        assert_eq!(overall.len(), 4, "{:?}", paths_of(&overall));

        let keep = find("src/keep.txt");
        assert_eq!(keep.kind, FileChangeKind::Modified);
        assert_eq!((keep.added, keep.removed), (2, 1));
        assert_eq!(keep.old, "one\ntwo\n");
        assert_eq!(keep.new, "one\n2\nthree\n");
        assert!(keep.existed_before && keep.existed_after && keep.has_success);

        let gone = find("gone.txt");
        assert_eq!(gone.kind, FileChangeKind::Deleted);
        assert_eq!((gone.added, gone.removed), (0, 1));
        assert!(gone.existed_before && !gone.existed_after && gone.has_success);

        let new = find("new.txt");
        assert_eq!(new.kind, FileChangeKind::Added);
        assert_eq!((new.added, new.removed), (1, 0));
        assert!(!new.existed_before && new.has_success && !new.artifact);

        let blob = find("blob.bin");
        assert_eq!(blob.kind, FileChangeKind::Added);
        assert!(!blob.has_success && blob.old.is_empty() && blob.new.is_empty());

        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].index, 1);
        assert_eq!(turns[0].prompt, "整理文件");
        assert_eq!(turns[0].files.len(), 4);

        let _ = fs::remove_dir_all(root);
    }

    fn paths_of(files: &[ChangedFile]) -> Vec<&str> {
        files.iter().map(|file| file.path.as_str()).collect()
    }

    #[test]
    fn artifacts_use_provenance_not_extensions_or_directories() {
        let workspace = PathBuf::from(r"D:\proj\game");
        let mut files = vec![
            // Scratch script in the project root, run via shell, never referenced: hidden.
            changed("tmp_probe.py", false, FileChangeKind::Added, "print(1)\n"),
            // New real module referenced by an edited file: kept.
            changed(
                "pkg/feature.py",
                false,
                FileChangeKind::Added,
                "def run(): pass\n",
            ),
            // New script the user explicitly asked for by name: kept even if executed.
            changed("tool/fix.py", false, FileChangeKind::Added, "print(2)\n"),
            // Scratch directory convention: hidden even when referenced.
            changed(
                ".1z/tmp/check.py",
                false,
                FileChangeKind::Added,
                "print(3)\n",
            ),
            // Pre-existing files are never artifacts.
            changed(
                "src/main.py",
                true,
                FileChangeKind::Modified,
                "import pkg.feature\n",
            ),
        ];
        let context = ArtifactContext {
            prompt_text: "please write tool/fix.py to clean data".into(),
            shell_text: "python tmp_probe.py && python tool/fix.py && python .1z/tmp/check.py"
                .into(),
            read_paths: Vec::new(),
        };
        classify_artifacts(&mut files, &workspace, &context);
        let hidden: Vec<&str> = files
            .iter()
            .filter(|file| file.artifact)
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(hidden, vec!["tmp_probe.py", ".1z/tmp/check.py"]);
    }

    #[test]
    fn net_zero_changes_are_dropped_from_collection() {
        let workspace = PathBuf::from(r"D:\proj\game");
        let mut files = vec![changed("scratch.py", false, FileChangeKind::Deleted, "")];
        files[0].existed_after = false;
        let kept: Vec<_> = files
            .into_iter()
            .filter(|file| !(!file.existed_before && !file.existed_after))
            .collect();
        assert!(kept.is_empty());
        let _ = workspace;
    }

    #[test]
    fn gitignore_marked_new_files_are_artifacts() {
        let workspace = PathBuf::from(r"D:\proj\game");
        let mut files = [changed("build/out.py", false, FileChangeKind::Added, "x")];
        let mut ignored = HashSet::new();
        ignored.insert("build/out.py".to_string());
        files[0].artifact = ignored.contains(&normalize_rel(&files[0].path, &workspace));
        assert!(files[0].artifact);
    }
}
