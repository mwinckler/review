use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand};
use crossterm::{
    clipboard::CopyToClipboard,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    style::{Colored, Stylize},
};
use ratatui::{layout::Rect, text::Text};
use review::{
    app::{App, Focus},
    comment_dialog::{CommentAction, CommentDialog, CommentDraft},
    comments::write_todo,
    config::Config,
    editor::{EditorWorker, EditorWorkspace},
    gitlab::{GitLab, MrReference, Project},
    gitlab_ui::{self, Pick},
    gitlab_worker::{GitLabJob, GitLabOutcome, GitLabWorker},
    plugins::{WorkspaceLaunch, WorkspaceStartup},
    refresh::RefreshWorker,
    renderer::{DiffPreview, FolderPreview, RenderOptions, RenderWorker},
    restore::RestoreState,
    session_dialog::{SessionAction, SessionDialog},
    state::Review,
    store::{SavedSession, SessionLock, SessionStore},
    ui,
    update::{self, UpdateCheck},
    vcs::{Backend, Repository},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

struct InputModes;

enum WorkspaceState {
    Idle,
    Starting(WorkspaceStartup),
    Failed,
}

impl Drop for InputModes {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            io::stdout(),
            event::PopKeyboardEnhancementFlags,
            event::DisableMouseCapture,
            event::DisableBracketedPaste
        );
    }
}

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Review revision comparisons with a file tree, difft, and Vim keys",
    subcommand_precedence_over_arg = true,
    group(clap::ArgGroup::new("forget_selection").args(["forget", "forget_all"]))
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    /// Resume a saved review by ID/prefix, or compare revisions.
    ///
    /// Saved IDs and unique prefixes take precedence over revision expressions.
    /// BASE..HEAD compares snapshots directly, and a branch or bookmark alone means BRANCH..@.
    /// A lone revision is compared with its first parent.
    /// Endpoints accept the selected backend's single-revision expressions.
    /// Omitted endpoints and @ select HEAD (Git) or the working copy (Jujutsu).
    /// Git also accepts BASE...HEAD for a merge-base comparison.
    /// With no revision arguments, compare against the nearest local branch or bookmark in first-parent history.
    /// Jujutsu starts the search behind the nearest non-empty commit.
    #[arg(value_name = "REVSET|ID", conflicts_with_all = ["base", "head", "resume", "forget_selection"])]
    comparison: Option<String>,
    /// Repository directory (defaults to the current directory)
    #[arg(short = 'C', long, default_value = ".", global = true)]
    repo: PathBuf,
    /// Override automatic repository detection
    #[arg(long, value_enum, global = true)]
    backend: Option<Backend>,
    /// Compare from the merge base of this revision.
    #[arg(long)]
    base: Option<String>,
    /// Head revision (defaults to HEAD for Git, @ for Jujutsu)
    #[arg(long, requires = "base")]
    head: Option<String>,
    /// Include the Git working tree, with unstaged edits and untracked files.
    #[arg(long, conflicts_with_all = ["resume", "rename", "forget_selection"])]
    working_tree: bool,
    /// Resume by short ID (such as r3) or unique prefix; omit to resume the latest
    #[arg(short = 'r', long, value_name = "ID", num_args = 0..=1, default_missing_value = "latest", conflicts_with = "base")]
    resume: Option<String>,
    /// Set a session's display name by ID or unique prefix; an empty name clears it
    #[arg(long, num_args = 2, value_names = ["ID", "NAME"], action = clap::ArgAction::Set, conflicts_with_all = ["comparison", "base", "head", "resume", "forget_selection", "yes"])]
    rename: Vec<String>,
    /// Permanently forget saved sessions by full ID or unique prefix
    #[arg(long, value_name = "ID", num_args = 1.., conflicts_with_all = ["base", "head", "resume"])]
    forget: Vec<String>,
    /// Permanently forget all closed sessions for this repository/backend
    #[arg(long, conflicts_with_all = ["base", "head", "resume"])]
    forget_all: bool,
    /// Confirm forgetting sessions without prompting
    #[arg(short = 'y', long, requires = "forget_selection")]
    yes: bool,
    /// Override the review state directory
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Load a TOML config (defaults to $XDG_CONFIG_HOME/review/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Open the most recently opened review for this repository, or overall outside a repository
    Last,
    /// List this repository's saved review sessions
    List,
    /// Permanently forget closed reviews last opened more than a week ago
    #[command(visible_alias = "prune")]
    Cleanup {
        /// Confirm cleanup without prompting.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Select a GitLab merge request and prepare its source branch for review
    Gitlab(GitLabArgs),
    /// Check for, read about, or install the latest stable release.
    Update {
        /// Report available updates.
        #[arg(long)]
        check: bool,
        /// Show the latest stable release notes.
        #[arg(long, conflicts_with = "check")]
        notes: bool,
        /// Install the prebuilt binary without prompting.
        #[arg(long, conflicts_with_all = ["check", "notes", "source"])]
        binary: bool,
        /// Build and install with Cargo without prompting.
        #[arg(long, conflicts_with_all = ["check", "notes"])]
        source: bool,
    },
}

#[derive(Debug, Args)]
#[command(subcommand_precedence_over_arg = true)]
struct GitLabArgs {
    #[command(subcommand)]
    command: Option<GitLabCommand>,
    /// Merge request number or URL; omit to select from open MRs
    mr: Option<String>,
    /// Repository remote containing the MR's target project
    #[arg(long)]
    remote: Option<String>,
    /// GitLab API hostname, including a port when needed
    #[arg(long, global = true)]
    hostname: Option<String>,
}

#[derive(Debug, Subcommand)]
enum GitLabCommand {
    /// Authenticate through glab, sharing its saved credentials
    Login {
        /// Use browser OAuth authentication
        #[arg(long, conflicts_with = "device")]
        web: bool,
        /// Use OAuth device authentication
        #[arg(long)]
        device: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.command.is_some()
        && (cli.comparison.is_some()
            || cli.base.is_some()
            || cli.head.is_some()
            || cli.working_tree
            || cli.resume.is_some()
            || !cli.rename.is_empty()
            || !cli.forget.is_empty()
            || cli.forget_all
            || cli.yes)
    {
        Cli::command().error(clap::error::ErrorKind::ArgumentConflict, "Startup commands cannot be used with local comparison or session-management options").exit();
    }
    if let Some(Commands::Update {
        check,
        notes,
        binary,
        source,
    }) = &cli.command
    {
        let method = if *binary {
            update::InstallMethod::Binary
        } else if *source {
            update::InstallMethod::Source
        } else {
            update::InstallMethod::Ask
        };
        return update::run(*check, *notes, method);
    }
    if let Some(Commands::Gitlab(args)) = &cli.command
        && let Some(GitLabCommand::Login { web, device }) = args.command
    {
        if args.mr.is_some() || args.remote.is_some() {
            Cli::command()
                .error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "GitLab login cannot be used with an MR or --remote",
                )
                .exit();
        }
        return GitLab::login(args.hostname.as_deref(), web, device);
    }
    if matches!(cli.command, Some(Commands::Gitlab(_))) {
        GitLab::require_cli(&cli.repo)?;
    }
    let state_dir = match cli.state_dir {
        Some(directory) => directory,
        None => {
            let base = directories::BaseDirs::new()
                .context("finding the user state directory; use --state-dir")?;
            base.state_dir()
                .unwrap_or(base.data_local_dir())
                .join("review")
        }
    };
    let (repo, last_id) = if matches!(cli.command, Some(Commands::Last)) {
        let current = Repository::find(&cli.repo, cli.backend)?;
        let saved = SessionStore::last_opened(
            &state_dir,
            current.as_ref().map(|repo| repo.root.as_path()),
            cli.backend,
        )?
        .context(if current.is_some() {
            "No saved review for this repository. Start one with review"
        } else {
            "No saved reviews. Start one with review in a repository"
        })?;
        let repo =
            Repository::discover(&saved.repository, Some(saved.backend)).with_context(|| {
                format!(
                    "opening last review {} in {}",
                    saved.id,
                    saved.repository.display()
                )
            })?;
        ensure!(
            repo.root == saved.repository,
            "The last review's repository has moved or is no longer a repository: {}",
            saved.repository.display()
        );
        (repo, Some(saved.id))
    } else {
        (Repository::discover(&cli.repo, cli.backend)?, None)
    };
    ensure!(
        !cli.working_tree || repo.backend == Backend::Git,
        "--working-tree requires the Git backend; use --backend git in a colocated workspace."
    );
    let store = SessionStore::new(&state_dir, &repo)?;
    if let [id, name] = cli.rename.as_slice() {
        let saved = store.rename(id, name)?;
        println!("Renamed session {}.", ui::display_path(&saved.label()));
        return Ok(());
    }
    let cleanup = match &cli.command {
        Some(Commands::Cleanup { yes }) => Some(*yes),
        _ => None,
    };
    if cleanup.is_some() || cli.forget_all || !cli.forget.is_empty() {
        let mut ids = BTreeSet::new();
        if cleanup.is_some() {
            ids.extend(store.cleanup_candidates()?);
        } else if cli.forget_all {
            for saved in store.list()? {
                if !store.is_open(&saved.id)? {
                    ids.insert(saved.id);
                }
            }
        } else {
            for prefix in &cli.forget {
                ids.insert(store.resolve(prefix)?);
            }
        }
        if ids.is_empty() {
            if cleanup.is_some() {
                println!("No stale review sessions to clean up.");
            } else {
                println!("No closed review sessions to forget.");
            }
            return Ok(());
        }
        if !cleanup.unwrap_or(cli.yes) {
            ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "Forgetting sessions requires confirmation; pass --yes to confirm without a terminal"
            );
            println!("Permanently forget {} saved review sessions:", ids.len());
            for id in &ids {
                println!("  {id}");
            }
            print!("Delete saved review progress and comments? [y/N] ");
            io::stdout().flush()?;
            let mut reply = String::new();
            io::stdin().read_line(&mut reply)?;
            if !reply.trim().eq_ignore_ascii_case("y") && !reply.trim().eq_ignore_ascii_case("yes")
            {
                println!("Cancelled.");
                return Ok(());
            }
        }
        let ids: Vec<_> = ids.into_iter().collect();
        let count = if cleanup.is_some() {
            store.cleanup(&ids)?
        } else {
            store.forget(&ids)?
        };
        println!(
            "Forgot {count} review session{}.",
            if count == 1 { "" } else { "s" }
        );
        return Ok(());
    }
    if matches!(cli.command, Some(Commands::List)) {
        let sessions = store.list()?;
        let color = io::stdout().is_terminal() && !Colored::ansi_color_disabled();
        for saved in &sessions {
            let id = if color {
                let prefix = saved.unique_prefix(&sessions);
                let suffix = &saved.id[prefix.len()..];
                format!("{}{}", prefix.magenta().bold(), suffix.dark_grey())
            } else {
                saved.id.clone()
            };
            let opened =
                OffsetDateTime::from_unix_timestamp((saved.last_opened_at() / 1_000) as i64)?
                    .format(&Rfc3339)?;
            let name = saved
                .name
                .as_ref()
                .map(|name| format!(" · {}", ui::display_path(name)))
                .unwrap_or_default();
            println!(
                "{}{name}  Opened {}  {} → {}  Viewed {}/{}",
                id,
                opened,
                ui::display_path(&saved.review.comparison.base_ref),
                ui::display_path(saved.review.comparison.head_label()),
                saved.review.viewed.len(),
                saved.review.changes.len()
            );
        }
        return Ok(());
    }
    let resume_id = last_id.or(match (cli.resume.as_deref(), cli.comparison.as_deref()) {
        (Some("latest"), _) => Some(
            store
                .list()?
                .first()
                .context("No saved review. Start one with review")?
                .id
                .clone(),
        ),
        (Some(id), _) => Some(store.resolve(id)?),
        (None, Some(id)) => store.find(id)?,
        (None, None) => None,
    });
    ensure!(
        !cli.working_tree || resume_id.is_none(),
        "--working-tree starts a new review. Use a revision range to disambiguate it from a session ID."
    );
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "review needs an interactive terminal"
    );
    let config = if let Some(path) = &cli.config {
        Config::load(path, true)?
    } else {
        let base =
            directories::BaseDirs::new().context("finding the config directory; use --config")?;
        Config::load_or_initialize(
            &base.config_dir().join("review/config.toml"),
            base.home_dir(),
        )?
    };
    let last_heatmap = store.tree_heatmap_preference();
    let resuming = resume_id.is_some();
    let mut workspace_launch = None;
    let (mut saved, lock) = if let Some(id) = resume_id {
        store.open(&id)?
    } else {
        let mut review = if let Some(Commands::Gitlab(args)) = &cli.command {
            let Some((review, launch)) = start_gitlab(&repo, args, &config)? else {
                return Ok(());
            };
            workspace_launch = launch;
            review
        } else {
            let comparison = if let Some(expression) = cli.comparison {
                repo.snapshot_expression(&expression)?
            } else if let Some(base) = cli.base {
                let head = cli
                    .head
                    .as_deref()
                    .unwrap_or(repo.backend.current_revision());
                repo.snapshot(&base, head)?
            } else {
                repo.snapshot_default()?
            };
            let comparison = if cli.working_tree {
                repo.include_working_tree(comparison, &store.git_objects()?)?
            } else {
                comparison
            };
            let changes = repo.changes(&comparison)?;
            Review::new(comparison, changes)
        };
        review.view.tree_heatmap = last_heatmap.unwrap_or_else(|| {
            // Older versions stored the heatmap setting only in the session.
            SessionStore::last_opened(&state_dir, None, None)
                .ok()
                .flatten()
                .is_some_and(|session| session.review.view.tree_heatmap)
        });
        let (mut saved, lock) = store.create(review)?;
        if let Some(gitlab) = &saved.review.gitlab {
            let label = gitlab.label();
            lock.rename(&mut saved, &label)?;
        }
        (saved, lock)
    };
    let mut metadata_changed = repo.fill_change_ids(&mut saved.review.comparison)?;
    metadata_changed |= repo.fill_commit_titles(&mut saved.review.comparison)?;
    metadata_changed |= repo.fill_line_counts(&mut saved.review.comparison)?;
    metadata_changed |= repo.fill_file_commit_ids(&mut saved.review.comparison)?;
    if metadata_changed {
        lock.save(&mut saved)?;
    }
    let lock = Arc::new(lock);
    let mut app = App::new(saved.review.clone());
    app.backend = repo.backend;
    app.default_diff_context = config.renderer.default_context();
    app.session_label = saved.label();
    app.message = format!("Session {} · ? help", app.session_label);
    if last_heatmap != Some(app.review.view.tree_heatmap)
        && let Err(error) = store.save_tree_heatmap_preference(app.review.view.tree_heatmap)
    {
        app.message.push_str(&format!(" · {error:#}"));
    }
    let workspace = if let Some(launch) = workspace_launch {
        let label = launch.plugin.label.clone();
        match launch.start(&repo) {
            Ok(startup) => {
                app.message.push_str(&format!(" · {label} is starting."));
                WorkspaceState::Starting(startup)
            }
            Err(error) => {
                app.message = format!("{label}: {}", ui::display_path(&format!("{error:#}")));
                WorkspaceState::Failed
            }
        }
    } else {
        WorkspaceState::Idle
    };
    if resuming && app.review.gitlab.is_some() {
        app.submission_action = Some(GitLabJob::Discussions);
    }
    app.bindings_help = config
        .keybindings
        .iter()
        .map(|(key, action)| format!("{key}: {action}"))
        .collect::<Vec<_>>()
        .join("\n");
    let worker = RenderWorker::new(config.renderer.clone());
    let editor = EditorWorker::new(config.editor.clone(), store.directory.join("snapshots"));
    let mut gitlab_worker = GitLabWorker::default();
    let mut result = ratatui::run(|terminal| {
        let _input_modes = InputModes;
        crossterm::execute!(
            io::stdout(),
            event::EnableBracketedPaste,
            event::EnableMouseCapture,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        )?;
        run(
            terminal,
            &repo,
            &mut app,
            (&worker, &editor, &mut gitlab_worker),
            (&store, &mut saved, &lock),
            &config,
            workspace,
        )
    });
    // A terminal error can occur mid-request. Join the writer before any final save.
    if let Some(reply) = gitlab_worker.finish() {
        saved = reply.saved;
        app.reset_picked_diff();
        app.review = saved.review.clone();
        result = result.and(reply.result.map(|_| ()).map_err(anyhow::Error::msg));
    } else {
        app.restore_pending_folder_position();
    }
    saved.review = app.review_for_save();
    let saved_result = lock.save(&mut saved);
    result.and(saved_result)
}

