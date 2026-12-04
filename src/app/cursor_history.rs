use super::{App, DiffScrollMode, Focus, RevisionSelection};
use crate::{
    comment_dialog::LineSelection,
    hunks::HunkLocation,
    state::{FolderPosition, Position},
    tree,
};

const HISTORY_LIMIT: usize = 100;

#[derive(Default)]
pub(super) struct CursorHistory {
    back: Vec<Checkpoint>,
    forward: Vec<Checkpoint>,
    pub(super) pending: Option<Checkpoint>,
}

#[derive(Clone)]
pub(crate) struct Checkpoint {
    pub(super) path: String,
    focus: Focus,
    revisions: Option<RevisionSelection>,
    position: Position,
    line: Option<LineSelection>,
    hunk: Option<HunkLocation>,
    row: Option<usize>,
    pub(super) folder_row: Option<FolderPosition>,
}

impl Checkpoint {
    fn same_location(&self, other: &Self) -> bool {
        self.path == other.path
            && self.revisions == other.revisions
            && match (&self.line, &other.line) {
                (Some(line), Some(other)) => {
                    line.path == other.path
                        && line.side == other.side
                        && line.cursor == other.cursor
                        && line.row == other.row
                }
                (None, None) => self.folder_row == other.folder_row && self.row == other.row,
                _ => false,
            }
    }
}

impl App {
    pub(crate) fn cursor_checkpoint(&self) -> Option<Checkpoint> {
        if let Some(pending) = &self.cursor_history.pending {
            return Some(pending.clone());
        }
        let path = &self.review.view.active;
        if path.is_empty() {
            return None;
        }
        let position = self
            .review
            .view
            .positions
            .get(path)
            .cloned()
            .unwrap_or_default();
        let row = (self.focus != Focus::Tree)
            .then(|| self.diff_cursor_row().unwrap_or(position.vertical));
        let folder_row = row.and_then(|row| {
            let heading = self.file_heading_at(row)?;
            Some(FolderPosition {
                path: heading.path.clone(),
                offset: row - heading.row,
            })
        });
        Some(Checkpoint {
            path: path.clone(),
            focus: self.focus,
            revisions: self.revisions,
            position,
            line: self
                .line_selection
                .clone()
                .filter(|_| self.focus != Focus::Tree),
            hunk: self.hunk_selection.clone(),
            row,
            folder_row,
        })
    }

    pub(crate) fn record_cursor_jump(&mut self, origin: Option<Checkpoint>) {
        let Some(origin) = origin else {
            return;
        };
        if self
            .cursor_checkpoint()
            .is_some_and(|current| origin.same_location(&current))
        {
            return;
        }
        self.cursor_history.forward.clear();
        let back = &mut self.cursor_history.back;
        if back.last().is_none_or(|last| !last.same_location(&origin)) {
            if back.len() >= HISTORY_LIMIT {
                back.remove(0);
            }
            back.push(origin);
        }
    }

    pub(super) fn travel_cursor_history(&mut self, forward: bool, lines: usize) {
        let current = self.cursor_checkpoint();
        let target = loop {
            let stack = if forward {
                &mut self.cursor_history.forward
            } else {
                &mut self.cursor_history.back
            };
            let Some(target) = stack.pop() else {
                self.message = if forward {
                    "No later cursor checkpoint.".into()
                } else {
                    "No earlier cursor checkpoint.".into()
                };
                return;
            };
            if current
                .as_ref()
                .is_none_or(|current| !target.same_location(current))
                && self
                    .changes()
                    .iter()
                    .any(|change| tree::contains_path(&target.path, &change.path))
            {
                break target;
            }
        };
        if let Some(current) = current {
            if forward {
                self.cursor_history.back.push(current);
            } else {
                self.cursor_history.forward.push(current);
            }
        }

        let same_file = self.review.view.active == target.path;
        let same_revision = self.revisions == target.revisions;
        self.cursor_history.pending = None;
        self.folder_restore = None;
        self.thread = None;
        if target.focus == Focus::Tree {
            self.set_focus(Focus::Tree);
        } else if self.focus != Focus::Diff {
            self.set_focus(Focus::Diff);
        }
        if !same_file {
            if !self.rows.iter().any(|row| row.path == target.path) {
                let view = &mut self.review.view;
                view.collapsed
                    .retain(|parent| !target.path.starts_with(parent) || parent == &target.path);
                view.filter.clear();
                view.unviewed_only = false;
            }
            self.review.view.selected.clone_from(&target.path);
            self.rebuild();
        } else if !same_revision {
            self.reset_revision_preview();
        }
        if !same_file || !same_revision {
            self.revisions = target
                .revisions
                .filter(|selection| selection.range().end <= self.revision_ids().len());
            self.rendering = true;
        }
        *self.position() = target.position.clone();
        self.hunk_selection.clone_from(&target.hunk);
        self.line_selection = None;
        self.directory_cursor = None;
        self.diff_scroll_mode = DiffScrollMode::FollowCursor;
        if self.focus == Focus::Diff {
            self.cursor_history.pending = Some(target);
            self.restore_pending_cursor(lines);
        }
    }

    pub(super) fn restore_pending_cursor(&mut self, lines: usize) {
        let Some(target) = &self.cursor_history.pending else {
            return;
        };
        if self.rendering || self.folder_restore.is_some() {
            return;
        }
        let folder_row = target.folder_row.as_ref().and_then(|saved| {
            let index = self
                .file_headings
                .iter()
                .position(|heading| heading.path == saved.path)?;
            let end = self
                .file_headings
                .get(index + 1)
                .map_or(lines, |heading| heading.row);
            Some((self.file_headings[index].row + saved.offset).min(end.saturating_sub(1)))
        });
        if target
            .line
            .as_ref()
            .is_some_and(|line| self.folder_file_pending(&line.path))
            || target
                .folder_row
                .as_ref()
                .is_some_and(|saved| saved.offset > 0 && self.folder_file_pending(&saved.path))
        {
            return;
        }
        let target = self.cursor_history.pending.take().expect("pending cursor");
        let row = folder_row
            .or(target.row)
            .unwrap_or(target.position.vertical);
        self.line_selection = target
            .line
            .filter(|line| line.cursor_row(&self.source_lines).is_some());
        if self.line_selection.is_none() && lines > 0 {
            self.select_diff_line_at(row.min(lines - 1));
        }
    }
}
