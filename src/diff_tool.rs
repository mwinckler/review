use std::{path::Path, process::Command};

use serde::Deserialize;

use crate::{command, renderer::RendererConfig};

pub(crate) fn preferred_command(directory: &Path) -> Option<Vec<String>> {
    jj_command(directory)
        .and_then(|args| usable_command(args, directory))
        .or_else(|| git_command(directory).and_then(|args| usable_command(args, directory)))
}

fn read_config(directory: &Path, program: &str, args: &[&str]) -> Option<String> {
    let result = Command::new(program)
        .current_dir(directory)
        .arg("--no-pager")
        .args(args)
        .output()
        .ok()?;
    result.status.success().then_some(())?;
    String::from_utf8(result.stdout).ok()
}

fn jj_config(directory: &Path) -> Option<toml::Table> {
    read_config(
        directory,
        "jj",
        &[
            "--color",
            "never",
            "--ignore-working-copy",
            "config",
            "list",
            "--user",
            "-T",
            concat!(
                r#"if(name == "ui.diff-formatter" || name.starts_with("merge-tools."), "#,
                r#"name ++ " = " ++ value ++ "\n")"#
            ),
        ],
    )?
    .parse()
    .ok()
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct JjTool {
    program: Option<String>,
    diff_args: Option<Vec<String>>,
}

fn jj_command(directory: &Path) -> Option<Vec<String>> {
    const VARIABLES: &[(&str, &str)] =
        &[("left", "{old}"), ("right", "{new}"), ("width", "{width}")];
    let config = jj_config(directory)?;
    let formatter = config.get("ui")?.get("diff-formatter")?;
    if formatter.is_array() {
        return adapt_command(formatter.clone().try_into().ok()?, VARIABLES);
    }
    let name = formatter.as_str()?;
    if name.is_empty() || name.starts_with(':') {
        return None;
    }
    let tool: JjTool = config
        .get("merge-tools")
        .and_then(|tools| tools.get(name))
        .map_or_else(|| Ok(JjTool::default()), |tool| tool.clone().try_into())
        .ok()?;
    if tool.diff_args.is_none()
        && let Some(command) = known_command(name, tool.program.as_deref())
    {
        return Some(command);
    }
    let program = tool.program.unwrap_or_else(|| name.to_owned());
    let args = tool
        .diff_args
        .unwrap_or_else(|| vec!["$left".into(), "$right".into()]);
    adapt_command(std::iter::once(program).chain(args).collect(), VARIABLES)
}

fn git_command(directory: &Path) -> Option<Vec<String>> {
    let get = |key: &str| {
        let value = read_config(
            directory,
            "git",
            &["config", "--global", "--includes", "--null", "--get", key],
        )?;
        value
            .strip_suffix('\0')
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let name = get("diff.tool")?;
    if let Some(script) = get(&format!("difftool.{name}.cmd")) {
        // Import a simple command line. A Git shell script may rely on shell semantics.
        if script.contains([';', '|', '&', '<', '>', '`', '\n']) {
            return None;
        }
        return adapt_command(
            shlex::split(&script)?,
            &[("LOCAL", "{old}"), ("REMOTE", "{new}")],
        );
    }
    let path = get(&format!("difftool.{name}.path"));
    known_command(&name, path.as_deref())
}

fn known_command(name: &str, program: Option<&str>) -> Option<Vec<String>> {
    let executable = program.unwrap_or(name);
    match name {
        "difft" | "difftastic" => {
            let mut command = RendererConfig::default().command;
            if let Some(program) = program {
                command[0] = program.into();
            }
            Some(command)
        }
        "diff" | "gdiff" => Some(
            [executable, "-u", "--", "{old}", "{new}"]
                .map(str::to_owned)
                .to_vec(),
        ),
        "delta" => Some([executable, "{old}", "{new}"].map(str::to_owned).to_vec()),
        _ => None,
    }
}

fn adapt_command(mut args: Vec<String>, variables: &[(&str, &str)]) -> Option<Vec<String>> {
    let (_, arguments) = args.split_first_mut()?;
    for argument in arguments {
        let (prefix, value) = match argument.split_once('=') {
            Some((key, value))
                if key.starts_with("--")
                    && key
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-') =>
            {
                (key, value)
            }
            _ => ("", argument.as_str()),
        };
        if let Some(variable) = value.strip_prefix('$') {
            let variable = variable
                .strip_prefix('{')
                .and_then(|name| name.strip_suffix('}'))
                .unwrap_or(variable);
            let (_, replacement) = variables.iter().find(|(name, _)| *name == variable)?;
            *argument = if prefix.is_empty() {
                (*replacement).into()
            } else {
                format!("{prefix}={replacement}")
            };
        } else if argument.contains('$') || argument.contains(['{', '}']) {
            return None;
        }
    }
    Some(args)
}

fn usable_command(mut args: Vec<String>, directory: &Path) -> Option<Vec<String>> {
    let program = args.first()?;
    let name = Path::new(program).file_name()?.to_str()?;
    const INTERACTIVE: &[&str] = &[
        "araxis",
        "bc",
        "bc3",
        "bc4",
        "code",
        "codium",
        "diffedit3",
        "diffedit3-ssh",
        "diffuse",
        "emerge",
        "gvim",
        "gvimdiff",
        "kdiff3",
        "kompare",
        "meld",
        "nvim",
        "nvimdiff",
        "opendiff",
        "p4merge",
        "smerge",
        "tkdiff",
        "vim",
        "vimdiff",
        "vscode",
        "vscodium",
        "xxdiff",
    ];
    if INTERACTIVE.contains(&name)
        || !["{old}", "{new}"]
            .iter()
            .all(|token| args.iter().skip(1).any(|arg| arg.ends_with(token)))
    {
        return None;
    }
    command::require(program, directory, None).ok()?;
    if name == "difft" {
        for (flag, value) in [
            ("--color", "always"),
            ("--width", "{width}"),
            ("--display", "{display}"),
        ] {
            if !args
                .iter()
                .skip(1)
                .take_while(|arg| *arg != "--")
                .any(|arg| arg.split_once('=').map_or(arg.as_str(), |(name, _)| name) == flag)
            {
                args.insert(1, format!("{flag}={value}"));
            }
        }
    }
    Some(args)
}
