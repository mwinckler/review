use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use crate::{
    state::Review,
    vcs::{Change, LineCounts},
};

// The root key cannot collide with a repository-relative file or directory.
pub(crate) const ALL_CHANGES_PATH: &str = "/";
pub(crate) const ALL_CHANGES_LABEL: &str = "All changes";

pub(crate) fn contains_path(node: &str, path: &str) -> bool {
    node == ALL_CHANGES_PATH || node == path || (node.ends_with('/') && path.starts_with(node))
}

#[derive(Clone, Debug)]
pub struct Row {
    pub path: String,
    pub depth: usize,
    pub file: Option<usize>,
    pub total: usize,
    pub viewed: usize,
    pub(crate) line_counts: Option<LineCounts>,
}

impl Row {
    pub fn name(&self) -> &str {
        if self.path == ALL_CHANGES_PATH {
            return ALL_CHANGES_LABEL;
        }
        self.path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&self.path)
    }

    fn directory(path: &str, depth: usize) -> Self {
        Self {
            path: path.to_owned(),
            depth,
            file: None,
            total: 0,
            viewed: 0,
            line_counts: Some(LineCounts::default()),
        }
    }

    fn count_change(&mut self, viewed: usize, counts: Option<LineCounts>) {
        self.total += 1;
        self.viewed += viewed;
        self.line_counts = self
            .line_counts
            .zip(counts)
            .map(|(folder, file)| [folder, file].into_iter().sum());
    }
}

pub fn visible_range(rows: usize, selection: usize, height: usize) -> Range<usize> {
    visible_range_at(rows, selection.saturating_sub(height / 2), height)
}

pub(crate) fn visible_range_at(rows: usize, offset: usize, height: usize) -> Range<usize> {
    let offset = offset.min(rows.saturating_sub(height));
    offset..offset.saturating_add(height).min(rows)
}

pub fn rows(review: &Review) -> Vec<Row> {
    rows_with_directory(
        review,
        &review.changes,
        review.comparison.file_line_counts.as_ref(),
        None,
    )
}

pub(crate) fn rows_with_directory(
    review: &Review,
    changes: &[Change],
    file_counts: Option<&BTreeMap<String, LineCounts>>,
    retained_directory: Option<&str>,
) -> Vec<Row> {
    let mut all = Row::directory(ALL_CHANGES_PATH, 0);
    let mut entries = BTreeMap::<String, Row>::new();
    let mut visible_directories = BTreeSet::new();
    let filter = review.view.filter.to_lowercase();
    for (index, change) in changes.iter().enumerate() {
        let viewed = usize::from(review.is_viewed(change));
        let matches = change.path.to_lowercase().contains(&filter);
        let visible = matches && (!review.view.unviewed_only || viewed == 0);
        let counts = file_counts.and_then(|files| files.get(&change.path).copied());
        all.count_change(viewed, counts);
        for (depth, (offset, _)) in change.path.match_indices('/').enumerate() {
            let path = &change.path[..=offset];
            if visible
                || matches
                    && retained_directory.is_some_and(|directory| {
                        directory.starts_with(path) && change.path.starts_with(directory)
                    })
            {
                visible_directories.insert(path);
            }
            entries
                .entry(path.to_owned())
                .or_insert_with(|| Row::directory(path, depth))
                .count_change(viewed, counts);
        }
        if visible {
            entries.insert(
                change.path.clone(),
                Row {
                    path: change.path.clone(),
                    depth: change.path.matches('/').count(),
                    file: Some(index),
                    total: 1,
                    viewed,
                    line_counts: counts,
                },
            );
        }
    }
    let mut rows: Vec<_> = entries
        .into_values()
        .filter(|row| {
            let matches = row.file.is_some() || visible_directories.contains(row.path.as_str());
            let collapsed = filter.is_empty()
                && row
                    .path
                    .trim_end_matches('/')
                    .match_indices('/')
                    .any(|(offset, _)| review.view.collapsed.contains(&row.path[..=offset]));
            matches && !collapsed
        })
        .collect();
    if all.total > 0 && (!rows.is_empty() || review.view.selected == ALL_CHANGES_PATH) {
        rows.insert(0, all);
    }
    rows
}
