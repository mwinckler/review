use std::{
    collections::HashMap,
    env, fs,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

use anyhow::{Result, ensure};
use serde::Deserialize;

use super::EditorLocation;
use crate::command;

#[derive(Deserialize)]
struct Window {
    address: String,
    pid: i32,
    mapped: bool,
    #[serde(rename = "focusHistoryID")]
    focus_history_id: i32,
}

pub(super) fn reuse(
    nvim: &str,
    directory: &Path,
    file: &str,
    location: &EditorLocation,
) -> Result<bool> {
    let Some((window_address, socket)) = last_focused_editor() else {
        return Ok(false);
    };
    let file = serde_json::to_string(file)?;
    let line = location.line;
    let read_only = u8::from(location.read_only);
    let expression = format!(
        concat!(
            r#"luaeval("(function() "#,
            "local buffer = vim.fn.bufadd(_A[1]); ",
            "vim.api.nvim_cmd({{cmd='buffer', args={{tostring(buffer)}}, mods={{hide=true}}}}, {{}}); ",
            "vim.bo.buflisted = true; ",
            "if _A[3] == 1 then vim.bo.readonly = true end; ",
            "local line = math.min(_A[2], vim.api.nvim_buf_line_count(0)); ",
            "vim.api.nvim_win_set_cursor(0, {{line, 0}}); ",
            r#"return 1 end)()", [{}, {}, {}])"#
        ),
        file, line, read_only
    );
    let opened = run(Command::new(nvim)
        .arg("--server")
        .arg(&socket)
        .args(["--remote-expr", &expression])
        .current_dir(directory))?;
    if !opened.status.success() && !socket.exists() {
        return Ok(false);
    }
    ensure!(
        opened.status.success() && opened.stdout.trim_ascii() == b"1",
        "Could not open the file in Neovim: {}",
        String::from_utf8_lossy(&opened.stderr).trim()
    );

    let address = format!("address:{window_address}");
    let focus = format!(r#"hl.dsp.focus({{ window = "{address}" }})"#);
    let dispatched =
        |output: Output| output.status.success() && output.stdout.trim_ascii() == b"ok";
    ensure!(
        run(Command::new("hyprctl").args(["dispatch", &focus])).is_ok_and(dispatched)
            || run(Command::new("hyprctl").args(["dispatch", "focuswindow", &address]))
                .is_ok_and(dispatched),
        "Opened the file in Neovim, but Hyprland could not focus its window."
    );
    Ok(true)
}

fn last_focused_editor() -> Option<(String, PathBuf)> {
    env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let sockets = fs::read_dir(env::var_os("XDG_RUNTIME_DIR")?).ok()?;
    let clients = run(Command::new("hyprctl").args(["-j", "clients"])).ok()?;
    if !clients.status.success() {
        return None;
    }
    let windows: Vec<Window> = serde_json::from_slice(&clients.stdout).ok()?;
    let mut by_window = HashMap::<i32, Vec<PathBuf>>::new();
    for entry in sockets.flatten() {
        if let Some(pid) = nvim_pid(&entry)
            && let Some(owner) = window_owner(pid, &windows)
        {
            by_window.entry(owner).or_default().push(entry.path());
        }
    }

    // With several windows per process or several editors per window, the
    // compositor's focus history cannot identify the editor to reuse.
    let window = windows
        .iter()
        .filter(|window| {
            window.mapped
                && window.focus_history_id >= 0
                && window.address.strip_prefix("0x").is_some_and(|hex| {
                    !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                && by_window
                    .get(&window.pid)
                    .is_some_and(|sockets| sockets.len() == 1)
                && windows
                    .iter()
                    .filter(|other| other.mapped && other.pid == window.pid)
                    .count()
                    == 1
        })
        .min_by_key(|window| window.focus_history_id)?;
    Some((
        window.address.clone(),
        by_window.remove(&window.pid)?.pop()?,
    ))
}

fn nvim_pid(entry: &fs::DirEntry) -> Option<i32> {
    // Neovim creates nvim.<pid>.<index> sockets in the runtime directory.
    let name = entry.file_name();
    let (pid, index) = name.to_str()?.strip_prefix("nvim.")?.split_once('.')?;
    index.parse::<u32>().ok()?;
    if !entry.file_type().ok()?.is_socket() {
        return None;
    }
    pid.parse().ok()
}

fn window_owner(mut pid: i32, windows: &[Window]) -> Option<i32> {
    while pid > 1 {
        if windows.iter().any(|window| window.pid == pid) {
            return Some(pid);
        }
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
        pid = parent.trim().parse().ok()?;
    }
    None
}

fn run(command: &mut Command) -> Result<Output> {
    command::output_with_timeout(command, None, Duration::from_secs(2), || false)
}
