//! What this server tells a client about itself: the public descriptor, and
//! the configuration a signed-in client loads on startup.
//!
//! Both say only what this server can really do. A capability or feature flag
//! is added here when the feature behind it is ported, never before, so a
//! client hides what would not work instead of offering it and failing.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock};

use serde_json::{Map, Value, json};

use crate::auth::http::AuthDescriptor;
use crate::auth::{now_millis, to_iso};
use crate::commands::managed::ScratchRoot;
use crate::keybindings::KeybindingsStore;
use crate::providers::Registry;
use crate::settings::{Settings, SettingsClient, SettingsStore};
use crate::ws::{MAX_ACK_WINDOW, ORCHESTRATION_PROTOCOL_VERSION};

/// The upstream release whose wire contract this server speaks. Clients read
/// it to decide which shapes to expect, so it names the contract, not this
/// program's own version.
static UPSTREAM_VERSION: LazyLock<String> = LazyLock::new(|| {
    let upstream: Value = serde_json::from_str(contract::UPSTREAM_JSON).expect("contract data");
    upstream["serverVersion"]
        .as_str()
        .expect("a version")
        .to_owned()
});

pub struct Environment {
    state_dir: PathBuf,
    cwd: PathBuf,
    environment_id: String,
    /// The machine's name, asked of the OS once at startup.
    machine_label: String,
    auth: AuthDescriptor,
    scratch: ScratchRoot,
    pub settings: Arc<SettingsStore>,
    pub keybindings: Arc<KeybindingsStore>,
    pub providers: Arc<Registry>,
}

impl Environment {
    pub fn new(
        state_dir: PathBuf,
        environment_id: String,
        auth: AuthDescriptor,
        settings: Arc<SettingsStore>,
        keybindings: Arc<KeybindingsStore>,
    ) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        let machine_label = machine_label(&cwd);
        Self {
            scratch: ScratchRoot::of(&state_dir),
            state_dir,
            environment_id,
            machine_label,
            auth,
            providers: Arc::new(Registry::new(cwd.clone(), settings.clone())),
            cwd,
            settings,
            keybindings,
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The folder the server was started in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The public descriptor, also served without sign-in so a client can
    /// tell which environment it reached.
    pub fn descriptor(&self) -> Value {
        self.descriptor_with(&self.settings.get_or_careful())
    }

    /// The environment's name: the one set in settings, or else the machine's.
    pub fn label(&self, settings: &Settings) -> String {
        match settings.get("environmentName").as_str().map(str::trim) {
            None | Some("") => self.machine_label.clone(),
            Some(name) => name.to_owned(),
        }
    }

    fn descriptor_with(&self, settings: &Settings) -> Value {
        let mut descriptor = Map::new();
        descriptor.insert(
            "environmentId".into(),
            Value::from(self.environment_id.as_str()),
        );
        descriptor.insert("label".into(), self.label(settings).into());
        descriptor.insert(
            "platform".into(),
            json!({ "os": platform_os(), "arch": platform_arch() }),
        );
        descriptor.insert(
            "serverVersion".into(),
            Value::from(UPSTREAM_VERSION.as_str()),
        );
        descriptor.insert(
            "orchestrationProtocolVersion".into(),
            Value::from(ORCHESTRATION_PROTOCOL_VERSION),
        );
        if let Some(migration) = database_migration(&self.state_dir) {
            descriptor.insert("databaseMigration".into(), Value::from(migration));
        }
        descriptor.insert(
            "capabilities".into(),
            json!({
                "repositoryIdentity": true,
                "connectionProbe": true,
                "accessTokenRenewal": true,
                "sessionKeyPairing": true,
                "threadStop": true,
                "wsAckWindow": MAX_ACK_WINDOW,
            }),
        );
        Value::Object(descriptor)
    }

    /// `server.getConfig`. Fields for parts of the server not ported yet are
    /// empty where the contract requires them and absent where it does not.
    pub fn config(&self, client: SettingsClient) -> Value {
        let settings = self.settings.get_or_careful();
        let keybindings = self.keybindings.get();
        let mut config = Map::new();
        config.insert("environment".into(), self.descriptor_with(&settings));
        config.insert(
            "auth".into(),
            serde_json::to_value(&self.auth).expect("plain data"),
        );
        config.insert("cwd".into(), path_value(&self.cwd));
        if let Some(hostname) = gethostname::gethostname().to_str() {
            config.insert("hostname".into(), Value::from(hostname));
        }
        if let Some(home) = std::env::home_dir() {
            config.insert("homeDirectory".into(), path_value(&home));
        }
        config.insert(
            "keybindingsConfigPath".into(),
            path_value(self.keybindings.path()),
        );
        config.insert("keybindings".into(), keybindings.rules.clone().into());
        config.insert("issues".into(), keybindings.issues.clone().into());
        config.insert("providers".into(), (*self.providers.get()).clone().into());
        // Nothing can open an editor yet.
        config.insert("availableEditors".into(), json!([]));
        config.insert(
            "observability".into(),
            json!({
                "logsDirectoryPath": path_value(&self.state_dir.join("logs")),
                "localTracingEnabled": false,
                "otlpTracesEnabled": false,
                "otlpMetricsEnabled": false,
                "otlpLogsEnabled": false,
            }),
        );
        config.insert("settings".into(), settings.for_client(client));
        // `orchestration.subscribeShell` says when a client is up to date.
        config.insert("shellResumeCompletionMarker".into(), Value::from(true));
        if let Ok(root) = self.scratch.get() {
            config.insert("scratchWorkspaceRoot".into(), Value::from(root));
        }
        config.insert("serverTime".into(), Value::from(to_iso(now_millis())));
        Value::Object(config)
    }
}

fn path_value(path: &Path) -> Value {
    Value::from(path.to_string_lossy().into_owned())
}

fn platform_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        _ => "unknown",
    }
}

