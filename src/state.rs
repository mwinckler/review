use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    comments::Comment,
    gitlab::GitLabReview,
    tree,
    vcs::{Change, Comparison, LineCounts},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Position {
    pub vertical: usize,
    pub horizontal: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_top: Option<FolderPosition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderPosition {
    pub path: String,
    pub offset: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewState {
    pub selected: String,
    pub active: String,
    pub diff_focused: bool,
    pub comments_visible: bool,
    pub comments_focused: bool,
    pub collapsed: BTreeSet<String>,
    pub positions: BTreeMap<String, Position>,
    pub filter: String,
    pub unviewed_only: bool,
    pub tree_heatmap: bool,
    pub inline: bool,
    // Older sessions used one context setting for every file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_context: Option<u32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub file_diff_contexts: BTreeMap<String, u32>,
    pub fullscreen: bool,
    pub tree_width: Option<u16>,
    pub comments_width: Option<u16>,
}

impl ViewState {
    pub fn diff_context_for(&self, path: &str) -> Option<u32> {
        self.file_diff_contexts
            .get(path)
            .copied()
            .or(self.diff_context)
    }

    pub fn tree_width(&self, terminal_width: u16) -> u16 {
        self.tree_width
            .unwrap_or((terminal_width / 3).clamp(24, 42))
            .clamp(24, terminal_width.saturating_sub(24).max(24))
    }

    pub fn comments_width(&self, terminal_width: u16) -> u16 {
        self.comments_width
            .unwrap_or((terminal_width / 3).clamp(24, 48))
            .clamp(24, terminal_width.saturating_sub(24).max(24))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Review {
    pub comparison: Comparison,
    pub changes: Vec<Change>,
    pub viewed: BTreeMap<String, String>,
    pub view: ViewState,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitlab: Option<GitLabReview>,
}

impl Review {
    pub fn comment_submitted(&self, id: &str) -> bool {
        self.gitlab
            .as_ref()
            .is_some_and(|gitlab| gitlab.publication.comments.contains_key(id))
    }

    pub fn test_line_counts(&self) -> Option<LineCounts> {
        self.test_line_counts_for(&self.changes, self.comparison.file_line_counts.as_ref())
    }

    pub(crate) fn test_line_counts_for(
        &self,
        changes: &[Change],
        file_counts: Option<&BTreeMap<String, LineCounts>>,
    ) -> Option<LineCounts> {
        file_counts.and_then(|files| {
            changes
                .iter()
                .filter(|change| {
                    let (directories, filename) = change
                        .path
                        .rsplit_once('/')
                        .unwrap_or(("", change.path.as_str()));
                    filename.contains(".test.")
                        || filename.contains(".spec.")
                        || directories.split('/').any(|directory| {
                            matches!(directory, "test" | "tests" | "spec" | "specs")
                        })
                })
                .map(|change| files.get(&change.path).copied())
                .sum()
        })
    }

    pub fn reconcile(&mut self, comparison: Comparison, changes: Vec<Change>) -> usize {
        let before: BTreeMap<_, _> = self
            .changes
            .iter()
            .map(|change| (&change.path, change.fingerprint()))
            .collect();
        let after: BTreeMap<_, _> = changes
            .iter()
            .map(|change| (&change.path, change.fingerprint()))
            .collect();
        let count = self.viewed.len();
        self.viewed
            .retain(|path, hash| after.get(path) == Some(hash));
        self.view.positions.retain(|path, _| {
            if path.ends_with('/') {
                before
                    .iter()
                    .filter(|(file, _)| tree::contains_path(path, file))
                    .eq(after
                        .iter()
                        .filter(|(file, _)| tree::contains_path(path, file)))
            } else {
                after.contains_key(path) && before.get(path) == after.get(path)
            }
        });
        self.changes = changes;
        self.comparison = comparison;
        count - self.viewed.len()
    }

    pub fn new(comparison: Comparison, changes: Vec<Change>) -> Self {
        Self {
            comparison,
            changes,
            viewed: BTreeMap::new(),
            view: ViewState {
                selected: tree::ALL_CHANGES_PATH.into(),
                ..ViewState::default()
            },
            comments: Vec::new(),
            gitlab: None,
        }
    }

    pub fn is_viewed(&self, change: &Change) -> bool {
        self.viewed
            .get(&change.path)
            .is_some_and(|hash| *hash == change.fingerprint())
    }

    pub fn toggle_viewed(&mut self, index: usize) {
        let change = &self.changes[index];
        if self.is_viewed(change) {
            self.viewed.remove(&change.path);
        } else {
            self.viewed
                .insert(change.path.clone(), change.fingerprint());
        }
    }
}
