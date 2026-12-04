use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, ErrorKind, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;

use crate::{editor::EditorConfig, plugins::PluginConfig, renderer::RendererConfig};

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub renderer: RendererConfig,
    pub editor: EditorConfig,
    pub update_check: bool,
    pub auto_refresh: bool,
    pub keybindings: BTreeMap<String, String>,
    pub plugins: BTreeMap<String, PluginConfig>,
    #[serde(skip)]
    bindings: HashMap<(KeyCode, KeyModifiers), Vec<KeyEvent>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            renderer: RendererConfig::default(),
            editor: EditorConfig::default(),
            update_check: true,
            auto_refresh: true,
            keybindings: BTreeMap::new(),
            plugins: BTreeMap::new(),
            bindings: HashMap::new(),
        }
    }
}

impl Config {
    pub fn load_or_initialize(path: &Path, home: &Path) -> Result<Self> {
        match Self::load(path, true) {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == ErrorKind::NotFound) => {}
            result => return result,
        }
        let mut config = Self::default();
        let Some(command) = crate::diff_tool::preferred_command(home) else {
            return Ok(config);
        };
        let directory = path.parent().context("config path must have a parent")?;
        let settings = BTreeMap::from([("renderer", BTreeMap::from([("command", &command)]))]);
        let contents = toml::to_string_pretty(&settings)?;
        fs::create_dir_all(directory)
            .with_context(|| format!("creating config directory {}", directory.display()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(contents.as_bytes())?;
        match temporary.persist_noclobber(path) {
            Ok(_) => {
                config.renderer.command = command;
                Ok(config)
            }
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => Self::load(path, true),
            Err(error) => Err(error).with_context(|| format!("creating config {}", path.display())),
        }
    }

    pub fn load(path: &Path, required: bool) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if !required && error.kind() == ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading config {}", path.display()));
            }
        };
        let mut config: Self =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
        ensure!(
            config
                .renderer
                .command
                .first()
                .is_some_and(|program| !program.is_empty()),
            "renderer.command must contain an executable"
        );
        ensure!(
            config.renderer.timeout_ms > 0,
            "renderer.timeout_ms must be positive"
        );
        for (id, plugin) in &config.plugins {
            plugin
                .validate()
                .with_context(|| format!("invalid plugin configuration for {id:?}"))?;
        }
        for (source, action) in &config.keybindings {
            let source =
                parse_key(source).with_context(|| format!("invalid keybinding {source:?}"))?;
            let keys = action_keys(action)
                .with_context(|| format!("unknown keybinding action {action:?}"))?;
            config
                .bindings
                .entry(normalized(source))
                .or_insert_with(|| {
                    keys.iter()
                        .map(|key| parse_key(key).expect("builtin binding is valid"))
                        .collect()
                });
        }
        Ok(config)
    }

    pub fn translate(&self, key: KeyEvent) -> Vec<KeyEvent> {
        self.bindings
            .get(&normalized(key))
            .cloned()
            .unwrap_or_else(|| vec![key])
    }
}

fn normalized(key: KeyEvent) -> (KeyCode, KeyModifiers) {
    let (code, mut modifiers) = crate::input::normalize_diff_context_key(key);
    if matches!(code, KeyCode::Char(ch) if !matches!(ch, '+' | '-')) {
        modifiers.remove(KeyModifiers::SHIFT);
    }
    (code, modifiers)
}

fn parse_key(mut name: &str) -> Result<KeyEvent> {
    let mut modifiers = KeyModifiers::NONE;
    loop {
        if let Some(rest) = name.strip_prefix("Ctrl-") {
            modifiers.insert(KeyModifiers::CONTROL);
            name = rest;
        } else if let Some(rest) = name.strip_prefix("Alt-") {
            modifiers.insert(KeyModifiers::ALT);
            name = rest;
        } else if let Some(rest @ ("+" | "-" | "=")) = name.strip_prefix("Shift-") {
            modifiers.insert(KeyModifiers::SHIFT);
            name = rest;
        } else {
            break;
        }
    }
    let code = match name {
        "Space" => KeyCode::Char(' '),
        "Enter" => KeyCode::Enter,
        "Tab" => KeyCode::Tab,
        "BackTab" => KeyCode::BackTab,
        "Esc" => KeyCode::Esc,
        "Backspace" => KeyCode::Backspace,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        value => {
            let mut chars = value.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) if !ch.is_control() => KeyCode::Char(ch),
                _ => bail!("expected a character, named key, Ctrl-/Alt- key, or Shift-+/Shift--"),
            }
        }
    };
    Ok(KeyEvent::new(code, modifiers))
}

fn action_keys(action: &str) -> Option<&'static [&'static str]> {
    Some(match action {
        "up" => &["k"],
        "down" => &["j"],
        "left" => &["h"],
        "right" => &["l"],
        "focus_tree" => &["Ctrl-h", "Ctrl-h"],
        "focus_diff" => &["Ctrl-h", "Ctrl-h", "Ctrl-l"],
        "first" => &["g", "g"],
        "last" => &["G"],
        "page_down" => &["Ctrl-f"],
        "page_up" => &["Ctrl-b"],
        "page_tree_down" => &["Alt-PageDown"],
        "page_tree_up" => &["Alt-PageUp"],
        "half_page_down" => &["Ctrl-d"],
        "half_page_up" => &["Ctrl-u"],
        "next_file" => &["]", "f"],
        "previous_file" => &["[", "f"],
        "next_unviewed" => &["]", "u"],
        "previous_unviewed" => &["[", "u"],
        "next_hunk" => &["]", "h"],
        "previous_hunk" => &["[", "h"],
        "open_editor" => &["e"],
        "reuse_editor" => &["E"],
        "copy_path" => &["Y"],
        "restore" => &["D"],
        "add_comment" => &["c"],
        "edit_comment" => &["Alt-e"],
        "select_line" => &["Ctrl-h", "Ctrl-h", "Ctrl-l", "Enter"],
        "select_lines" => &["v"],
        "manage_comments" => &["C"],
        "toggle_comments" => &["t"],
        "expand_comment" => &["o"],
        "next_thread" => &["]", "c"],
        "previous_thread" => &["[", "c"],
        "submit_review" => &["Alt-p"],
        "toggle_viewed" => &["Space"],
        "toggle_unviewed" => &["u"],
        "toggle_tree_heatmap" => &["T"],
        "toggle_inline" => &["i"],
        "increase_diff_context" => &["+"],
        "decrease_diff_context" => &["-"],
        "increase_diff_context_by_ten" => &["Shift-+"],
        "decrease_diff_context_by_ten" => &["Shift--"],
        "toggle_fullscreen" => &["z"],
        "search" => &["/"],
        "flash" => &["s"],
        "manage_sessions" => &["S"],
        "edit_revisions" => &["B"],
        "pick_revisions" => &["V"],
        "next_match" => &["n"],
        "previous_match" => &["Alt-n"],
        "cursor_back" => &["Ctrl-o"],
        "cursor_forward" => &["Ctrl-i"],
        "refresh" => &["r"],
        "clear_filters" => &["Esc"],
        "help" => &["?"],
        "quit" => &["q"],
        _ => {
            return None;
        }
    })
}