fn platform_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    }
}

/// The migration the state database is at, when it can be read.
fn database_migration(state_dir: &Path) -> Option<i64> {
    let database = crate::shell::open_to_read(&state_dir.join("statev2.sqlite")).ok()?;
    database
        .query_row(
            "SELECT max(migration_id) FROM effect_sql_migrations",
            [],
            |row| row.get(0),
        )
        .ok()?
}

fn normalize(label: &str) -> Option<String> {
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

/// A name for this machine: an override, the name its owner gave it, its
/// hostname, or the folder the server runs in.
fn machine_label(cwd: &Path) -> String {
    if let Ok(label) = std::env::var("T3CODE_ENVIRONMENT_LABEL") {
        return label;
    }
    friendly_host_label()
        .or_else(|| normalize(&gethostname::gethostname().to_string_lossy()))
        .or_else(|| normalize(&cwd.file_name()?.to_string_lossy()))
        .unwrap_or_else(|| "T3 environment".into())
}

fn friendly_host_label() -> Option<String> {
    match std::env::consts::OS {
        "macos" => {
            let output = Command::new("scutil")
                .args(["--get", "ComputerName"])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| normalize(&String::from_utf8_lossy(&output.stdout)))?
        }
        "linux" => pretty_hostname(&std::fs::read_to_string("/etc/machine-info").ok()?),
        _ => None,
    }
}

