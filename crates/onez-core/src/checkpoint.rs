//! Workspace checkpoints: snapshots of the workspace taken before a run touches it, kept in a
//! shadow git repository so the user's own repository, index, branches and stashes are never
//! involved.
//!
//! Each workspace has one bare repository under `<1z home>/checkpoints/`. Every git call names
//! it with `--git-dir` and the workspace with `--work-tree`; the staging area is the shadow
//! repository's own index. A checkpoint is a parentless commit of the whole workspace, pinned by
//! `refs/1z/auto/<session-id>`.
//!
//! What a checkpoint covers: every file `git add -A` would pick up, so the workspace's
//! `.gitignore` files apply. `.1z/` (scratch files, project memory) and files larger than
//! [`MAX_FILE_BYTES`] are left out, and nested git repositories are recorded as a commit pointer
//! rather than by content. Files left out are neither restored nor deleted by a rollback.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::diff::sanitize_component;
use crate::paths::AppPaths;

/// Files above this size stay out of checkpoints.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// Checkpoint refs kept per workspace; older ones are deleted.
pub const KEEP_CHECKPOINTS: usize = 20;

const REF_PREFIX: &str = "refs/1z/auto/";
const PATHS_PER_COMMAND: usize = 64;

/// A snapshot of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// Commit id of the snapshot in the shadow repository.
    pub commit: String,
    /// Workspace-relative paths left out because they exceed [`MAX_FILE_BYTES`].
    pub skipped_large_files: Vec<String>,
}

/// How a file differs from the checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointChange {
    /// Created after the checkpoint; a rollback deletes it.
    Added,
    /// Changed after the checkpoint; a rollback restores its content.
    Modified,
    /// Deleted after the checkpoint; a rollback recreates it.
    Deleted,
}

/// One file that differs between the checkpoint and the current workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointFile {
    /// Workspace-relative path with forward slashes.
    pub path: String,
    pub change: CheckpointChange,
}

fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The shadow repository of `workspace`: `<1z home>/checkpoints/<name>-<path hash>.git`.
pub fn shadow_repo_dir(paths: &AppPaths, workspace: &Path) -> PathBuf {
    let mut normalized = workspace.to_string_lossy().replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    if cfg!(windows) {
        normalized = normalized.to_lowercase();
    }
    let name = workspace
        .file_name()
        .map(|name| sanitize_component(&name.to_string_lossy()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_string());
    paths
        .checkpoints_dir()
        .join(format!("{name}-{:016x}.git", fnv1a(&normalized)))
}

fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn git_command(repo: &Path, workspace: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(repo)
        .arg("--work-tree")
        .arg(workspace)
        .current_dir(workspace)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "1z")
        .env("GIT_AUTHOR_EMAIL", "1z@localhost")
        .env("GIT_COMMITTER_NAME", "1z")
        .env("GIT_COMMITTER_EMAIL", "1z@localhost")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn run_git(repo: &Path, workspace: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = git_command(repo, workspace)
        .args(args)
        .output()
        .map_err(|err| format!("无法运行 git：{err}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "git {} 失败：{}",
            args.first().copied().unwrap_or_default(),
            stderr.trim()
        ))
    }
}

fn run_git_text(repo: &Path, workspace: &Path, args: &[&str]) -> Result<String, String> {
    run_git(repo, workspace, args).map(|out| String::from_utf8_lossy(&out).trim().to_string())
}

fn run_git_with_paths(
    repo: &Path,
    workspace: &Path,
    args: &[&str],
    paths: &[String],
) -> Result<(), String> {
    for chunk in paths.chunks(PATHS_PER_COMMAND) {
        let mut full: Vec<&str> = args.to_vec();
        full.push("--");
        full.extend(chunk.iter().map(String::as_str));
        run_git(repo, workspace, &full)?;
    }
    Ok(())
}