fn start_gitlab(
    repo: &Repository,
    args: &GitLabArgs,
    config: &Config,
) -> Result<Option<(Review, Option<WorkspaceLaunch>)>> {
    let reference = args.mr.as_deref().map(MrReference::parse).transpose()?;
    let mut remotes = Vec::new();
    for (name, url) in repo.remotes()? {
        let Ok(mut project) = Project::from_remote(&url) else {
            continue;
        };
        if let Some(hostname) = &args.hostname {
            project.host.clone_from(hostname);
        }
        if args.remote.as_ref().is_none_or(|remote| remote == &name)
            && reference
                .as_ref()
                .and_then(|reference| reference.project.as_ref())
                .is_none_or(|target| target == &project)
        {
            remotes.push((name, project));
        }
    }
    ensure!(
        !remotes.is_empty(),
        "No matching GitLab target-project remote. Add the MR's target repository as a remote, or select it with --remote and --hostname"
    );
    let index = if remotes.len() == 1 {
        0
    } else {
        loop {
            let labels: Vec<_> = remotes
                .iter()
                .map(|(name, project)| format!("{name} · {}/{}", project.host, project.path))
                .collect();
            match gitlab_ui::pick("GitLab repository", labels)? {
                Pick::Selected(index) => break index,
                Pick::Reload => continue,
                Pick::Cancel => return Ok(None),
            }
        }
    };
    let (remote, project) = &remotes[index];
    let gitlab = GitLab::new(repo, project);
    let iid = if let Some(reference) = reference {
        reference.iid
    } else {
        loop {
            eprintln!(
                "Loading open merge requests from {}/{}…",
                project.host, project.path
            );
            let requests = gitlab.open_merge_requests()?;
            match gitlab_ui::pick_merge_request(&requests)? {
                Pick::Selected(index) => break requests[index].request.iid,
                Pick::Reload => continue,
                Pick::Cancel => return Ok(None),
            }
        }
    };
    repo.ensure_clean()?;
    eprintln!("Fetching and preparing MR !{iid}…");
    let mut prepared = gitlab.prepare(repo, remote, iid)?;
    let plugins: Vec<_> = config
        .plugins
        .values()
        .filter(|plugin| plugin.handles_checkout(repo))
        .collect();
    let selected = if plugins.is_empty() {
        None
    } else {
        let plugin_labels = plugins
            .iter()
            .map(|plugin| format!("{} (may run branch code)", plugin.label));
        let labels: Vec<_> = std::iter::once("Review's regular checkout".to_owned())
            .chain(plugin_labels)
            .collect();
        loop {
            match gitlab_ui::pick("Choose a workspace checkout", labels.clone())? {
                Pick::Selected(0) => break None,
                Pick::Selected(index) => break Some(plugins[index - 1].clone()),
                Pick::Reload => continue,
                Pick::Cancel => return Ok(None),
            }
        }
    };
    let launch = if let Some(plugin) = selected {
        prepared.gitlab.external_workspace = true;
        Some(WorkspaceLaunch {
            plugin,
            target: prepared.checkout,
        })
    } else {
        prepared.checkout.checkout_direct(repo)?;
        None
    };
    let mut review = Review::new(prepared.comparison, prepared.changes);
    review.gitlab = Some(prepared.gitlab);
    Ok(Some((review, launch)))
}

