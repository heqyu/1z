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
    build_editor_command_at(template, path, None)
}

/// A line (and optional column, or end line of a selection) inside a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EditorLocation {
    pub line: u32,
    pub column: Option<u32>,
    /// Last line of a selection (`path:10-20`); only set for a range.
    pub end_line: Option<u32>,
}

impl EditorLocation {
    /// `line`, `line:column` or `start-end`, the part Winc and VS Code editors append to a path.
    pub(crate) fn suffix(&self) -> String {
        if let Some(end_line) = self.end_line.filter(|end| *end > self.line) {
            return format!("{}-{end_line}", self.line);
        }
        match self.column {
            Some(column) => format!("{}:{column}", self.line),
            None => self.line.to_string(),
        }
    }

    /// `path:line[:column]` / `path:start-end`: what Winc takes as its positional argument.
    pub(crate) fn goto_target(&self, path: &Path) -> String {
        format!("{}:{}", path.to_string_lossy(), self.suffix())
    }
}

/// Placeholders that address a position inside the file rather than just its path.
const LOCATION_PLACEHOLDERS: [&str; 4] = ["{line}", "{column}", "{end_line}", "{goto}"];

/// Like [`build_editor_command`], but points the editor at `location` when one is given.
///
/// Location-aware templates may use `{line}`, `{column}`, `{end_line}` and `{goto}`
/// (`path:line[:column]` / `path:start-end`), which work for any editor. Templates without them
/// have their path argument rewritten according to the editor's command-line dialect: Winc and
/// friends take `path:line[:column]` directly, VS Code-style editors need `-g` before it, vim
/// and emacs take `+line` before the path, and an unrecognised program gets the plain path.
pub(crate) fn build_editor_command_at(
    template: &str,
    path: &Path,
    location: Option<EditorLocation>,
) -> Option<(String, Vec<String>)> {
    let tokens = file_diff::split_command_line(template.trim());
    tokens.first()?;
    let target = path.to_string_lossy().to_string();
    let goto = location.map(|location| location.goto_target(path));
    let has_placeholder = tokens.iter().any(|token| {
        ["{path}", "{file}", "{dir}"]
            .iter()
            .chain(LOCATION_PLACEHOLDERS.iter())
            .any(|placeholder| token.contains(placeholder))
    });
    let has_location_placeholder = tokens
        .iter()
        .any(|token| LOCATION_PLACEHOLDERS.iter().any(|p| token.contains(p)));
    let substitute =
        |token: &str| substitute_editor_token(token, &target, location, goto.as_deref());
    let (program, mut args): (String, Vec<String>) = if has_placeholder {
        (
            substitute(&tokens[0]),
            tokens[1..]
                .iter()
                .map(|token| substitute(token))
                .filter(|token| !token.is_empty())
                .collect(),
        )
    } else {
        let mut args = tokens[1..].to_vec();
        args.push(target.clone());
        (tokens[0].clone(), args)
    };

    if let Some(goto) = goto.filter(|_| !has_location_placeholder) {
        let target_arg = args.iter().rposition(|arg| *arg == target);
        match editor_dialect(&program) {
            EditorDialect::GotoFlag => {
                // `code -g file:line` — the editor only parses the position after `--goto`.
                let already = args.iter().any(|arg| arg == "-g" || arg == "--goto");
                match target_arg {
                    Some(index) if already => args[index] = goto,
                    Some(index) => {
                        args[index] = "-g".into();
                        args.insert(index + 1, goto);
                    }
                    None => {
                        if !already {
                            args.push("-g".into());
                        }
                        args.push(goto);
                    }
                }
            }
            EditorDialect::GotoArgument => {
                // Winc, Sublime, Zed: `file:line[:column]` / `file:start-end` right in the path.
                match target_arg {
                    Some(index) => args[index] = goto,
                    None => args.push(goto),
                }
            }
            EditorDialect::PlusLine => {
                // vim, emacs: `+line file`.
                let line = format!("+{}", location.expect("goto implies a location").line);
                match target_arg {
                    Some(index) => args.insert(index, line),
                    None => {
                        args.push(line);
                        args.push(target.clone());
                    }
                }
            }
            // An editor we do not know: open the file without a position rather than risk
            // handing it a path it cannot find. `{line}` / `{goto}` templates still get one.
            EditorDialect::PathOnly => {}
        }
    }
    Some((program, args))
}

