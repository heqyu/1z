//! Workspace badge initials and deterministic colors.
//!
//! Badges show up to 2 display columns of the folder name's leading letters or digits in
//! capitals. When a workspace has no persisted color, its folder name is hashed with 32-bit
//! FNV-1a so the color stays stable across platforms and versions.

use std::path::Path;

/// Number of badge colors in the palette.
pub const BADGE_COLORS: usize = 10;

/// Maximum display columns the badge initials may occupy: two half-width letters or one
/// full-width character.
const BADGE_CELLS: usize = 2;

/// Fallback initials when the folder name has no letters or digits.
const FALLBACK_INITIALS: &str = "1Z";

/// Returns the badge initials for a workspace folder name: alphanumeric characters, uppercased,
/// stopping at [`BADGE_CELLS`] display columns. Falls back to `1Z` when none remain.
pub fn initials(name: &str) -> String {
    let mut cells = 0;
    let initials: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_uppercase)
        .take_while(|&c| {
            cells += char_cells(c);
            cells <= BADGE_CELLS
        })
        .collect();
    if initials.is_empty() {
        FALLBACK_INITIALS.to_string()
    } else {
        initials
    }
}

/// Deterministic color index for a workspace folder: 32-bit FNV-1a over the folder name modulo
/// [`BADGE_COLORS`]. Uses the folder name rather than the full path so same-named folders share
/// a preferred color; configured workspaces still get distinct persisted colors.
pub fn preferred_color(folder: &Path) -> usize {
    let name = folder.file_name().unwrap_or(folder.as_os_str());
    let hash = name
        .as_encoded_bytes()
        .iter()
        .fold(0x811c_9dc5_u32, |h, &b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
    hash as usize % BADGE_COLORS
}

/// Display columns of one character: full-width East Asian characters and emoji take 2, others 1.
fn char_cells(c: char) -> usize {
    let code = c as u32;
    let wide = matches!(
        code,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    );
    if wide {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_take_two_columns_of_letters_and_digits() {
        assert_eq!(initials("Lua"), "LU");
        assert_eq!(initials("notes-app"), "NO");
        assert_eq!(initials("1z"), "1Z");
        assert_eq!(initials("  --  "), "1Z");
        // One full-width character fills both columns.
        assert_eq!(initials("我的-lua项目"), "我");
        assert_eq!(initials("游戏服务器"), "游");
    }

    #[test]
    fn preferred_color_is_stable_fnv1a_over_folder_name() {
        assert_eq!(preferred_color(Path::new(r"C:\work\Lua")), 5);
        assert_eq!(preferred_color(Path::new(r"C:\work\project")), 8);
        assert_eq!(preferred_color(Path::new(r"D:\elsewhere\proj\project")), 8);
        assert_eq!(preferred_color(Path::new(r"C:\work\1z")), 4);
        assert_eq!(preferred_color(Path::new(r"C:\work\game")), 1);
    }

    #[test]
    fn initials_and_colors_stay_in_range() {
        for name in ["Lua", "我的-lua项目", "1z", "???"] {
            let text = initials(name);
            let cells: usize = text.chars().map(char_cells).sum();
            assert!(!text.is_empty());
            assert!(cells <= BADGE_CELLS, "{name} -> {text} takes {cells} cells");
        }
        assert!(preferred_color(Path::new("x")) < BADGE_COLORS);
    }
}
