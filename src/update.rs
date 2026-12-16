use std::{
    collections::HashMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{command, hex, ui};

const UPSTREAM: &str = env!("CARGO_PKG_REPOSITORY");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(5);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_BINARY_SIZE: usize = 32 * 1024 * 1024;
const BINARY_ASSET: &str = "review-x86_64-unknown-linux-musl";
const RELEASE_BINARY: bool = option_env!("REVIEW_RELEASE_BINARY").is_some();

pub enum InstallMethod {
    Ask,
    Binary,
    Source,
}

pub fn run(check: bool, notes: bool, method: InstallMethod) -> Result<()> {
    let Some(latest) = latest_release(&|| false)? else {
        println!("No stable releases are published. You are running Review {CURRENT}.");
        return Ok(());
    };
    if notes {
        return show_notes(&latest);
    }
    if !is_newer(&latest) {
        println!("Review {CURRENT} is up to date. The latest stable release is {latest}.");
        return Ok(());
    }
    if check {
        println!("Review {CURRENT} is installed. Run `review update` to install {latest}.");
        println!("Run `review update --notes` to read the release notes.");
        return Ok(());
    }

    let root = cargo_root().with_context(|| {
        format!(
            "Could not verify a Cargo install for this executable. Use your package manager \
             to upgrade a packaged copy, or install Review separately with \
             `cargo install --locked --git {UPSTREAM} --tag v{latest} review`."
        )
    })?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".review-update.lock"))?;
    FileExt::try_lock_exclusive(&lock)
        .context("Could not lock this Review installation for updating.")?;
    let asset = match method {
        InstallMethod::Binary => Some(binary_asset(&latest)?),
        InstallMethod::Ask if io::stdin().is_terminal() && io::stderr().is_terminal() => {
            match binary_asset(&latest) {
                Ok(asset) => match choose_install_method(&latest)? {
                    Some(InstallMethod::Binary) => Some(asset),
                    Some(_) => None,
                    None => {
                        println!("Update canceled.");
                        return Ok(());
                    }
                },
                Err(error) => {
                    eprintln!(
                        "Prebuilt update unavailable: {error:#}\nBuilding from source instead."
                    );
                    None
                }
            }
        }
        _ => None,
    };
    eprintln!("Updating Review from {CURRENT} to {latest}…");
    if let Some(asset) = asset {
        install_binary(&root, &latest, &asset)?;
    } else {
        install_source(&root, &latest)?;
    }
    println!("Updated Review to {latest}.");
    Ok(())
}

fn choose_install_method(version: &Version) -> Result<Option<InstallMethod>> {
    loop {
        eprint!("Install Review {version} from a prebuilt binary or build from source? [B/s/q] ");
        io::stderr().flush()?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "" | "b" | "binary" => return Ok(Some(InstallMethod::Binary)),
            "s" | "source" => return Ok(Some(InstallMethod::Source)),
            "q" | "quit" => return Ok(None),
            _ => eprintln!("Enter b for binary, s for source, or q to cancel."),
        }
    }
}

fn install_source(root: &Path, latest: &Version) -> Result<()> {
    let directory = tempfile::tempdir().context("creating a directory for the Cargo update")?;
    let tag = format!("v{latest}");
    let use_mise = command::require("mise", directory.path(), None).is_ok();
    let mut install = if use_mise {
        checkout_release(directory.path(), &tag)?;
        let mut mise = Command::new("mise");
        mise.args(["exec", "--", "cargo"]);
        mise
    } else {
        Command::new("cargo")
    };
    install
        .current_dir(directory.path())
        .args(["install", "--locked", "--root"])
        .arg(root);
    if use_mise {
        install.args(["--path", "."]);
    } else {
        install.args(["--git", UPSTREAM, "--tag", &tag, "review"]);
    }
    // Cargo still records the last source installation after a binary update.
    if RELEASE_BINARY {
        install.arg("--force");
    }
    let status = command::launch(&mut install, None, Command::status)?;
    let launcher = if use_mise { "mise" } else { "Cargo" };
    ensure!(
        status.success(),
        "{launcher} could not update Review ({status})."
    );
    Ok(())
}