/// How an editor takes a line position on its command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorDialect {
    /// VS Code and its forks: `-g file:line`.
    GotoFlag,
    /// Winc, Sublime, Zed: `file:line[:column]` / `file:start-end`.
    GotoArgument,
    /// vim, emacs: `+line file`.
    PlusLine,
    /// Anything else: no position on the command line.
    PathOnly,
}

fn editor_dialect(program: &str) -> EditorDialect {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name)
        .to_ascii_lowercase();
    match stem.as_str() {
        "code" | "code-insiders" | "codium" | "vscodium" | "cursor" | "windsurf" | "trae" => {
            EditorDialect::GotoFlag
        }
        "winc" | "subl" | "sublime_text" | "zed" | "hx" | "helix" => EditorDialect::GotoArgument,
        "vim" | "nvim" | "nvim-qt" | "gvim" | "emacs" | "emacsclient" => EditorDialect::PlusLine,
        _ => EditorDialect::PathOnly,
    }
}

fn substitute_editor_token(
    token: &str,
    target: &str,
    location: Option<EditorLocation>,
    goto: Option<&str>,
) -> String {
    let number = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
    let substituted = token
        .replace("{path}", target)
        .replace("{file}", target)
        .replace("{dir}", target)
        .replace("{goto}", goto.unwrap_or(target))
        .replace("{line}", &number(location.map(|l| l.line)))
        .replace("{column}", &number(location.and_then(|l| l.column)))
        .replace("{end_line}", &number(location.and_then(|l| l.end_line)));
    if location.is_some() {
        return substituted;
    }
    // Without a location the placeholders vanish, which can leave a dangling separator:
    // `path:` from `{path}:{line}`.
    let had_placeholder = LOCATION_PLACEHOLDERS
        .iter()
        .any(|placeholder| token.contains(placeholder));
    if had_placeholder {
        substituted.trim_matches(':').to_string()
    } else {
        substituted
    }
}