/// Creates the shadow repository on first use. Content is stored byte for byte: line-ending
/// conversion and the workspace's attribute-driven filters are switched off inside the shadow
/// repository, so a restored file is identical to the one that was snapshotted.
fn ensure_repo(repo: &Path, workspace: &Path) -> Result<(), String> {
    if !workspace.is_dir() {
        return Err(format!("工作区不存在：{}", workspace.to_string_lossy()));
    }
    if repo.join("HEAD").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(repo).map_err(|err| format!("无法创建检查点目录：{err}"))?;
    let output = Command::new("git")
        .arg("init")
        .arg("--bare")
        .arg("-q")
        .arg(repo)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| format!("无法运行 git：{err}"))?;
    if !output.status.success() {
        return Err(format!(
            "git init 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    for (key, value) in [
        ("core.autocrlf", "false"),
        ("core.safecrlf", "false"),
        ("core.longpaths", "true"),
        ("core.quotepath", "false"),
        ("core.fsmonitor", "false"),
        ("gc.auto", "0"),
    ] {
        run_git(repo, workspace, &["config", key, value])?;
    }
    let info = repo.join("info");
    std::fs::create_dir_all(&info).map_err(|err| format!("无法创建检查点目录：{err}"))?;
    std::fs::write(
        info.join("attributes"),
        "* -text -filter -ident -working-tree-encoding\n",
    )
    .map_err(|err| format!("无法写入检查点配置：{err}"))?;
    Ok(())
}

/// Escapes a workspace-relative path for use as an anchored exclude pattern.
fn exclude_pattern(path: &str) -> String {
    let mut out = String::from("/");
    for ch in path.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(ch);
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .collect()
}

/// Brings the shadow index in line with the workspace and returns the large files left out.
fn stage_workspace(repo: &Path, workspace: &Path) -> Result<Vec<String>, String> {
    let exclude_file = repo.join("info").join("exclude");
    std::fs::write(&exclude_file, ".1z/\n").map_err(|err| format!("无法写入检查点配置：{err}"))?;
    let listed = run_git(
        repo,
        workspace,
        &["ls-files", "-z", "--cached", "--others", "--exclude-standard"],
    )?;
    let mut large: Vec<String> = split_nul(&listed)
        .into_iter()
        .filter(|path| {
            std::fs::symlink_metadata(workspace.join(path))
                .map(|meta| meta.is_file() && meta.len() > MAX_FILE_BYTES)
                .unwrap_or(false)
        })
        .collect();
    large.sort();
    large.dedup();
    if !large.is_empty() {
        let mut exclude = String::from(".1z/\n");
        for path in &large {
            exclude.push_str(&exclude_pattern(path));
            exclude.push('\n');
        }
        std::fs::write(&exclude_file, exclude)
            .map_err(|err| format!("无法写入检查点配置：{err}"))?;
        run_git_with_paths(
            repo,
            workspace,
            &["rm", "-r", "-q", "--cached", "--ignore-unmatch"],
            &large,
        )?;
    }
    run_git(repo, workspace, &["add", "-A"])?;
    Ok(large)
}

fn ref_name(session_id: &str) -> String {
    let id = sanitize_component(session_id);
    if id.is_empty() {
        format!("{REF_PREFIX}session")
    } else {
        format!("{REF_PREFIX}{id}")
    }
}

fn prune_refs(repo: &Path, workspace: &Path) {
    let Ok(listed) = run_git_text(
        repo,
        workspace,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)",
            REF_PREFIX,
        ],
    ) else {
        return;
    };
    let stale: Vec<&str> = listed
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .skip(KEEP_CHECKPOINTS)
        .collect();
    if stale.is_empty() {
        return;
    }
    for name in stale {
        let _ = run_git(repo, workspace, &["update-ref", "-d", name]);
    }
    let _ = run_git(repo, workspace, &["gc", "--quiet", "--prune=now"]);
}