fn checkout_release(directory: &Path, tag: &str) -> Result<()> {
    let reference = format!("refs/tags/{tag}");
    for args in [
        ["init", "--quiet", "--template="].as_slice(),
        [
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            UPSTREAM,
            &reference,
        ]
        .as_slice(),
        ["checkout", "--quiet", "--detach", "FETCH_HEAD"].as_slice(),
    ] {
        let status = command::launch(
            upstream_git(directory)
                .args(["-c", "core.hooksPath=.git/no-hooks"])
                .args(args),
            None,
            Command::status,
        )?;
        ensure!(
            status.success(),
            "Could not check out Review {tag}: git {} exited with {status}.",
            args[0]
        );
    }
    Ok(())
}

fn show_notes(version: &Version) -> Result<()> {
    let repository = UPSTREAM.trim_end_matches(".git");
    let web = format!("{repository}/releases/tag/v{version}");
    let body = fetch_release(version)
        .and_then(|release| {
            release
                .body
                .filter(|body| !body.trim().is_empty())
                .context("GitHub returned an empty release description.")
        })
        .with_context(|| format!("Could not show the notes for Review {version}. See {web}."))?;
    println!("Release notes for Review {version}: {web}\n");
    for line in body.trim().lines() {
        println!("{}", ui::display_path(line));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Release {
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    size: usize,
    state: String,
    digest: Option<String>,
}

fn fetch_release(version: &Version) -> Result<Release> {
    let slug = UPSTREAM
        .trim_end_matches(".git")
        .strip_prefix("https://github.com/")
        .context("Expected a GitHub repository URL.")?;
    let api = format!("https://api.github.com/repos/{slug}/releases/tags/v{version}");
    let bytes = fetch(
        &api,
        &["--header", "Accept: application/vnd.github+json"],
        TIMEOUT,
    )?;
    serde_json::from_slice(&bytes).context("Reading GitHub release information")
}

fn fetch(url: &str, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    let output = command::output_with_timeout(
        Command::new("curl")
            .args([
                "--disable",
                "--fail",
                "--silent",
                "--show-error",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-time",
                &timeout.as_secs().to_string(),
                "--url",
                url,
            ])
            .args(args),
        None,
        timeout,
        || false,
    )?;
    ensure!(
        output.status.success(),
        "GitHub's release request failed ({}): {}",
        output.status,
        ui::display_path(String::from_utf8_lossy(&output.stderr).trim())
    );
    Ok(output.stdout)
}

fn binary_asset(version: &Version) -> Result<ReleaseAsset> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "Prebuilt Review releases require x86-64 Linux."
    );
    fetch_release(version)?
        .assets
        .into_iter()
        .find(|asset| {
            asset.name == BINARY_ASSET
                && asset.state == "uploaded"
                && (1..=MAX_BINARY_SIZE).contains(&asset.size)
                && asset
                    .digest
                    .as_deref()
                    .and_then(|digest| digest.strip_prefix("sha256:"))
                    .is_some_and(|digest| {
                        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
        })
        .with_context(|| format!("Review {version} has no verified prebuilt Linux binary."))
}

fn install_binary(root: &Path, version: &Version, asset: &ReleaseAsset) -> Result<()> {
    let repository = UPSTREAM.trim_end_matches(".git");
    let url = format!("{repository}/releases/download/v{version}/{BINARY_ASSET}");
    let bytes = fetch(
        &url,
        &["--location", "--max-filesize", &asset.size.to_string()],
        DOWNLOAD_TIMEOUT,
    )
    .context("Downloading the prebuilt Review binary")?;
    ensure!(
        bytes.len() == asset.size,
        "The downloaded Review binary size does not match the release asset."
    );
    let digest = format!("sha256:{}", hex::encode(&Sha256::digest(&bytes)));
    ensure!(
        asset
            .digest
            .as_deref()
            .is_some_and(|expected| expected.eq_ignore_ascii_case(&digest)),
        "The downloaded Review binary failed SHA-256 verification."
    );

    let bin = root.join("bin");
    let mut staged = tempfile::NamedTempFile::new_in(&bin)?;
    staged.write_all(&bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    staged.as_file().sync_all()?;
    let staged = staged.into_temp_path();
    let probe = command::output_with_timeout(
        Command::new(&staged).arg("--version").current_dir(&bin),
        None,
        TIMEOUT,
        || false,
    )
    .context("Could not run the downloaded Review binary. Use `review update --source`.")?;
    ensure!(
        probe.status.success()
            && String::from_utf8_lossy(&probe.stdout).trim() == format!("review {version}"),
        "The downloaded binary could not run as Review {version}. Use `review update --source`."
    );
    staged
        .persist(bin.join("review"))
        .context("Replacing the installed Review binary")?;
    Ok(())
}

fn stable_version(value: &str) -> Option<Version> {
    let version = Version::parse(value).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn is_newer(version: &Version) -> bool {
    let current = Version::parse(CURRENT).expect("Cargo supplies a semantic version");
    version.cmp_precedence(&current).is_gt()
}

fn upstream_git(directory: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(directory);
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_SHALLOW_FILE",
    ] {
        git.env_remove(variable);
    }
    git
}

fn latest_release(cancelled: &impl Fn() -> bool) -> Result<Option<Version>> {
    let directory = tempfile::tempdir().context("creating a directory for the release check")?;
    let output = command::output_with_timeout(
        upstream_git(directory.path())
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "core.askPass=",
                "-c",
                "credential.helper=",
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=5",
                "ls-remote",
                "--tags",
                "--refs",
                UPSTREAM,
                "refs/tags/v*",
            ]),
        None,
        TIMEOUT,
        cancelled,
    )
    .context("Checking Review releases")?;
    ensure!(
        output.status.success(),
        "Could not check Review releases ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (_, reference) = line.split_once('\t')?;
            stable_version(reference.strip_prefix("refs/tags/v")?)
        })
        .max())
}

