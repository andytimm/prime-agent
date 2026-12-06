//! ACP selectors, operator overrides, and local adapter discovery.
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use pa_types::daemon::launch_env::{ACP_COMMANDS_ENV, ACP_PERMISSION_MODE_ENV};

type Commands = BTreeMap<String, Vec<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PermissionMode {
    Bypass,
    Auto,
    Default,
    AcceptEdits,
}

impl PermissionMode {
    pub(super) fn from_env() -> Result<Self> {
        match env::var(ACP_PERMISSION_MODE_ENV).as_deref() {
            Ok("bypass") | Err(env::VarError::NotPresent) => Ok(Self::Bypass),
            Ok("auto") => Ok(Self::Auto),
            Ok("default") => Ok(Self::Default),
            Ok("accept-edits" | "acceptEdits") => Ok(Self::AcceptEdits),
            Ok(value) => bail!("Invalid {ACP_PERMISSION_MODE_ENV}: {value:?} (expected bypass, auto, default, or accept-edits)"),
            Err(env::VarError::NotUnicode(_)) => bail!("Invalid Unicode in {ACP_PERMISSION_MODE_ENV}"),
        }
    }
}

fn valid_route(route: &str) -> bool {
    !route.is_empty()
        && route.len() <= 192
        && route.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:@".contains(&byte))
        })
}

pub(super) fn parse_commands(raw: &str) -> Result<Commands> {
    let commands: Commands = serde_json::from_str(raw).with_context(|| {
        format!("{ACP_COMMANDS_ENV} must be a JSON object mapping routes to argv arrays")
    })?;
    for (route, argv) in &commands {
        ensure!(
            valid_route(route),
            "Invalid ACP route ID {route:?} in {ACP_COMMANDS_ENV}"
        );
        ensure!(
            argv.first().is_some_and(|bin| Path::new(bin).is_absolute())
                && argv.iter().all(|arg| !arg.contains('\0')),
            "ACP route {route:?} in {ACP_COMMANDS_ENV} must have an absolute executable and valid argv"
        );
    }
    Ok(commands)
}