fn install_diff_preview(
    app: &mut App,
    preview: DiffPreview,
    page: usize,
) -> (Text<'static>, usize) {
    app.clear_diff_text_selection();
    if app.has_multiple_picked_revisions() {
        app.hunks.clear();
        app.source_lines.clear();
    } else {
        app.hunks = preview.hunks;
        app.source_lines = preview.source_lines;
    }
    app.rendering_rows = preview.rendering_rows;
    app.set_file_headings(preview.file_headings, preview.text.lines.len());
    let position = app.position();
    position.vertical = position
        .vertical
        .min(preview.text.lines.len().saturating_sub(page));
    (preview.text, preview.width)
}

fn run(
    terminal: &mut ratatui::DefaultTerminal,
    repo: &Repository,
    app: &mut App,
    workers: (&RenderWorker, &EditorWorker, &mut GitLabWorker),
    session: (&SessionStore, &mut SavedSession, &Arc<SessionLock>),
    config: &Config,
    mut workspace: WorkspaceState,
) -> Result<()> {
    let (worker, editor, gitlab_worker) = workers;
    let (store, saved, lock) = session;
    let mut diff = Text::raw("Select a changed file");
    let mut diff_width = 0;
    let mut folder = None;
    let mut requested = None;
    let mut request_id = 0;
    let mut redraw = true;
    let render_clock = Instant::now();
    let mut last_save = Instant::now();
    let updates = config.update_check.then(UpdateCheck::start).flatten();
    let refresher = app.review.gitlab.is_none().then(|| {
        RefreshWorker::with_auto_refresh(repo, &app.review.comparison, config.auto_refresh)
    });
    while !app.quit
        || app.network_busy
        || matches!(app.restore, Some(RestoreState::Applying))
        || app
            .revision_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.pending)
    {
        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        let panes = ui::panes(area, app);
        let diff_viewport_width = panes.diff.width.saturating_sub(2);
        let width = if panes.diff.width > 0 {
            diff_viewport_width
        } else {
            size.width.saturating_sub(2)
        }
        .max(1);
        let pane_height = panes
            .diff
            .height
            .max(panes.tree.height)
            .max(panes.comments.height);
        let tree_page = pane_height.saturating_sub(2).max(1) as usize;
        let diff_page = pane_height
            .saturating_sub(2 + u16::from(app.revisions.is_some()))
            .max(1) as usize;
        let page = if app.focus == Focus::Tree {
            panes.tree.height.saturating_sub(2).max(1) as usize
        } else {
            diff_page
        };
        let mut folder_changed = false;
        if redraw && !app.review.view.active.is_empty() {
            let path = &app.review.view.active;
            let options = RenderOptions {
                width,
                inline: app.review.view.inline,
                context: if path.ends_with('/') {
                    None
                } else {
                    app.review.view.diff_context_for(path)
                },
            };
            let key = (
                app.review.view.active.clone(),
                options,
                app.revision_range(),
            );
            if requested.as_ref() != Some(&key) {
                app.clear_diff_text_selection();
                let same_preview = requested.as_ref().is_some_and(|previous| {
                    previous.0 == key.0
                        && previous.1.inline == options.inline
                        && previous.2 == key.2
                });
                let in_place = same_preview
                    && !key.0.ends_with('/')
                    && !app.render_failed
                    && (!app.rendering || !app.rendering_rows.is_empty())
                    && !diff.lines.is_empty()
                    && requested.as_ref().is_some_and(|previous| {
                        previous.1.width == options.width && previous.1.context != options.context
                    });
                let changes = app.preview_changes().cloned().collect();
                if key.0.ends_with('/') {
                    request_id = worker.cancel();
                    folder = Some((
                        FolderPreview::new(changes),
                        Arc::new(app.review.comparison.clone()),
                    ));
                    app.begin_folder_preview();
                    folder_changed = true;
                } else if let Some(id) = app.request_picked_file(worker, repo, &key.0, options) {
                    folder = None;
                    request_id = id;
                } else {
                    folder = None;
                    request_id = worker.request_revisions(
                        repo,
                        &app.review.comparison,
                        &key.0,
                        changes,
                        options,
                        key.2.clone(),
                    );
                }
                app.rendering = folder.is_none();
                app.render_failed = false;
                if in_place {
                    app.rendering_rows = std::iter::once(0..diff.lines.len()).collect();
                } else {
                    app.rendering_rows.clear();
                    app.hunks.clear();
                    app.clear_file_headings();
                    diff = Text::default();
                }
                if !same_preview {
                    app.source_lines.clear();
                    app.revision_preview = None;
                }
                requested = Some(key);
            }
        } else if app.review.view.active.is_empty() {
            app.clear_diff_text_selection();
            folder = None;
            app.rendering = false;
            app.render_failed = false;
            app.rendering_rows.clear();
            app.hunks.clear();
            app.source_lines.clear();
            app.editor_requested = None;
            if requested.take().is_some() {
                request_id = worker.cancel();
                redraw = true;
            }
            diff = Text::raw(if app.has_picked_diff() && app.diff_changes().is_empty() {
                "The selected revisions have no file changes."
            } else if !app.has_picked_diff() && app.review.changes.is_empty() {
                "Comparison complete — the snapshots are identical"
            } else if app.review.view.unviewed_only
                && app.review.viewed.len() == app.review.changes.len()
            {
                "Review complete — every file has been viewed. Press u to show all files."
            } else {
                "0 files match the current filters. Press Esc to clear them."
            });
            diff_width = diff.width();
        }
        if redraw && let Some((folder, _)) = &mut folder {
            folder_changed |= folder.update_view(&app.review);
        }
        for result in worker.results.try_iter() {
            if result.id == request_id {
                app.rendering = false;
                if let Some((folder, _)) = &mut folder {
                    folder.finish(result.files);
                    folder_changed = true;
                } else {
                    app.revision_preview = result.revision_preview;
                    app.render_failed = result.files.is_err();
                    let preview = match result.files {
                        Ok(files) => DiffPreview::single_file(&files, app.revisions.is_some()),
                        Err(error) => DiffPreview::from_text(Text::raw(format!(
                            "Diff error\n\n{}",
                            ui::display_path(&error)
                        ))),
                    };
                    (diff, diff_width) = install_diff_preview(app, preview, diff_page);
                }
                redraw = true;
            }
        }
        if folder_changed && let Some((folder, _)) = &folder {
            let top = app.position().vertical;
            (diff, diff_width) = install_diff_preview(app, folder.assemble(), diff_page);
            app.restore_folder_top(diff.lines.len(), diff_page);
            app.dirty |= app.position().vertical != top;
        }
        redraw |= app.apply_hunk_navigation(diff_page, diff.lines.len());
        app.keep_diff_selection_visible(diff_page, diff.lines.len());
        if folder_changed {
            app.remember_folder_top();
        }
        if redraw
            && let Some((folder, comparison)) = &mut folder
            && let Some((_, options, _)) = &requested
        {
            let (viewport, cursor) = app.folder_render_priority(diff_page);
            let was_pending = folder.has_pending_request();
            if let Some((change, context)) =
                folder.request_next(&app.file_headings, viewport, cursor)
            {
                let options = RenderOptions {
                    context,
                    ..*options
                };
                request_id = app
                    .request_picked_file(worker, repo, &change.path, options)
                    .unwrap_or_else(|| worker.request_file(repo, comparison, change, options));
            } else if was_pending && !folder.has_pending_request() {
                request_id = worker.cancel();
            }
        }
        if app.waiting_for_preview() || !app.rendering_rows.is_empty() {
            let activity = (render_clock.elapsed().as_millis() / 100) as usize;
            redraw |= app.render_activity != activity;
            app.render_activity = activity;
        }
        for result in editor.results.try_iter() {
            app.message = match result {
                Ok(location) => format!(
                    "Opened {}:{}{}",
                    ui::display_path(&location.file.to_string_lossy()),
                    location.line,
                    if location.read_only {
                        " · read-only snapshot"
                    } else {
                        ""
                    }
                ),
                Err(error) => format!("Editor: {error}"),
            };
            redraw = true;
        }
        if let WorkspaceState::Starting(startup) = &mut workspace
            && let Some(result) = startup.take_finished()
        {
            match result {
                Ok(()) => {
                    app.message = format!("{} workspace is ready.", startup.label);
                    workspace = WorkspaceState::Idle;
                }
                Err(error) => {
                    app.message = format!(
                        "{}: {}",
                        startup.label,
                        ui::display_path(&format!("{error:#}"))
                    );
                    workspace = WorkspaceState::Failed;
                }
            }
            redraw = true;
        }
        if let Some(version) = updates.as_ref().and_then(UpdateCheck::take_available) {
            app.update_available = Some(version);
            redraw = true;
        }
        if redraw {
            if !app.rendering {
                app.update_horizontal_scroll_limit(diff_width, diff_viewport_width);
            }
            app.update_flash(panes.tree.height.saturating_sub(2) as usize);
            terminal.draw(|frame| ui::draw(frame, app, &diff))?;
            redraw = false;
        }
        let mut force_save = false;
        let poll_ms = if folder
            .as_ref()
            .is_some_and(|(folder, _)| folder.has_pending_request())
        {
            10
        } else {
            30
        };
        if event::poll(Duration::from_millis(poll_ms))? {
            match event::read()? {
                Event::Key(_) | Event::Paste(_) if app.quit => {}
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && (!app.network_busy || App::is_quit_key(key)) =>
                {
                    app.message.clear();
                    app.clear_diff_text_selection();
                    let previous_heatmap = app.review.view.tree_heatmap;
                    let picker_open = app.revision_picker_open();
                    let keys = if App::is_quit_key(key)
                        || app.searching
                        || app.flash.is_some()
                        || app.session_dialog.is_some()
                        || app.revision_dialog.is_some()
                        || picker_open
                        || app.comments_overview_open()
                        || app.comment_editor_active()
                        || app.restore.is_some()
                        || app.help
                    {
                        vec![key]
                    } else {
                        config.translate(key)
                    };
                    for key in keys {
                        let search = if app.focus == Focus::Diff
                            && app.session_dialog.is_none()
                            && app.revision_dialog.is_none()
                            && !picker_open
                            && app.restore.is_none()
                            && !app.comments_overview_open()
                            && !app.searching
                            && !app.help
                        {
                            match (key.code, key.modifiers) {
                                (KeyCode::Char('n'), KeyModifiers::NONE) => Some(true),
                                (KeyCode::Char('n'), KeyModifiers::ALT) => Some(false),
                                (KeyCode::Char('N'), KeyModifiers::NONE | KeyModifiers::SHIFT)
                                    if !app.in_folder_diff() =>
                                {
                                    Some(false)
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        let search_enter = app.focus == Focus::Diff
                            && !picker_open
                            && app.searching
                            && app.session_dialog.is_none()
                            && !app.comments_overview_open()
                            && key.code == KeyCode::Enter;
                        let input_page = if app.help {
                            ui::help_area(area).height.saturating_sub(2).max(1) as usize
                        } else if picker_open {
                            panes.revision_picker.height.max(1) as usize
                        } else if app.session_dialog.is_some() || app.comments_overview_open() {
                            ui::session_dialog_area(area)
                                .height
                                .saturating_sub(5)
                                .max(1) as usize
                        } else if matches!(
                            (key.code, key.modifiers),
                            (KeyCode::PageDown | KeyCode::PageUp, KeyModifiers::ALT)
                        ) {
                            tree_page
                        } else {
                            page
                        };
                        app.handle_key(key, input_page, diff.lines.len(), size.width);
                        force_save |= key.code == KeyCode::Char(' ')
                            && app.session_dialog.is_none()
                            && app.revision_dialog.is_none()
                            && !picker_open
                            && app.restore.is_none()
                            && !app.comment_editor_active()
                            && !app.comments_overview_open();
                        if let Some(forward) = search.or(search_enter.then_some(true)) {
                            app.search_diff(&diff, forward);
                        }
                    }
                    let heatmap = app.review.view.tree_heatmap;
                    if heatmap != previous_heatmap {
                        force_save = true;
                        if let Err(error) = store.save_tree_heatmap_preference(heatmap) {
                            app.message.push_str(&format!(" · {error:#}"));
                        }
                    }
                    redraw = true;
                }
                Event::Key(_) | Event::Paste(_) if app.network_busy => {
                    app.message = "Waiting for the current GitLab operation to finish…".into();
                    redraw = true;
                }
                Event::Resize(_, _) => {
                    app.clear_diff_text_selection();
                    redraw = true;
                }
                Event::Mouse(mouse)
                    if !app.quit
                        && !app.network_busy
                        && mouse.kind != event::MouseEventKind::Moved =>
                {
                    if let Some(text) = app.handle_mouse(mouse, &panes, &diff) {
                        app.message = match crossterm::execute!(
                            io::stdout(),
                            CopyToClipboard::to_clipboard_from(text.as_bytes())
                        ) {
                            Ok(()) => "Copied diff text.".into(),
                            Err(error) => format!("Clipboard: {error}"),
                        };
                    }
                    redraw = true;
                }
                Event::Paste(_) if app.revision_picker_open() => {}
                Event::Paste(text) => {
                    if let Some(dialog) = &mut app.revision_dialog {
                        dialog.paste(&text);
                        redraw = true;
                    } else if let Some(dialog) = &mut app.session_dialog {
                        dialog.paste(&text);
                        redraw = true;
                    } else if app.focus == Focus::Comments
                        && let Some(CommentDialog::Compose(draft)) = &mut app.comment_dialog
                    {
                        draft.insert(&text);
                        redraw = true;
                    } else if app.focus == Focus::Comments
                        && let Some(CommentDialog::Reply(draft)) = &mut app.comment_dialog
                    {
                        draft.insert(&text);
                        redraw = true;
                    } else if app.focus == Focus::Comments && app.submission_dialog.is_some() {
                        app.paste_submission_summary(&text);
                        redraw = true;
                    }
                }
                _ => {}
            }
        }
        if let Some(action) = RestoreState::take_confirmed(&mut app.restore) {
            match refresher
                .as_ref()
                .context("Restore requires a local review.")
                .and_then(|refresher| refresher.restore(action))
            {
                Ok(()) => {
                    app.restore = Some(RestoreState::Applying);
                }
                Err(error) => {
                    app.message = format!("Restore: {error:#}");
                }
            }
            redraw = true;
        }
        if std::mem::take(&mut app.copy_path_requested) {
            if app.review.view.active.is_empty() {
                app.message = "Select a file or directory to copy".into();
            } else {
                let path = repo.root.join(app.review.view.active.trim_end_matches('/'));
                let path = path.to_string_lossy();
                app.message = match crossterm::execute!(
                    io::stdout(),
                    CopyToClipboard::to_clipboard_from(path.as_bytes())
                ) {
                    Ok(()) => format!("Copied {}", ui::display_path(&path)),
                    Err(error) => format!("Clipboard: {error}"),
                };
            }
            redraw = true;
        }
        if let Some(action) = app.comment_action.take() {
            match action {
                CommentAction::Compose(target) => {
                    match CommentDraft::from_preview(
                        repo,
                        app.diff_comparison(),
                        app.diff_changes(),
                        &target,
                    ) {
                        Ok(draft) => app.compose_comment(draft),
                        Err(error) => app.message = format!("Comment: {error:#}"),
                    }
                }
                CommentAction::WriteTodo(id) => {
                    let result = app
                        .review
                        .comments
                        .iter()
                        .position(|comment| comment.id == id)
                        .context("Comment was removed")
                        .and_then(|index| {
                            match workspace {
                                WorkspaceState::Starting(_) => {
                                    anyhow::bail!("Wait until the workspace is ready.");
                                }
                                WorkspaceState::Failed => {
                                    anyhow::bail!(
                                        "Check the workspace after the startup failure and reopen the review before writing to source."
                                    );
                                }
                                WorkspaceState::Idle => {}
                            }
                            if app
                                .review
                                .gitlab
                                .as_ref()
                                .is_some_and(|gitlab| gitlab.external_workspace)
                            {
                                repo.verify_checkout(&app.review.comparison.head_id)?;
                            }
                            let receipt =
                                write_todo(repo, &app.review, &app.review.comments[index])?;
                            app.review.comments[index].updated_at = receipt.written_at;
                            app.review.comments[index].source_todo = Some(receipt);
                            Ok(())
                        });
                    app.message = match result {
                        Ok(()) => {
                            app.dirty = true;
                            app.comments_changed = true;
                            "TODO written to source; local comment retained".into()
                        }
                        Err(error) => format!("TODO: {error:#}"),
                    };
                }
            }
            redraw = true;
        }
        if let Some(action) = app.session_action.take() {
            match action {
                SessionAction::Open => match SessionDialog::load(store, &saved.id) {
                    Ok(dialog) => app.session_dialog = Some(dialog),
                    Err(error) => app.message = format!("Loading sessions failed: {error:#}"),
                },
                SessionAction::Close => app.session_dialog = None,
                SessionAction::Reload => {
                    let dialog = app.session_dialog.as_mut().expect("session dialog is open");
                    dialog.message = match dialog.reload(store) {
                        Ok(()) => "Sessions reloaded.".into(),
                        Err(error) => format!("Reload failed: {error:#}"),
                    };
                }
                SessionAction::Forget(ids) => {
                    app.session_dialog
                        .as_mut()
                        .expect("session dialog is open")
                        .forget(store, &ids);
                }
                SessionAction::Rename { id, name } => {
                    let result = if id == saved.id {
                        saved.review = app.review_for_save();
                        lock.rename(saved, &name).map(|()| {
                            app.session_label = saved.label();
                        })
                    } else {
                        store.rename(&id, &name).map(|_| ())
                    };
                    let dialog = app.session_dialog.as_mut().expect("session dialog is open");
                    dialog.message = match result {
                        Ok(()) => {
                            dialog.renaming = None;
                            match dialog.reload(store) {
                                Ok(()) => "Session renamed.".into(),
                                Err(error) => format!("Session renamed · Reload failed: {error:#}"),
                            }
                        }
                        Err(error) => format!("Rename failed: {error:#}"),
                    };
                }
            }
            redraw = true;
        }
        if let Some(dialog) = &mut app.revision_dialog
            && let Some(edit) = dialog.take_request()
            && let Err(error) = refresher
                .as_ref()
                .context("Changing revisions requires a local review.")
                .and_then(|worker| {
                    let objects = edit.working_tree.then(|| store.git_objects()).transpose()?;
                    worker.compare(edit.base, edit.head, edit.mode, objects)
                })
        {
            dialog.fail(format!("{error:#}"));
            redraw = true;
        }
        let mut gitlab_job = app.submission_action.take();
        if app.refresh {
            app.refresh = false;
            if app.review.gitlab.is_some() {
                gitlab_job = Some(GitLabJob::Refresh);
            } else if let Some(refresher) = &refresher {
                refresher.request();
            }
        }
        if let Some(job) = gitlab_job {
            let started = (|| -> Result<()> {
                saved.review = app.review_for_save();
                lock.save(saved)?;
                gitlab_worker.start(repo, saved.clone(), Arc::clone(lock), job)
            })();
            match started {
                Ok(()) => {
                    app.network_busy = true;
                    app.message = "Contacting GitLab…".into();
                }
                Err(error) => {
                    app.message = format!("GitLab: {error:#}");
                    if let Some(dialog) = &mut app.submission_dialog {
                        dialog.message = app.message.clone();
                    }
                }
            }
            redraw = true;
        }
        if let Some(target) = app.editor_requested
            && app.editor_preview_ready()
            && requested.as_ref().is_some_and(|key| {
                key.0 == app.review.view.active
                    && key.1.inline == app.review.view.inline
                    && (key.0.ends_with('/')
                        || key.1.context == app.review.view.diff_context_for(&key.0))
                    && key.2 == app.revision_range()
            })
        {
            app.editor_requested = None;
            let result = app
                .editor_location()
                .context("Select a file or mapped hunk to open in the editor")
                .and_then(|source| {
                    let change = app
                        .diff_changes()
                        .iter()
                        .find(|change| change.path == source.path)
                        .context("Selected file is no longer in the comparison")?;
                    let mode = if !matches!(workspace, WorkspaceState::Idle) {
                        EditorWorkspace::Snapshot
                    } else if app.review.gitlab.is_some() {
                        EditorWorkspace::Verified
                    } else {
                        EditorWorkspace::Current
                    };
                    editor.request_with_workspace(
                        repo,
                        app.diff_comparison(),
                        change,
                        source,
                        mode,
                        target,
                    )
                });
            app.message = match result {
                Ok(()) => "Opening editor…".into(),
                Err(error) => format!("Editor: {error:#}"),
            };
            redraw = true;
        }
        let mut reload_picker = false;
        let mut picked_file = None;
        if let Some(reply) = gitlab_worker.take_finished() {
            app.network_busy = false;
            picked_file = app.reset_picked_diff();
            reload_picker = true;
            let previous_preview: Vec<_> = app.preview_changes().cloned().collect();
            *saved = reply.saved;
            app.review = saved.review.clone();
            app.rebuild();
            let preview_changed = !previous_preview.iter().eq(app.preview_changes());
            if preview_changed {
                app.hunk_selection = None;
                app.line_selection = None;
                app.editor_requested = None;
                request_id = worker.cancel();
                requested = None;
            }
            match reply.result {
                Ok(GitLabOutcome::DiscussionsLoaded) => {
                    app.message = "GitLab comments reloaded · C browse comments".into();
                    if let Some(CommentDialog::Browse(list)) = &mut app.comment_dialog {
                        list.selection = 0;
                    }
                }
                Ok(GitLabOutcome::Refreshed {
                    invalidated,
                    checkout_error,
                }) => {
                    if let Some(dialog) = &mut app.submission_dialog {
                        dialog.preview = None;
                    }
                    app.clear_revision_filter();
                    let workspace = if app
                        .review
                        .gitlab
                        .as_ref()
                        .is_some_and(|gitlab| gitlab.external_workspace)
                    {
                        " · workspace unchanged"
                    } else {
                        ""
                    };
                    app.message = format!(
                        "MR snapshots refreshed{workspace} · {invalidated} viewed marks reset"
                    );
                    if let Some(error) = checkout_error {
                        app.message
                            .push_str(&format!(" · Workspace checkout: {error}"));
                    }
                    request_id = worker.cancel();
                    requested = None;
                }
                Ok(GitLabOutcome::Preview(preview)) => {
                    if let Some(dialog) = &mut app.submission_dialog {
                        dialog.preview = Some(preview);
                        dialog.message.clear();
                    }
                }
                Ok(GitLabOutcome::Published(message)) => {
                    app.submission_dialog = None;
                    app.message = message;
                }
                Err(error) => {
                    app.message = format!("GitLab: {error}");
                    if let Some(dialog) = &mut app.submission_dialog {
                        dialog.preview = None;
                        dialog.message = app.message.clone();
                    }
                }
            }
            app.dirty = true;
            force_save = true;
            redraw = true;
        }
        let restored = refresher
            .as_ref()
            .and_then(|worker| match worker.restores.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
                    if matches!(app.restore, Some(RestoreState::Applying)) =>
                {
                    Some(Err("The repository worker has stopped.".into()))
                }
                Err(_) => None,
            });
        let mut refresh_error = None;
        let refreshed: Vec<_> = refresher
            .as_ref()
            .map(|worker| worker.results.try_iter().collect())
            .unwrap_or_default();
        for result in refreshed {
            match result.snapshot {
                Ok((comparison, changes)) => {
                    if picked_file.is_none() {
                        picked_file = app.reset_picked_diff();
                    }
                    reload_picker = true;
                    app.clear_revision_filter();
                    let previous_preview: Vec<_> = app.preview_changes().cloned().collect();
                    let invalidated = app.review.reconcile(comparison, changes);
                    app.rebuild();
                    let action = if result.revised {
                        app.revision_dialog = None;
                        "Review revisions updated"
                    } else if result.manual {
                        "Snapshots refreshed"
                    } else {
                        "Changes reloaded"
                    };
                    if app.comment_dialog.is_none() {
                        app.message = format!("{action} · {invalidated} viewed marks reset");
                    }
                    let preview_changed = !previous_preview.iter().eq(app.preview_changes());
                    if preview_changed {
                        app.hunk_selection = None;
                        app.line_selection = None;
                        app.editor_requested = None;
                    }
                    if result.manual || preview_changed {
                        request_id = worker.cancel();
                        requested = None;
                    }
                    app.dirty = true;
                    force_save = true;
                }
                Err(error) if result.revised => {
                    if let Some(dialog) = &mut app.revision_dialog {
                        dialog.fail(error);
                    }
                }
                Err(error) => {
                    let action = if result.manual {
                        "Refresh failed"
                    } else {
                        "Auto-refresh failed"
                    };
                    app.message = format!("{action}: {error}");
                    refresh_error = Some(error);
                }
            }
            redraw = true;
        }
        if refresher.as_ref().is_some_and(RefreshWorker::has_stopped)
            && let Some(dialog) = &mut app.revision_dialog
            && dialog.pending
        {
            dialog.fail("The repository worker has stopped.".into());
            redraw = true;
        }
        if let Some(result) = restored {
            app.restore = None;
            app.message = match result {
                Ok(()) => match refresh_error {
                    Some(error) => format!("Restored changes, but the refresh failed: {error}"),
                    None if repo.backend == Backend::Git => {
                        "Restored changes in the working tree. The committed diff stays visible."
                            .into()
                    }
                    None => "Restored changes from the review base.".into(),
                },
                Err(error) => format!("Restore: {error}"),
            };
            redraw = true;
        }
        if app.update_revision_picker(repo, reload_picker, picked_file.as_deref())
            || picked_file.is_some()
        {
            request_id = worker.cancel();
            requested = None;
            redraw = true;
        }
        force_save |= std::mem::take(&mut app.comments_changed);
        if app.dirty
            && !app.network_busy
            && (force_save || app.quit || last_save.elapsed() >= Duration::from_millis(250))
        {
            saved.review = app.review_for_save();
            match lock.save(saved) {
                Ok(()) => {
                    app.dirty = false;
                }
                Err(error) => {
                    if app.quit {
                        return Err(error);
                    }
                    app.message = format!("Save failed; retrying: {error:#}");
                    redraw = true;
                }
            }
            last_save = Instant::now();
        }
    }
    Ok(())
}