/// Opens a file at a line (and optional column or range) with the configured external editor.
pub(crate) fn open_path_at(
    template: &str,
    path: &Path,
    location: EditorLocation,
) -> Result<(), String> {
    let Some((program, args)) = build_editor_command_at(template, path, Some(location)) else {
        // No editor configured: hand the file to the system default program. The line cannot be
        // expressed that way, so the file opens at the top.
        return open_with_system(&path.to_string_lossy());
    };
    let mut command = Command::new(&program);
    command.args(&args);
    spawn_detached(&mut command).map_err(|err| format!("{program}: {err}"))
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

    /// The `path:line[:column]` / `path:start-end` forms Winc reads as a positional argument.
    #[test]
    fn winc_jumps_to_a_line_column_and_range_in_its_path_argument() {
        let file = Path::new(r"E:\aigc\1z\Cargo.toml");
        let winc = r"E:\aigc\Winc\target\release\winc.exe";
        let line = EditorLocation {
            line: 120,
            column: None,
            end_line: None,
        };
        assert_eq!(
            build_editor_command_at(winc, file, Some(line)),
            Some((winc.into(), vec![r"E:\aigc\1z\Cargo.toml:120".to_string()],))
        );
        let column = EditorLocation {
            line: 120,
            column: Some(5),
            end_line: None,
        };
        assert_eq!(
            build_editor_command_at(winc, file, Some(column)),
            Some((
                winc.into(),
                vec![r"E:\aigc\1z\Cargo.toml:120:5".to_string()],
            ))
        );
        let range = EditorLocation {
            line: 10,
            column: None,
            end_line: Some(20),
        };
        assert_eq!(
            build_editor_command_at(winc, file, Some(range)),
            Some((
                winc.into(),
                vec![r"E:\aigc\1z\Cargo.toml:10-20".to_string()],
            ))
        );
        // Winc also accepts flags before the path; the goto form replaces only the path.
        assert_eq!(
            build_editor_command_at(r"winc.exe --new", file, Some(line)),
            Some((
                "winc.exe".into(),
                vec!["--new".into(), r"E:\aigc\1z\Cargo.toml:120".to_string()],
            ))
        );
    }

    /// VS Code and its forks only parse `file:line` after `--goto`.
    #[test]
    fn code_style_editors_get_a_goto_flag() {
        let file = Path::new(r"E:\aigc\1z\Cargo.toml");
        let line = EditorLocation {
            line: 120,
            column: None,
            end_line: None,
        };
        // A quoted program path keeps its spaces (the tokenizer splits on whitespace).
        for template in ["code", "code -r", r#""C:\Program Files\Cursor\Cursor.exe""#] {
            let (program, args) = build_editor_command_at(template, file, Some(line)).unwrap();
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-g" && pair[1] == r"E:\aigc\1z\Cargo.toml:120"),
                "{template} should be called with -g and the goto target: {program} {args:?}"
            );
        }
        // An explicit -g in the template is not doubled.
        assert_eq!(
            build_editor_command_at("code -g", file, Some(line)),
            Some((
                "code".into(),
                vec!["-g".into(), r"E:\aigc\1z\Cargo.toml:120".to_string()],
            ))
        );
    }

    /// Location placeholders let a template choose its own syntax.
    #[test]
    fn location_placeholders_fill_line_column_and_goto_target() {
        let file = Path::new(r"E:\aigc\1z\Cargo.toml");
        let location = EditorLocation {
            line: 120,
            column: Some(5),
            end_line: None,
        };
        assert_eq!(
            build_editor_command_at(r"winc.exe {path} {line} {column}", file, Some(location)),
            Some((
                "winc.exe".into(),
                vec![
                    r"E:\aigc\1z\Cargo.toml".to_string(),
                    "120".into(),
                    "5".into()
                ],
            ))
        );
        assert_eq!(
            build_editor_command_at(r"winc.exe -g {goto}", file, Some(location)),
            Some((
                "winc.exe".into(),
                vec!["-g".into(), r"E:\aigc\1z\Cargo.toml:120:5".to_string()],
            ))
        );
        // Without a location a location placeholder leaves no stray argument.
        assert_eq!(
            build_editor_command_at(r"winc.exe --new {goto}", file, None),
            Some((
                "winc.exe".into(),
                vec!["--new".into(), r"E:\aigc\1z\Cargo.toml".to_string()],
            ))
        );
        assert_eq!(
            build_editor_command_at(r"winc.exe {path}:{line}", file, None),
            Some((
                "winc.exe".into(),
                vec![r"E:\aigc\1z\Cargo.toml".to_string()],
            ))
        );
        // Location placeholders also carry the position for editors we do not recognise.
        assert_eq!(
            build_editor_command_at("my-editor {path}:{line}", file, Some(location)),
            Some((
                "my-editor".into(),
                vec![r"E:\aigc\1z\Cargo.toml:120".to_string()],
            ))
        );
    }

    #[test]
    fn a_directory_is_never_given_a_line_suffix() {
        let dir = Path::new(r"E:\aigc\1z");
        // Opening a directory goes through the plain path form.
        assert_eq!(
            build_editor_command(r"E:\aigc\Winc\target\release\winc.exe", dir),
            Some((
                r"E:\aigc\Winc\target\release\winc.exe".into(),
                vec![r"E:\aigc\1z".into()],
            ))
        );
    }

    /// An editor whose dialect we do not know gets the plain path, never a `:line` suffix it
    /// would fail to find.
    #[test]
    fn an_unknown_editor_gets_the_plain_path() {
        let file = Path::new(r"E:\aigc\1z\Cargo.toml");
        let location = EditorLocation {
            line: 120,
            column: None,
            end_line: None,
        };
        assert_eq!(
            build_editor_command_at("notepad.exe", file, Some(location)),
            Some(("notepad.exe".into(), vec![r"E:\aigc\1z\Cargo.toml".into()]))
        );
    }

    /// vim and emacs take the line as a `+line` argument before the path.
    #[test]
    fn plus_line_editors_get_the_line_before_the_path() {
        let file = Path::new(r"E:\aigc\1z\Cargo.toml");
        let location = EditorLocation {
            line: 120,
            column: Some(5),
            end_line: None,
        };
        assert_eq!(
            build_editor_command_at("nvim", file, Some(location)),
            Some((
                "nvim".into(),
                vec!["+120".into(), r"E:\aigc\1z\Cargo.toml".into()],
            ))
        );
    }
}