/// `PRETTY_HOSTNAME` from systemd's `/etc/machine-info`.
fn pretty_hostname(machine_info: &str) -> Option<String> {
    let value = machine_info.lines().find_map(|line| {
        let line = line.trim();
        (!line.starts_with('#')).then(|| line.strip_prefix("PRETTY_HOSTNAME="))?
    })?;
    let value = value.trim();
    let quoted =
        |quote: char| (value.len() >= 2).then(|| value.strip_prefix(quote)?.strip_suffix(quote))?;
    if let Some(inner) = quoted('"') {
        // systemd escapes ", \, ` and $ inside double quotes.
        let mut unescaped = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            match chars.peek() {
                Some(&next) if c == '\\' && "\"\\`$".contains(next) => {
                    unescaped.push(next);
                    chars.next();
                }
                _ => unescaped.push(c),
            }
        }
        return normalize(&unescaped);
    }
    normalize(quoted('\'').unwrap_or(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::http::{AuthConfig, ServerMode};
    use crate::ownership::Ownership;

    fn environment(state_dir: &Path) -> Environment {
        let config = AuthConfig {
            state_dir: state_dir.to_owned(),
            mode: ServerMode::Web,
            port: 13773,
            host: None,
            environment_id: "env-1".into(),
            dev_origin: None,
            extra_allowed_origins: vec![],
            dev_token: None,
        };
        let owner = Arc::new(Ownership::of(state_dir));
        let settings = Arc::new(SettingsStore::open(state_dir, owner.clone()).unwrap());
        Environment {
            scratch: ScratchRoot::of(state_dir),
            providers: Arc::new(Registry::new("/work/project".into(), settings.clone())),
            settings,
            keybindings: Arc::new(KeybindingsStore::new(state_dir, owner)),
            state_dir: state_dir.to_owned(),
            cwd: "/work/project".into(),
            environment_id: "env-1".into(),
            machine_label: "Test Machine".into(),
            auth: crate::auth::http::descriptor(&config),
        }
    }

    #[test]
    fn the_descriptor_claims_only_what_is_ported() {
        let state = tempfile::tempdir().unwrap();
        let descriptor = environment(state.path()).descriptor();
        assert_eq!(descriptor["environmentId"], "env-1");
        assert_eq!(descriptor["label"], "Test Machine");
        assert_eq!(descriptor["orchestrationProtocolVersion"], 2);
        assert_eq!(
            descriptor["capabilities"],
            json!({
                "repositoryIdentity": true,
                "connectionProbe": true,
                "accessTokenRenewal": true,
                "sessionKeyPairing": true,
                "threadStop": true,
                "wsAckWindow": 4,
            })
        );
        // No database yet, so no migration is claimed.
        assert!(descriptor.get("databaseMigration").is_none());
    }

    #[test]
    fn a_name_in_settings_renames_the_environment() {
        let state = tempfile::tempdir().unwrap();
        std::fs::write(
            state.path().join("settings.json"),
            r#"{"environmentName": " Studio "}"#,
        )
        .unwrap();
        assert_eq!(environment(state.path()).descriptor()["label"], "Studio");
    }

    #[test]
    fn config_has_every_field_the_contract_requires() {
        let state = tempfile::tempdir().unwrap();
        let config = environment(state.path()).config(SettingsClient::default());
        for required in [
            "environment",
            "auth",
            "cwd",
            "keybindingsConfigPath",
            "keybindings",
            "issues",
            "providers",
            "availableEditors",
            "observability",
            "settings",
        ] {
            assert!(config.get(required).is_some(), "{required}");
        }
        for required in [
            "logsDirectoryPath",
            "localTracingEnabled",
            "otlpTracesEnabled",
            "otlpMetricsEnabled",
        ] {
            assert!(
                config["observability"].get(required).is_some(),
                "{required}"
            );
        }
        assert_eq!(config["cwd"], "/work/project");
        assert_eq!(config["providers"], json!([]));
        assert!(config["keybindings"].as_array().unwrap().len() > 50);
        // Features not ported are not announced.
        assert!(config.get("threadFind").is_none());
    }

    #[test]
    fn pretty_hostnames_are_unquoted() {
        assert_eq!(
            pretty_hostname("# c\nPRETTY_HOSTNAME=\"Dev\\\"s \\$box\"\n").as_deref(),
            Some("Dev\"s $box")
        );
        assert_eq!(
            pretty_hostname("PRETTY_HOSTNAME='lab'").as_deref(),
            Some("lab")
        );
        assert_eq!(
            pretty_hostname("PRETTY_HOSTNAME=plain").as_deref(),
            Some("plain")
        );
        assert_eq!(pretty_hostname("ICON_NAME=computer"), None);
    }
}
