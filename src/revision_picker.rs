use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::vcs::{Backend, Change, Comparison, LineCounts, Repository, Revision};

pub(crate) const MAX_ROWS: usize = 5;

pub(crate) struct PickerEntry {
    key: String,
    pub(crate) label: String,
    pub(crate) title: String,
    revision: Option<Revision>,
}

#[derive(Default)]
pub(crate) struct RevisionPicker {
    pub(crate) entries: Vec<PickerEntry>,
    pub(crate) cursor: usize,
    selected: BTreeSet<String>,
    original: Option<BTreeSet<String>>,
    pending: bool,
    cached: BTreeMap<String, (Arc<Comparison>, Vec<Change>)>,
}

impl RevisionPicker {
    pub(crate) fn load(&mut self, repo: &Repository, comparison: &Comparison) -> Result<()> {
        let current = self.entries.get(self.cursor).map(|entry| entry.key.clone());
        let mut entries = Vec::new();
        for entry in repo.picker_revisions(comparison)? {
            let revision = entry.revision;
            let working_copy = repo.backend == Backend::Jj
                && comparison.head_ref == "@"
                && comparison.head_id == revision.commit_id;
            let title = revision
                .title
                .clone()
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| {
                    if working_copy {
                        "Working copy".into()
                    } else {
                        "(no description)".into()
                    }
                });
            entries.push(PickerEntry {
                key: if working_copy {
                    "@".into()
                } else {
                    revision.commit_id.clone()
                },
                label: if working_copy {
                    format!("@ {}", entry.id)
                } else {
                    entry.id
                },
                title,
                revision: Some(revision),
            });
        }
        if comparison.working_tree.is_some() {
            entries.push(PickerEntry {
                key: "@".into(),
                label: "@".into(),
                title: "Working tree".into(),
                revision: None,
            });
        }
        let available: BTreeSet<_> = entries.iter().map(|entry| entry.key.as_str()).collect();
        self.selected.retain(|key| available.contains(key.as_str()));
        if let Some(original) = &mut self.original {
            original.retain(|key| available.contains(key.as_str()));
        }
        self.cached
            .retain(|key, _| key != "@" && available.contains(key.as_str()));
        self.cursor = current
            .and_then(|key| entries.iter().position(|entry| entry.key == key))
            .unwrap_or(self.cursor)
            .min(entries.len().saturating_sub(1));
        self.entries = entries;
        self.pending = true;
        Ok(())
    }

    pub(crate) fn open(&mut self) {
        self.original = Some(self.selected.clone());
    }

    pub(crate) fn is_open(&self) -> bool {
        self.original.is_some()
    }

    pub(crate) fn is_selected(&self, entry: &PickerEntry) -> bool {
        self.selected.contains(&entry.key)
    }

    pub(crate) fn count(&self) -> usize {
        self.selected.len()
    }

    pub(crate) fn clear(&mut self) {
        self.pending |= !self.selected.is_empty();
        self.selected.clear();
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent, page: usize) {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return;
        }
        let last = self.entries.len().saturating_sub(1);
        self.cursor = match key.code {
            KeyCode::Down | KeyCode::Char('j') => (self.cursor + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.cursor.saturating_sub(1),
            KeyCode::PageDown => self.cursor.saturating_add(page).min(last),
            KeyCode::PageUp => self.cursor.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => last,
            KeyCode::Char(' ') => {
                if let Some(entry) = self.entries.get(self.cursor) {
                    if !self.selected.remove(&entry.key) {
                        self.selected.insert(entry.key.clone());
                    }
                    self.pending = true;
                }
                return;
            }
            KeyCode::Char('a') => {
                self.clear();
                return;
            }
            KeyCode::Enter => {
                self.original = None;
                return;
            }
            KeyCode::Esc => {
                if let Some(original) = self.original.take() {
                    self.pending |= self.selected != original;
                    self.selected = original;
                }
                return;
            }
            _ => return,
        };
    }

    pub(crate) fn take_update(&mut self) -> bool {
        std::mem::take(&mut self.pending)
    }

    pub(crate) fn selected_diff(
        &mut self,
        repo: &Repository,
        comparison: &Comparison,
    ) -> Result<Option<PickedDiff>> {
        if self.selected.is_empty() {
            return Ok(None);
        }
        let mut diff = PickedDiff::default();
        for entry in &self.entries {
            if !self.selected.contains(&entry.key) {
                continue;
            }
            let (snapshot, changes) = match self.cached.entry(entry.key.clone()) {
                std::collections::btree_map::Entry::Occupied(cache) => cache.into_mut(),
                std::collections::btree_map::Entry::Vacant(cache) => {
                    let mut snapshot = if let Some(revision) = &entry.revision {
                        repo.revision_comparison(revision, revision)?
                    } else {
                        Comparison {
                            base_id: comparison.head_id.clone(),
                            head_id: comparison.head_id.clone(),
                            working_tree: comparison.working_tree.clone(),
                            ..Comparison::default()
                        }
                    };
                    let changes = repo.changes(&snapshot)?;
                    repo.fill_line_counts(&mut snapshot)?;
                    cache.insert((Arc::new(snapshot), changes))
                }
            };
            if self.selected.len() == 1 {
                diff.single = Some(Arc::clone(snapshot));
            }
            let heading: Arc<str> = format!("{} · {}", entry.label, entry.title).into();
            for change in changes {
                diff.files
                    .entry(change.path.clone())
                    .or_default()
                    .push(PickedFile {
                        snapshot: Arc::clone(snapshot),
                        change: change.clone(),
                        heading: Arc::clone(&heading),
                    });
            }
        }
        for (path, files) in &diff.files {
            let mut change = files
                .last()
                .expect("picked files have at least one section")
                .change
                .clone();
            if files.len() > 1 {
                change.status = "M".into();
                change.old_path.clone_from(&change.path);
            }
            diff.changes.push(change);
            let counts = files
                .iter()
                .filter_map(|file| file.snapshot.file_line_counts.as_ref()?.get(path).copied())
                .sum();
            diff.counts.insert(path.clone(), counts);
        }
        Ok(Some(diff))
    }
}

#[derive(Clone)]
pub(crate) struct PickedFile {
    pub(crate) snapshot: Arc<Comparison>,
    pub(crate) change: Change,
    pub(crate) heading: Arc<str>,
}

#[derive(Default)]
pub(crate) struct PickedDiff {
    pub(crate) changes: Vec<Change>,
    pub(crate) files: BTreeMap<String, Vec<PickedFile>>,
    pub(crate) counts: BTreeMap<String, LineCounts>,
    pub(crate) single: Option<Arc<Comparison>>,
}