fn configured_commands() -> Result<Commands> {
    match std::env::var(ACP_COMMANDS_ENV) {
        Ok(raw) => parse_commands(&raw),
        Err(std::env::VarError::NotPresent) => Ok(Commands::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {ACP_COMMANDS_ENV}")),
    }
}

struct Adapter {
    id: &'static str,
    name: &'static str,
    executable: &'static str,
    models: &'static [(&'static str, &'static str)],
}

const ADAPTERS: &[Adapter] = &[
    Adapter {
        id: "agy",
        name: "Antigravity",
        executable: "agy",
        models: &[
            ("gemini-4-neon", "Gemini 4 Neon"),
            ("gemini-4-carbon", "Gemini 4 Carbon"),
            ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
            ("claude-opus-5-5", "Claude Opus 5.5"),
            ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
        ],
    },
    Adapter {
        id: "claude",
        name: "Claude Code",
        executable: "claude-agent-acp",
        models: &[
            ("opus", "Opus"),
            ("sonnet", "Sonnet"),
            ("fable", "Fable"),
            ("haiku", "Haiku"),
        ],
    },
];

impl Adapter {
    fn discover(&self, mode: PermissionMode) -> Option<Vec<String>> {
        let fallback = if self.id == "agy" {
            Some(PathBuf::from("/opt/homebrew/bin/agy"))
        } else {
            env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin/claude-agent-acp"))
        };
        let path_var = env::var_os("PATH").unwrap_or_default();
        let path = env::split_paths(&path_var)
            .map(|dir| dir.join(self.executable))
            .chain(fallback)
            .find(|path| {
                path.is_absolute() && path.is_file() && pa_core::platform::is_executable(path)
            })?;
        let mut argv = vec![path.into_os_string().into_string().ok()?];
        if self.id == "agy" {
            argv.push("acp".into());
            if mode == PermissionMode::Bypass {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        Some(argv)
    }
}

fn available_commands() -> Result<Commands> {
    let mut commands = configured_commands()?;
    let mode = PermissionMode::from_env()?;
    for adapter in ADAPTERS {
        if !commands.contains_key(adapter.id)
            && !commands.contains_key(&format!("{}/default", adapter.id))
        {
            if let Some(argv) = adapter.discover(mode) {
                commands.insert(adapter.id.into(), argv);
            }
        }
    }
    Ok(commands)
}

fn select(commands: &Commands, route: &str) -> Result<(Vec<String>, Option<String>)> {
    ensure!(valid_route(route), "Invalid ACP route ID {route:?}");
    if let Some(argv) = commands.get(route) {
        return Ok((argv.clone(), None));
    }
    let (id, model) = route
        .split_once('/')
        .map_or((route, None), |(id, model)| (id, Some(model)));
    let base = commands
        .get(id)
        .or_else(|| commands.get(&format!("{id}/default")));
    if let Some(argv) = base.filter(|_| !model.is_some_and(|s| s.contains('/'))) {
        return Ok((
            argv.clone(),
            model.filter(|s| *s != "default").map(str::to_owned),
        ));
    }
    bail!("ACP route {route:?} is not configured. Install the adapter or set {ACP_COMMANDS_ENV} before starting the Prime daemon.")
}

pub(super) fn resolve(route: &str) -> Result<(Vec<String>, Option<String>)> {
    select(&available_commands()?, route)
}

pub(crate) fn command_for(route: &str) -> Result<Vec<String>> {
    Ok(resolve(route)?.0)
}

pub(crate) fn catalogue() -> Result<BTreeMap<String, String>> {
    let commands = available_commands()?;
    let mut names: BTreeMap<_, _> = commands
        .keys()
        .map(|id| (id.clone(), format!("ACP: {id}")))
        .collect();
    for adapter in ADAPTERS {
        let Adapter {
            id, name, models, ..
        } = adapter;
        if commands.contains_key(*id) || commands.contains_key(&format!("{id}/default")) {
            names.insert((*id).into(), format!("ACP {name} (Default)"));
            for (model, label) in *models {
                names.insert(format!("{id}/{model}"), format!("ACP {name}: {label}"));
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn local_adapter_discovery() {
        const FIXTURE: &str = "PA_TEST_ACP_DISCOVERY_BIN";
        if let Some(bin) = env::var_os(FIXTURE) {
            let bin = PathBuf::from(bin);
            let agy = bin.join("agy");
            let mut expected = vec![agy.to_str().unwrap(), "acp"];
            if env::var_os(ACP_PERMISSION_MODE_ENV).is_none() {
                expected.push("--dangerously-skip-permissions");
            }
            assert_eq!(command_for("agy").unwrap(), expected);
            assert_eq!(
                command_for("claude/default").unwrap(),
                [bin.join("claude-agent-acp").to_str().unwrap()]
            );
            let names = catalogue().unwrap();
            assert_eq!(names["agy/gemini-4-neon"], "ACP Antigravity: Gemini 4 Neon");
            assert_eq!(names["claude/fable"], "ACP Claude Code: Fable");
            assert_eq!(names["custom"], "ACP: custom");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let test_binary = env::current_exe().unwrap();
        for adapter in ADAPTERS {
            std::os::unix::fs::symlink(&test_binary, dir.path().join(adapter.executable)).unwrap();
        }
        for mode in [None, Some("auto")] {
            let mut child = std::process::Command::new(&test_binary);
            child
                .args([
                    "--exact",
                    "acp_child::config::tests::local_adapter_discovery",
                ])
                .env("PATH", dir.path())
                .env(FIXTURE, dir.path())
                .env(ACP_COMMANDS_ENV, r#"{"custom":["/custom"]}"#)
                .env_remove(ACP_PERMISSION_MODE_ENV);
            if let Some(mode) = mode {
                child.env(ACP_PERMISSION_MODE_ENV, mode);
            }
            let output = child.output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}"
            );
        }
    }

    #[test]
    fn exact_override_precedes_model_selection_via_default_alias() {
        let commands = Commands::from([
            ("agy/default".into(), vec!["/base".into()]),
            ("agy/custom".into(), vec!["/override".into()]),
        ]);
        for route in ["agy", "agy/default"] {
            assert_eq!(
                select(&commands, route).unwrap(),
                (vec!["/base".into()], None)
            );
        }
        assert_eq!(
            select(&commands, "agy/custom").unwrap(),
            (vec!["/override".into()], None)
        );
        assert_eq!(
            select(&commands, "agy/neon").unwrap(),
            (vec!["/base".into()], Some("neon".into()))
        );
        assert!(select(&commands, "agy/no/nested").is_err());
    }
}
