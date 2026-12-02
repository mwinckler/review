use std::ops::Range;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Position, Rect},
    text::{Span, Text},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    app::{App, Focus},
    comments::DiffSide,
    hunks::{self, DiffTextPart, SourceLine},
};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Point {
    row: usize,
    column: usize,
}

pub(crate) struct DiffTextSelection {
    side: DiffSide,
    anchor: Point,
    end: Point,
}

impl App {
    pub fn clear_diff_text_selection(&mut self) {
        self.diff_text_selection = None;
    }

    pub fn handle_diff_mouse(
        &mut self,
        event: MouseEvent,
        viewport: Rect,
        diff: &Text<'_>,
    ) -> Option<String> {
        if viewport.is_empty()
            || self.rendering
            || self.render_failed
            || self.help
            || self.searching
            || self.flash.is_some()
            || self.session_dialog.is_some()
            || self.revision_dialog.is_some()
            || self.revision_picker_open()
            || self.restore.is_some()
            || self.comments_overview_open()
            || self.comment_editor_active()
            || self.focus == Focus::Comments && self.submission_dialog.is_some()
        {
            self.clear_diff_text_selection();
            return None;
        }
        let mouse = Position::new(event.column, event.row);
        let inside = viewport.contains(mouse);
        let position = self.review.view.positions.get(&self.review.view.active);
        let point = Point {
            row: position.map_or(0, |position| position.vertical)
                + mouse.y.clamp(viewport.y, viewport.bottom() - 1) as usize
                - viewport.y as usize,
            column: position.map_or(0, |position| position.horizontal as usize)
                + mouse.x.clamp(viewport.x, viewport.right() - 1) as usize
                - viewport.x as usize,
        };
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.diff_text_selection = inside
                    .then(|| DiffTextSelection::start(self, diff, point))
                    .flatten();
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(selection) = &mut self.diff_text_selection {
                    selection.end = point;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let mut selection = self.diff_text_selection.take()?;
                selection.end = point;
                return selection.copy(self, diff);
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if inside => {
                let amount = if event.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                self.scroll_diff_with_mouse(amount, viewport.height as usize, diff.lines.len());
            }
            _ => {}
        }
        None
    }

    fn text_source_at(&self, row: usize) -> Option<&SourceLine> {
        let sources = &self.source_lines;
        let index = sources.partition_point(|source| source.row < row);
        sources.get(index).filter(|source| source.row == row)
    }

    pub(crate) fn selected_diff_columns(
        &self,
        diff: &Text<'_>,
        row: usize,
    ) -> Option<Range<usize>> {
        let selection = self.diff_text_selection.as_ref()?;
        let text = diff.lines.get(row)?.to_string();
        selection
            .part(self, diff, row, &text)
            .map(|part| part.columns)
    }
}

impl DiffTextSelection {
    fn start(app: &App, diff: &Text<'_>, anchor: Point) -> Option<Self> {
        let row = anchor.row;
        let line = diff.lines.get(row)?;
        let source = app.text_source_at(row);
        let side = if let Some(split) = hunks::gutters_for_split(line) {
            if anchor.column < split {
                DiffSide::Old
            } else {
                DiffSide::New
            }
        } else if source?.number(DiffSide::New).is_some() {
            DiffSide::New
        } else {
            DiffSide::Old
        };
        let selection = Self {
            side,
            anchor,
            end: anchor,
        };
        selection.text_part(app, diff, row, &line.to_string())?;
        Some(selection)
    }

    fn copy(&self, app: &App, diff: &Text<'_>) -> Option<String> {
        if self.anchor == self.end {
            return None;
        }
        let first = self.anchor.min(self.end).row;
        let last = self
            .anchor
            .max(self.end)
            .row
            .min(diff.lines.len().saturating_sub(1));
        let mut copied = String::new();
        let mut previous = None;
        for row in first..=last {
            let text = diff.lines[row].to_string();
            let Some(part) = self.part(app, diff, row, &text) else {
                continue;
            };
            if previous.is_some() && !(part.continuation && previous == row.checked_sub(1)) {
                copied.push('\n');
            }
            copied.push_str(&text[part.bytes]);
            previous = Some(row);
        }
        (!copied.is_empty()).then_some(copied)
    }

    fn text_part(
        &self,
        app: &App,
        diff: &Text<'_>,
        row: usize,
        text: &str,
    ) -> Option<DiffTextPart> {
        if app.is_rendering_row(row) || app.hunk_at(row).is_none_or(|hunk| row <= hunk.rows.start) {
            return None;
        }
        hunks::diff_text_part(
            &diff.lines[row],
            text,
            diff.lines.get(row + 1),
            app.text_source_at(row),
            self.side,
            app.review.view.inline,
        )
    }

    fn part(&self, app: &App, diff: &Text<'_>, row: usize, text: &str) -> Option<DiffTextPart> {
        let first = self.anchor.min(self.end);
        let last = self.anchor.max(self.end);
        if !(first.row..=last.row).contains(&row) {
            return None;
        }
        let mut part = self.text_part(app, diff, row, text)?;
        let start = if row == first.row {
            first.column.max(part.columns.start)
        } else {
            part.columns.start
        };
        let end = if row == last.row {
            last.column.saturating_add(1).min(part.columns.end)
        } else {
            part.columns.end
        };
        if start >= end {
            return (part.columns.is_empty() && row != first.row && row != last.row)
                .then_some(part);
        }
        let mut column = part.columns.start;
        let mut bytes = None;
        for (offset, glyph) in text[part.bytes.clone()].grapheme_indices(true) {
            let next = column + Span::raw(glyph).width();
            if column >= end {
                break;
            }
            if next > start {
                let range = bytes.get_or_insert((
                    part.bytes.start + offset..part.bytes.start + offset,
                    column..next,
                ));
                range.0.end = part.bytes.start + offset + glyph.len();
                range.1.end = next;
            }
            column = next;
        }
        let (bytes, columns) = bytes?;
        part.bytes = bytes;
        part.columns = columns;
        Some(part)
    }
}
