//! Launch the configured editor, diff tool or system file handler.

use onez_core::diff as file_diff;
use std::path::Path;
use std::process::Command;

pub(super) fn launch_diff(
    template: &str,
    old_path: &Path,
    new_path: &Path,
    diff_path: &Path,
) -> Result<(), String> {
    let old = old_path.to_string_lossy();
    let new = new_path.to_string_lossy();
    let diff = diff_path.to_string_lossy();
    let template = template.trim();
    if template.is_empty() {
        return open_with_system(&diff);
    }
    let (program, mut args) = file_diff::build_launch_command(template, &old, &new, &diff)
        .ok_or_else(|| "Diff 打开程序为空".to_string())?;
    strip_winc_wait_flag(&program, &mut args);
    let mut command = Command::new(&program);
    command.args(&args);
    spawn_detached(&mut command).map_err(|err| format!("{program}: {err}"))
}

/// `winc --wait` is a one-off invocation that opens its own instance. 1z launches diffs detached
/// and wants Winc's single-instance channel to forward the diff tab to an already running Winc,
/// so drop the wait flag from Winc diff commands.
fn strip_winc_wait_flag(program: &str, args: &mut Vec<String>) {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let is_winc = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("winc"));
    if is_winc && args.iter().any(|arg| arg == "-d" || arg == "--diff") {
        args.retain(|arg| arg != "-w" && arg != "--wait");
    }
}

/// Builds the `(program, args)` invocation to open a file or directory with the configured
/// external editor. Supports `{path}`, `{file}` and `{dir}` placeholders; when none are present,
/// appends the target path after any configured flags.
pub(crate) fn build_editor_command(template: &str, path: &Path) -> Option<(String, Vec<String>)> {
    let target = path.to_string_lossy().to_string();
    let tokens = file_diff::split_command_line(template.trim());
    let program = tokens.first()?;
    let has_placeholder = tokens.iter().any(|token| {
        token.contains("{path}") || token.contains("{file}") || token.contains("{dir}")
    });
    let substitute = |token: &str| {
        token
            .replace("{path}", &target)
            .replace("{file}", &target)
            .replace("{dir}", &target)
    };
    if has_placeholder {
        let program = substitute(program);
        let args = tokens[1..].iter().map(|token| substitute(token)).collect();
        Some((program, args))
    } else {
        let mut args: Vec<String> = tokens[1..].to_vec();
        args.push(target);
        Some((program.clone(), args))
    }
}

/// Opens a file or workspace directory with the configured external editor. An empty template
/// falls back to the system default handler.
pub(crate) fn open_path_with_editor(template: &str, path: &Path) -> Result<(), String> {
    let Some((program, args)) = build_editor_command(template, path) else {
        return open_with_system(&path.to_string_lossy());
    };
    let mut command = Command::new(&program);
    command.args(&args);
    spawn_detached(&mut command).map_err(|err| format!("{program}: {err}"))
}

pub(crate) fn open_with_system(path: &str) -> Result<(), String> {
    let mut command = if cfg!(target_os = "windows") {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", "", path]);
        command
    } else if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(path);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    };
    spawn_detached(&mut command).map_err(|err| err.to_string())
}

fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn winc_diff_drops_wait_flag_to_reuse_running_instance() {
        let mut short = args(&["-w", "-d", "old.txt", "new.txt"]);
        strip_winc_wait_flag(r"C:\Tools\winc.exe", &mut short);
        assert_eq!(short, vec!["-d", "old.txt", "new.txt"]);

        let mut long = args(&["--wait", "--diff", "old.txt", "new.txt"]);
        strip_winc_wait_flag("winc.exe", &mut long);
        assert_eq!(long, vec!["--diff", "old.txt", "new.txt"]);

        // Non-diff invocations and other programs keep their arguments untouched.
        let mut file = args(&["-w", "notes.txt"]);
        strip_winc_wait_flag("winc.exe", &mut file);
        assert_eq!(file, vec!["-w", "notes.txt"]);
        let mut other = args(&["-w", "-d", "a", "b"]);
        strip_winc_wait_flag("other.exe", &mut other);
        assert_eq!(other, vec!["-w", "-d", "a", "b"]);
    }

    #[test]
    fn editor_command_opens_files_and_directories_with_same_editor() {
        let dir = Path::new(r"E:\aigc\1z");
        let file = Path::new(r"E:\aigc\1z\Cargo.toml");

        assert_eq!(
            build_editor_command(r"E:\aigc\Winc\target\release\winc.exe", dir),
            Some((
                r"E:\aigc\Winc\target\release\winc.exe".into(),
                vec![r"E:\aigc\1z".into()],
            ))
        );
        assert_eq!(
            build_editor_command(r"E:\aigc\Winc\target\release\winc.exe", file),
            Some((
                r"E:\aigc\Winc\target\release\winc.exe".into(),
                vec![r"E:\aigc\1z\Cargo.toml".into()],
            ))
        );
        assert_eq!(
            build_editor_command("code --reuse-window {dir}", dir),
            Some(("code".into(), vec!["--reuse-window".into(), r"E:\aigc\1z".into()]))
        );
        assert_eq!(
            build_editor_command("code -r", file),
            Some(("code".into(), vec!["-r".into(), r"E:\aigc\1z\Cargo.toml".into()]))
        );
        assert_eq!(build_editor_command("   ", file), None);
    }
}
