//! Project cached changes into visible rows without copying file contents on each frame.

use super::{ChangedFile, ChangesCache};
use crate::app::ChangesMode;
use std::ops::Range;

pub(super) struct ChangeRow<'a> {
    pub key: String,
    pub file: &'a ChangedFile,
    pub turn: Option<usize>,
}

pub(super) struct TurnHeaderInfo<'a> {
    pub index: usize,
    pub prompt: &'a str,
    pub rows: Range<usize>,
}

#[derive(Default)]
pub(super) struct ChangeList<'a> {
    pub rows: Vec<ChangeRow<'a>>,
    pub turns: Vec<TurnHeaderInfo<'a>>,
    pub artifacts: usize,
    pub added: usize,
    pub removed: usize,
}

impl<'a> ChangeList<'a> {
    pub(super) fn new(cache: &'a ChangesCache, mode: ChangesMode, show_artifacts: bool) -> Self {
        let mut list = Self::default();
        match mode {
            ChangesMode::Overall => list.append(&cache.overall, None, show_artifacts),
            ChangesMode::ByTurn => {
                for turn in &cache.turns {
                    let start = list.rows.len();
                    list.append(&turn.files, Some(turn.index), show_artifacts);
                    if list.rows.len() > start {
                        list.turns.push(TurnHeaderInfo {
                            index: turn.index,
                            prompt: &turn.prompt,
                            rows: start..list.rows.len(),
                        });
                    }
                }
            }
        }
        list
    }

    fn append(&mut self, files: &'a [ChangedFile], turn: Option<usize>, show_artifacts: bool) {
        for file in files {
            if file.artifact {
                self.artifacts += 1;
                if !show_artifacts {
                    continue;
                }
            }
            self.added += file.added;
            self.removed += file.removed;
            self.rows.push(ChangeRow {
                key: file_key(file, turn),
                file,
                turn,
            });
        }
    }

    pub(super) fn preview(&self, selected: Option<&str>) -> Option<&ChangeRow<'a>> {
        selected
            .and_then(|key| self.rows.iter().find(|row| row.key == key))
            .or_else(|| self.rows.iter().find(|row| row.file.has_success))
            .or_else(|| self.rows.first())
    }

    pub(super) fn latest_rows(&self) -> &[ChangeRow<'a>] {
        self.turns
            .last()
            .map_or(&[], |turn| &self.rows[turn.rows.clone()])
    }

    /// Overall rows can include earlier, already accepted changes.
    pub(super) fn can_rollback(&self, row: &ChangeRow<'_>) -> bool {
        self.turns
            .last()
            .is_some_and(|last| row.turn == Some(last.index))
    }
}

fn file_key(file: &ChangedFile, turn: Option<usize>) -> String {
    match turn {
        Some(turn) => format!("t{turn}:{}", file.path),
        None => file.path.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspector::ChangedTurn;

    fn cache() -> ChangesCache {
        let file = |path: &str, artifact, added| ChangedFile {
            path: path.into(),
            artifact,
            added,
            removed: 1,
            has_success: true,
            ..Default::default()
        };
        ChangesCache {
            session_id: None,
            message_count: 0,
            live: false,
            snapshot: None,
            overall: vec![file("main.rs", false, 3)],
            turns: vec![
                ChangedTurn {
                    index: 1,
                    prompt: "first".into(),
                    files: vec![file("main.rs", false, 2)],
                },
                ChangedTurn {
                    index: 2,
                    prompt: "scratch".into(),
                    files: vec![file("temp", true, 100)],
                },
                ChangedTurn {
                    index: 3,
                    prompt: "last".into(),
                    files: vec![file("main.rs", false, 1)],
                },
            ],
        }
    }

    #[test]
    fn turn_rows_borrow_files_and_keep_distinct_previews_after_filtering() {
        let cache = cache();
        let list = ChangeList::new(&cache, ChangesMode::ByTurn, false);
        assert_eq!((list.artifacts, list.added, list.removed), (1, 3, 2));
        assert_eq!(list.turns.len(), 2);
        assert_eq!(list.turns[1].rows, 1..2);
        let first = list.preview(Some("t2:temp")).unwrap();
        assert_eq!(first.key, "t1:main.rs");
        assert!(!list.can_rollback(first));
        let last = list.preview(Some("t3:main.rs")).unwrap();
        assert!(std::ptr::eq(last.file, &cache.turns[2].files[0]));
        assert!(list.can_rollback(last));
        assert_eq!(list.latest_rows().len(), 1);
        let all = ChangeList::new(&cache, ChangesMode::ByTurn, true);
        assert_eq!((all.artifacts, all.added, all.removed), (1, 103, 3));
        assert_eq!(all.turns.len(), 3);
    }

    #[test]
    fn overall_preview_uses_session_totals_without_turn_rollback() {
        let cache = cache();
        let list = ChangeList::new(&cache, ChangesMode::Overall, false);
        let row = list.preview(None).unwrap();
        assert_eq!((list.added, list.removed), (3, 1));
        assert_eq!(row.key, "main.rs");
        assert!(std::ptr::eq(row.file, &cache.overall[0]));
        assert!(!list.can_rollback(row));
        assert!(list.latest_rows().is_empty());
    }
}
