use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    command,
    vcs::{Backend, Repository},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Capability {
    WorkspaceCheckout,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginConfig {
    pub label: String,
    capability: Capability,
    command: Vec<String>,
    repositories: Option<Vec<PathBuf>>,
    #[serde(default = "checkout_timeout_ms")]
    timeout_ms: u64,
}

fn checkout_timeout_ms() -> u64 {
    300_000
}

impl PluginConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            !self.label.trim().is_empty() && !self.label.chars().any(char::is_control),
            "label must be nonempty and contain no control characters"
        );
        ensure!(
            self.command
                .first()
                .is_some_and(|program| Path::new(program).is_absolute()),
            "command must start with an absolute executable path"
        );
        ensure!(
            self.repositories
                .as_ref()
                .is_none_or(|paths| paths.iter().all(|path| path.is_absolute())),
            "repositories must contain absolute paths"
        );
        ensure!(self.timeout_ms > 0, "timeout_ms must be positive");
        Ok(())
    }

    pub fn handles_checkout(&self, repo: &Repository) -> bool {
        matches!(self.capability, Capability::WorkspaceCheckout)
            && self.repositories.as_ref().is_none_or(|paths| {
                paths
                    .iter()
                    .any(|path| path.canonicalize().is_ok_and(|path| path == repo.root))
            })
    }
}

#[derive(Serialize)]
pub struct CheckoutTarget {
    pub source_branch: String,
    pub source_remote: String,
    pub expected_head: String,
}

impl CheckoutTarget {
    pub fn checkout_direct(&self, repo: &Repository) -> Result<()> {
        repo.checkout_review(
            &self.source_branch,
            &self.expected_head,
            &self.source_remote,
            &self.source_branch,
        )
    }
}

#[derive(Serialize)]
struct CheckoutRequest<'a> {
    protocol_version: u32,
    action: Capability,
    backend: Backend,
    #[serde(flatten)]
    target: &'a CheckoutTarget,
}

pub struct WorkspaceLaunch {
    pub plugin: PluginConfig,
    pub target: CheckoutTarget,
}

impl WorkspaceLaunch {
    pub fn start(self, repo: &Repository) -> Result<WorkspaceStartup> {
        let repo = repo.clone();
        let label = self.plugin.label.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread = {
            let cancelled = Arc::clone(&cancelled);
            thread::Builder::new()
                .name("workspace-startup".into())
                .spawn(move || self.checkout(&repo, || cancelled.load(Ordering::Relaxed)))
                .context("could not start the workspace worker")?
        };
        Ok(WorkspaceStartup {
            label,
            cancelled,
            thread: Some(thread),
        })
    }

    fn checkout(&self, repo: &Repository, cancelled: impl Fn() -> bool) -> Result<()> {
        let request = serde_json::to_vec(&CheckoutRequest {
            protocol_version: 1,
            action: self.plugin.capability,
            backend: repo.backend,
            target: &self.target,
        })?;
        let mut command = Command::new(&self.plugin.command[0]);
        command
            .args(&self.plugin.command[1..])
            .current_dir(&repo.root);
        repo.ensure_clean()?;
        ensure!(!cancelled(), "workspace startup was cancelled");
        let output = command::output_with_timeout(
            &mut command,
            Some(&request),
            Duration::from_millis(self.plugin.timeout_ms),
            cancelled,
        )?;
        if !output.status.success() {
            let tail = &output.stderr[output.stderr.len().saturating_sub(4096)..];
            let text = String::from_utf8_lossy(tail);
            if let Some(detail) = text
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
            {
                bail!("startup failed: {detail}");
            }
            bail!("startup failed ({})", output.status);
        }
        repo.verify_checkout(&self.target.expected_head)
    }
}

pub struct WorkspaceStartup {
    pub label: String,
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl WorkspaceStartup {
    pub fn take_finished(&mut self) -> Option<Result<()>> {
        if !self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.is_finished())
        {
            return None;
        }
        self.thread.take().map(|thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err(anyhow!("workspace worker failed")))
        })
    }
}

impl Drop for WorkspaceStartup {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