/// Snapshots `workspace` and pins the snapshot for `session_id` (replacing that session's
/// previous checkpoint).
pub fn create(paths: &AppPaths, workspace: &Path, session_id: &str) -> Result<Checkpoint, String> {
    let repo = shadow_repo_dir(paths, workspace);
    ensure_repo(&repo, workspace)?;
    let skipped_large_files = stage_workspace(&repo, workspace)?;
    let tree = run_git_text(&repo, workspace, &["write-tree"])?;
    let message = format!("1z checkpoint {session_id}");
    let commit = run_git_text(&repo, workspace, &["commit-tree", &tree, "-m", &message])?;
    if commit.is_empty() {
        return Err("git commit-tree 没有返回提交".into());
    }
    run_git(&repo, workspace, &["update-ref", &ref_name(session_id), &commit])?;
    prune_refs(&repo, workspace);
    Ok(Checkpoint {
        commit,
        skipped_large_files,
    })
}

fn ensure_commit(repo: &Path, workspace: &Path, commit: &str) -> Result<(), String> {
    let valid = !commit.is_empty() && commit.chars().all(|ch| ch.is_ascii_hexdigit());
    if !valid || !repo.join("HEAD").is_file() {
        return Err("检查点不存在".into());
    }
    run_git(repo, workspace, &["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .map(|_| ())
        .map_err(|_| "检查点不存在".to_string())
}

/// Files that differ between checkpoint `commit` and the current workspace, sorted by path.
pub fn changes(
    paths: &AppPaths,
    workspace: &Path,
    commit: &str,
) -> Result<Vec<CheckpointFile>, String> {
    let repo = shadow_repo_dir(paths, workspace);
    ensure_commit(&repo, workspace, commit)?;
    stage_workspace(&repo, workspace)?;
    let raw = run_git(
        &repo,
        workspace,
        &["diff", "--cached", "--name-status", "-z", "--no-renames", commit],
    )?;
    let parts = split_nul(&raw);
    let mut files = Vec::new();
    for pair in parts.chunks(2) {
        let [status, path] = pair else { continue };
        let change = match status.chars().next() {
            Some('A') => CheckpointChange::Added,
            Some('D') => CheckpointChange::Deleted,
            _ => CheckpointChange::Modified,
        };
        files.push(CheckpointFile {
            path: path.clone(),
            change,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Restores the workspace to checkpoint `commit`: modified and deleted files get their snapshot
/// content back, files created since are deleted. Returns the files that were touched.
pub fn rollback(
    paths: &AppPaths,
    workspace: &Path,
    commit: &str,
) -> Result<Vec<CheckpointFile>, String> {
    let files = changes(paths, workspace, commit)?;
    let repo = shadow_repo_dir(paths, workspace);
    let restore: Vec<String> = files
        .iter()
        .filter(|file| file.change != CheckpointChange::Added)
        .map(|file| file.path.clone())
        .collect();
    run_git_with_paths(&repo, workspace, &["checkout", "-q", commit], &restore)?;
    for file in files.iter().filter(|file| file.change == CheckpointChange::Added) {
        let target = workspace.join(&file.path);
        match std::fs::remove_file(&target) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("无法删除 {}：{err}", file.path)),
        }
        let mut dir = target.parent();
        while let Some(parent) = dir {
            if parent == workspace || std::fs::remove_dir(parent).is_err() {
                break;
            }
            dir = parent.parent();
        }
    }
    Ok(files)
}

/// Content of `path` (workspace-relative) as stored in checkpoint `commit`; `None` when the
/// checkpoint has no such file.
pub fn file_at(paths: &AppPaths, workspace: &Path, commit: &str, path: &str) -> Option<Vec<u8>> {
    let repo = shadow_repo_dir(paths, workspace);
    ensure_commit(&repo, workspace, commit).ok()?;
    let spec = format!("{commit}:{}", path.replace('\\', "/"));
    run_git(&repo, workspace, &["cat-file", "blob", &spec]).ok()
}

/// Shell commands that show what changed since checkpoint `commit`: `(changed files, full
/// diff)`. Each stages the workspace into the shadow index first so new files are included; the
/// `;` separator works in bash and PowerShell alike.
pub fn review_commands(paths: &AppPaths, workspace: &Path, commit: &str) -> (String, String) {
    let repo = shadow_repo_dir(paths, workspace);
    let git = format!(
        "git --git-dir=\"{}\" --work-tree=\"{}\"",
        shell_path(&repo),
        shell_path(workspace)
    );
    (
        format!("{git} add -A ; {git} diff --cached --stat {commit}"),
        format!("{git} add -A ; {git} diff --cached {commit}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    fn setup() -> (PathBuf, AppPaths, PathBuf) {
        let root = std::env::temp_dir().join(format!("1z-checkpoint-{}", crate::util::new_id("t")));
        let paths = AppPaths::at(root.join("home"));
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        (root, paths, workspace)
    }

    fn change_of(files: &[CheckpointFile], path: &str) -> Option<CheckpointChange> {
        files.iter().find(|file| file.path == path).map(|file| file.change)
    }

    #[test]
    fn shadow_repo_is_stable_per_workspace_and_distinct_across_workspaces() {
        let paths = AppPaths::at(std::env::temp_dir().join("1z-home"));
        let a = shadow_repo_dir(&paths, Path::new("/work/app"));
        assert_eq!(a, shadow_repo_dir(&paths, Path::new("/work/app/")));
        assert_ne!(a, shadow_repo_dir(&paths, Path::new("/other/app")));
        assert!(a.starts_with(paths.checkpoints_dir()));
        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("app-") && name.ends_with(".git"));
    }

    #[test]
    fn exclude_patterns_are_anchored_and_escape_glob_characters() {
        assert_eq!(exclude_pattern("data/big.bin"), "/data/big.bin");
        assert_eq!(exclude_pattern("a[1]*?.bin"), "/a\\[1\\]\\*\\?.bin");
        assert_eq!(exclude_pattern("trailing "), "/trailing\\ ");
    }

    #[test]
    fn rollback_restores_modified_and_deleted_files_and_removes_new_ones() {
        if !git_available() {
            return;
        }
        let (root, paths, workspace) = setup();
        std::fs::write(workspace.join("keep.txt"), "keep\r\nline\r\n").unwrap();
        std::fs::write(workspace.join("src").join("edit.rs"), "fn old() {}\n").unwrap();
        std::fs::write(workspace.join("gone.txt"), "to be deleted\n").unwrap();
        std::fs::write(workspace.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::create_dir_all(workspace.join("ignored")).unwrap();
        std::fs::write(workspace.join("ignored").join("cache.bin"), "cache v1").unwrap();
        std::fs::create_dir_all(workspace.join(".1z").join("tmp")).unwrap();
        std::fs::write(workspace.join(".1z").join("tmp").join("log.md"), "log v1").unwrap();

        let checkpoint = create(&paths, &workspace, "s-test-0001").unwrap();
        assert_eq!(checkpoint.commit.len(), 40);
        assert!(checkpoint.skipped_large_files.is_empty());
        assert!(changes(&paths, &workspace, &checkpoint.commit).unwrap().is_empty());
        assert!(!workspace.join(".git").exists());

        std::fs::write(workspace.join("src").join("edit.rs"), "fn new() {}\n").unwrap();
        std::fs::remove_file(workspace.join("gone.txt")).unwrap();
        std::fs::create_dir_all(workspace.join("src").join("fresh")).unwrap();
        std::fs::write(workspace.join("src").join("fresh").join("made.rs"), "new file\n").unwrap();
        std::fs::write(workspace.join("ignored").join("cache.bin"), "cache v2").unwrap();
        std::fs::write(workspace.join(".1z").join("tmp").join("log.md"), "log v2").unwrap();

        let changed = changes(&paths, &workspace, &checkpoint.commit).unwrap();
        assert_eq!(changed.len(), 3);
        assert_eq!(change_of(&changed, "src/edit.rs"), Some(CheckpointChange::Modified));
        assert_eq!(change_of(&changed, "gone.txt"), Some(CheckpointChange::Deleted));
        assert_eq!(change_of(&changed, "src/fresh/made.rs"), Some(CheckpointChange::Added));
        assert_eq!(
            file_at(&paths, &workspace, &checkpoint.commit, "src/edit.rs").as_deref(),
            Some("fn old() {}\n".as_bytes())
        );
        assert_eq!(file_at(&paths, &workspace, &checkpoint.commit, "src/fresh/made.rs"), None);

        let rolled = rollback(&paths, &workspace, &checkpoint.commit).unwrap();
        assert_eq!(rolled, changed);
        assert_eq!(
            std::fs::read_to_string(workspace.join("src").join("edit.rs")).unwrap(),
            "fn old() {}\n"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("gone.txt")).unwrap(),
            "to be deleted\n"
        );
        assert_eq!(
            std::fs::read(workspace.join("keep.txt")).unwrap(),
            b"keep\r\nline\r\n"
        );
        assert!(!workspace.join("src").join("fresh").exists());
        assert_eq!(
            std::fs::read_to_string(workspace.join("ignored").join("cache.bin")).unwrap(),
            "cache v2"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join(".1z").join("tmp").join("log.md")).unwrap(),
            "log v2"
        );
        assert!(changes(&paths, &workspace, &checkpoint.commit).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn checkpoint_leaves_the_users_repository_untouched() {
        if !git_available() {
            return;
        }
        let (root, paths, workspace) = setup();
        std::fs::write(workspace.join("a.txt"), "one\n").unwrap();
        let user_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&workspace)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@localhost")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@localhost")
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        user_git(&["init", "-q"]);
        user_git(&["add", "a.txt"]);
        user_git(&["commit", "-q", "-m", "init"]);
        std::fs::write(workspace.join("a.txt"), "two\n").unwrap();
        std::fs::write(workspace.join("staged.txt"), "staged\n").unwrap();
        user_git(&["add", "staged.txt"]);
        let status_before = user_git(&["status", "--porcelain=v1"]);
        let head_before = user_git(&["rev-parse", "HEAD"]);

        let checkpoint = create(&paths, &workspace, "s-test-0002").unwrap();
        std::fs::write(workspace.join("a.txt"), "three\n").unwrap();
        std::fs::write(workspace.join("b.txt"), "b\n").unwrap();
        let changed = changes(&paths, &workspace, &checkpoint.commit).unwrap();
        assert_eq!(change_of(&changed, "a.txt"), Some(CheckpointChange::Modified));
        assert_eq!(change_of(&changed, "b.txt"), Some(CheckpointChange::Added));
        rollback(&paths, &workspace, &checkpoint.commit).unwrap();

        assert_eq!(std::fs::read_to_string(workspace.join("a.txt")).unwrap(), "two\n");
        assert!(!workspace.join("b.txt").exists());
        assert_eq!(user_git(&["status", "--porcelain=v1"]), status_before);
        assert_eq!(user_git(&["rev-parse", "HEAD"]), head_before);
        assert_eq!(user_git(&["stash", "list"]), "");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unknown_checkpoints_are_rejected() {
        if !git_available() {
            return;
        }
        let (root, paths, workspace) = setup();
        assert!(changes(&paths, &workspace, "abc123").is_err());
        std::fs::write(workspace.join("a.txt"), "one\n").unwrap();
        create(&paths, &workspace, "s-test-0003").unwrap();
        assert!(changes(&paths, &workspace, &"0".repeat(40)).is_err());
        assert!(rollback(&paths, &workspace, "not-a-commit").is_err());
        let (stat, diff) = review_commands(&paths, &workspace, "abc123");
        assert!(stat.contains("add -A ; git --git-dir=") && stat.ends_with("diff --cached --stat abc123"));
        assert!(diff.ends_with("diff --cached abc123"));
        assert!(!stat.contains('\\'));
        let _ = std::fs::remove_dir_all(root);
    }
}