#[derive(Deserialize)]
struct CargoMetadata {
    installs: HashMap<String, CargoInstall>,
}

#[derive(Deserialize)]
struct CargoInstall {
    bins: Vec<String>,
}

fn cargo_root() -> Result<PathBuf> {
    let executable = env::current_exe()?.canonicalize()?;
    let name = format!("review{}", env::consts::EXE_SUFFIX);
    let bin = executable.parent().context("Missing bin directory.")?;
    ensure!(
        executable.ends_with(Path::new("bin").join(&name)),
        "The running executable is not named bin/{name}."
    );
    let root = bin.parent().context("Missing Cargo install root.")?;
    let metadata: CargoMetadata = serde_json::from_reader(File::open(root.join(".crates2.json"))?)?;
    ensure!(
        metadata.installs.iter().any(|(id, install)| {
            let installed = id
                .strip_prefix("review ")
                .and_then(|id| id.split_once(" ("));
            installed.is_some_and(|(version, _)| version == CURRENT || RELEASE_BINARY)
                && install.bins.contains(&name)
        }),
        "Cargo has no matching install record for Review {CURRENT}."
    );
    Ok(root.to_path_buf())
}

pub struct UpdateCheck {
    results: Receiver<Version>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl UpdateCheck {
    pub fn start() -> Option<Self> {
        let directory = directories::BaseDirs::new()?.cache_dir().join("review");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (sender, results) = mpsc::channel();
        let thread = thread::Builder::new()
            .spawn(move || {
                if let Ok(Some(version)) =
                    cached_release(&directory, &|| stopped.load(Ordering::Relaxed))
                    && is_newer(&version)
                {
                    let _ = sender.send(version);
                }
            })
            .ok()?;
        Some(Self {
            results,
            stop,
            thread: Some(thread),
        })
    }

    pub fn take_available(&self) -> Option<Version> {
        self.results.try_recv().ok()
    }
}

impl Drop for UpdateCheck {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Cache {
    latest: Option<String>,
}

fn read_cache(path: &Path) -> Option<Cache> {
    let file = File::open(path).ok()?;
    let age = file.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    if age >= MAX_AGE {
        return None;
    }
    serde_json::from_reader(file).ok()
}

fn write_cache(path: &Path, directory: &Path, version: Option<&Version>) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(
        file.as_file_mut(),
        &Cache {
            latest: version.map(ToString::to_string),
        },
    )?;
    file.persist(path)?;
    Ok(())
}

fn cached_release(directory: &Path, cancelled: &impl Fn() -> bool) -> Result<Option<Version>> {
    let cache = directory.join("update.json");
    if let Some(found) = read_cache(&cache) {
        return Ok(found.latest.as_deref().and_then(stable_version));
    }
    fs::create_dir_all(directory)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("update.lock"))?;
    lock.try_lock_exclusive()?;
    if let Some(found) = read_cache(&cache) {
        return Ok(found.latest.as_deref().and_then(stable_version));
    }
    if cancelled() {
        return Ok(None);
    }
    // Count failed and interrupted checks so opening another review stays offline for a day.
    write_cache(&cache, directory, None)?;
    let found = latest_release(cancelled)?;
    let _ = write_cache(&cache, directory, found.as_ref());
    Ok(found)
}
