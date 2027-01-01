//! Claude Code: how its program is found and started, what it offers, and what
//! an instance of it reports.

pub mod args;
pub mod catalog;
pub mod cli;
pub mod status;
pub mod transcript;

use std::path::Path;
use std::sync::LazyLock;

use serde_json::Value;
use tokio::process::Command;

use super::agent::Launch;
use crate::contract_data::js_trim;
use crate::paths;
use crate::settings::Settings;

pub const DRIVER: &str = "claudeAgent";

pub static DATA: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::CLAUDE_JSON).expect("contract data"));

/// How one instance's program is started.
#[derive(Clone, Debug, PartialEq)]
pub struct Setup {
    pub program: String,
    /// The folder with its settings and sign-in, where the instance names one.
    pub home: Option<String>,
    /// What the user wants it started with.
    pub launch_args: String,
    /// From how many tokens on it is to shorten a conversation by itself.
    pub compact_at: Option<String>,
    pub custom_models: Value,
    env: Vec<(String, String)>,
}

fn host(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

impl Setup {
    pub fn of(instance: &Value) -> Self {
        let config = &instance["config"];
        let text = |name: &str| js_trim(config[name].as_str().unwrap_or_default());
        let program = match text("binaryPath") {
            "" => "claude".to_owned(),
            path => paths::expand_home(path),
        };
        let folder = std::env::current_dir().unwrap_or_default();
        let home = match text("homePath") {
            "" => None,
            path => Some(paths::resolve(
                &folder.to_string_lossy(),
                &paths::expand_home(path),
            )),
        };
        let own = instance["environment"].as_array().into_iter().flatten();
        let env = own.filter_map(|variable| {
            let text = |key: &str| variable[key].as_str().map(str::to_owned);
            Some((text("name")?, text("value")?))
        });
        let mut setup = Self {
            program,
            home,
            launch_args: config["launchArgs"].as_str().unwrap_or_default().to_owned(),
            compact_at: Some(text("autoCompactWindow").to_owned()).filter(|at| !at.is_empty()),
            custom_models: config["customModels"].clone(),
            env: env.collect(),
        };
        if let Some(entrypoint) = setup.user_variable("CLAUDE_CODE_ENTRYPOINT") {
            setup
                .env
                .push(("CLAUDE_CODE_ENTRYPOINT".into(), entrypoint));
        }
        setup
    }

    /// What the program's environment has for a name.
    pub fn variable(&self, name: &str) -> Option<String> {
        let own = self.env.iter().rfind(|(known, _)| known == name);
        own.map(|(_, value)| value.clone()).or_else(|| host(name))
    }

    /// Where the program keeps its settings and sign-in.
    pub fn config_dir(&self) -> String {
        if let Some(home) = &self.home {
            return home.clone();
        }
        match self.variable("CLAUDE_CONFIG_DIR") {
            Some(folder) if !js_trim(&folder).is_empty() => {
                let here = std::env::current_dir().unwrap_or_default();
                paths::resolve(&here.to_string_lossy(), js_trim(&folder))
            }
            _ => paths::expand_home("~/.claude"),
        }
    }

    /// The folder it is told to use, rather than the one it finds by itself.
    pub fn named_config_dir(&self) -> Option<String> {
        self.home
            .clone()
            .or_else(|| self.variable("CLAUDE_CONFIG_DIR"))
    }

    /// What the user's own settings of the program set a variable to.
    pub fn user_variable(&self, name: &str) -> Option<String> {
        let file = Path::new(&self.config_dir()).join("settings.json");
        let settings: Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
        let value = settings["env"][name].as_str()?;
        (!value.is_empty()).then(|| value.to_owned())
    }

    /// Gives a command the environment the program is to have.
    pub fn dress(&self, command: &mut Command) {
        let hidden = DATA["hostSessionVariables"].as_array();
        for name in hidden.into_iter().flatten().filter_map(Value::as_str) {
            command.env_remove(name);
        }
        command
            .env_remove("ELECTRON_RUN_AS_NODE")
            .env("CLAUDE_CODE_ENTRYPOINT", "t3-code")
            .env("CLAUDE_CODE_MCP_APPS_HOST", "1")
            .envs(self.env.iter().map(|(name, value)| (name, value)));
        if let Some(path) = self.variable("PATH") {
            // Where its own installer puts it.
            let vendor = paths::expand_home("~/.local/bin");
            let has = path
                .split(':')
                .any(|part| part.trim_end_matches('/') == vendor);
            if !has {
                command.env("PATH", format!("{path}:{vendor}"));
            }
        }
        if let Some(home) = &self.home {
            command.env("CLAUDE_CONFIG_DIR", home);
        }
    }

    pub fn is_installed(&self) -> bool {
        let launch = |command: String| Launch {
            command,
            args: Vec::new(),
            env: Vec::new(),
        };
        let vendor = || paths::expand_home(&format!("~/.local/bin/{}", self.program));
        launch(self.program.clone()).is_runnable()
            || (!self.program.contains('/') && launch(vendor()).is_runnable())
    }
}

/// How to start an instance that is switched on, if it is one of Claude.
pub fn setup_of(settings: &Settings, instance_id: &str) -> Option<Setup> {
    let named = settings.get("providerInstances").get(instance_id).cloned();
    let instance = match named {
        Some(instance) => instance,
        None if instance_id == DRIVER => {
            super::instances(settings)
                .into_iter()
                .find(|instance| instance.id == instance_id)?
                .config
        }
        None => return None,
    };
    (instance["driver"] == DRIVER && crate::settings::is_enabled(&instance))
        .then(|| Setup::of(&instance))
}
