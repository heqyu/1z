//! Built-in slash commands (`/goal`, `/compact`) shared by the desktop and CLI frontends.
//!
//! Command names are matched case-insensitively at the start of the composer input. Skills are
//! separate (`skills::expand_skill_input`); built-in command names are reserved and take
//! precedence over skills with the same name.

/// A built-in slash command handled locally or by the daemon instead of being sent to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinCommand {
    Goal,
    Compact,
}

/// Static metadata of one built-in command, used by completion popups and help text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub command: BuiltinCommand,
    pub name: &'static str,
    pub description: &'static str,
    pub usage: &'static str,
}

pub const COMMAND_SPECS: [CommandSpec; 2] = [
    CommandSpec {
        command: BuiltinCommand::Goal,
        name: "goal",
        description: "设置当前会话目标，注入下一轮提示词，回复完成后自动清除",
        usage: "/goal <目标> · /goal clear",
    },
    CommandSpec {
        command: BuiltinCommand::Compact,
        name: "compact",
        description: "把当前对话压缩为结构化摘要，释放上下文空间",
        usage: "/compact [额外要求]",
    },
];

impl BuiltinCommand {
    pub const ALL: [BuiltinCommand; 2] = [BuiltinCommand::Goal, BuiltinCommand::Compact];

    pub fn spec(self) -> &'static CommandSpec {
        match self {
            BuiltinCommand::Goal => &COMMAND_SPECS[0],
            BuiltinCommand::Compact => &COMMAND_SPECS[1],
        }
    }

    pub fn name(self) -> &'static str {
        self.spec().name
    }

    /// Text inserted into the composer when the command is accepted from the `/` popup.
    pub fn insert_text(self) -> String {
        format!("/{} ", self.name())
    }
}

/// Finds a built-in command by exact name (case-insensitive).
pub fn find_command(name: &str) -> Option<BuiltinCommand> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    BuiltinCommand::ALL
        .into_iter()
        .find(|command| command.name().eq_ignore_ascii_case(name))
}

/// Parses a leading `/command args` invocation. Returns the command and trimmed arguments.
pub fn parse_command(text: &str) -> Option<(BuiltinCommand, &str)> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim()),
        None => (rest, ""),
    };
    let command = find_command(name)?;
    Some((command, args))
}

/// Commands whose name contains `query` (case-insensitive); an empty query lists all commands.
pub fn matching_commands(query: &str) -> Vec<&'static CommandSpec> {
    let query = query.trim().to_lowercase();
    COMMAND_SPECS
        .iter()
        .filter(|spec| query.is_empty() || spec.name.contains(&query))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_with_and_without_arguments() {
        assert_eq!(
            parse_command("/goal ship the release"),
            Some((BuiltinCommand::Goal, "ship the release"))
        );
        assert_eq!(parse_command("  /goal"), Some((BuiltinCommand::Goal, "")));
        assert_eq!(
            parse_command("/COMPACT keep file paths"),
            Some((BuiltinCommand::Compact, "keep file paths"))
        );
        assert_eq!(
            parse_command("/compact"),
            Some((BuiltinCommand::Compact, ""))
        );
        assert_eq!(parse_command("/goalfoo"), None);
        assert_eq!(parse_command("hello /goal"), None);
        assert_eq!(parse_command("/"), None);
    }

    #[test]
    fn matching_commands_filters_by_name_and_lists_goal_and_compact() {
        let all: Vec<&str> = matching_commands("").iter().map(|spec| spec.name).collect();
        assert_eq!(all, vec!["goal", "compact"]);
        let compact: Vec<&str> = matching_commands("comp")
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(compact, vec!["compact"]);
        assert!(matching_commands("write").is_empty());
    }
}
