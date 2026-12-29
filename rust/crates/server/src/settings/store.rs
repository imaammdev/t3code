//! The settings in force, and the one way to change them. The file, the secret
//! store and what clients are told change together, one change at a time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::file::{self, Skipped};
use super::patch::{self, derive_legacy_overrides, idle_compaction, object, set_idle_compaction};
use super::secrets::{self, Action, Change, Kept};
use super::{
    DEFAULTS, Document, Settings, client, codec, field, mcp_secrets, migrations, providers,
};
use crate::auth::secrets::SecretStore;
use crate::ownership::Ownership;
use crate::{atomic_file, watch};

/// Changes a slow client may fall behind by before it is sent the latest alone.
const BACKLOG: usize = 64;

/// Why the settings could not be read or changed, for the client that asked.
#[derive(Debug)]
pub struct SettingsError {
    path: Box<str>,
    operation: &'static str,
    /// The provider, and its environment variable.
    instance: Option<String>,
    variable: Option<String>,
    /// The name and message of the error behind this one.
    cause: Option<(&'static str, Box<str>)>,
}

impl SettingsError {
    fn because(path: &Path, operation: &'static str, name: &'static str, message: &str) -> Self {
        Self {
            path: path.to_string_lossy().into(),
            operation,
            instance: None,
            variable: None,
            cause: Some((name, message.into())),
        }
    }

    fn io(path: &Path, operation: &'static str, error: &std::io::Error) -> Self {
        Self::because(path, operation, "PlatformError", &error.to_string())
    }

    fn reason(&self) -> Option<Value> {
        let (name, message) = self.cause.as_ref()?;
        Some(json!({ "name": name, "message": message }))
    }

    pub fn message(&self) -> String {
        let about = |what: &str, name: &Option<String>| match name {
            Some(name) => format!(" {what} {name}"),
            None => String::new(),
        };
        format!(
            "Server settings {} failed{}{} at {}.",
            self.operation,
            about("for provider", &self.instance),
            about("and environment variable", &self.variable),
            self.path
        )
    }

    /// The error as the cause of another.
    pub fn to_cause(&self) -> Value {
        let mut cause = json!({ "name": "ServerSettingsError", "message": self.message() });
        if let Some(why) = self.reason() {
            cause["cause"] = why;
        }
        cause
    }

    pub fn to_wire(&self) -> Value {
        let mut error = json!({
            "_tag": "ServerSettingsError",
            "settingsPath": self.path,
            "operation": self.operation,
        });
        for (key, name) in [
            ("providerInstanceId", &self.instance),
            ("environmentVariable", &self.variable),
        ] {
            if let Some(name) = name {
                error[key] = name.as_str().into();
            }
        }
        if let Some(cause) = self.reason() {
            error["cause"] = cause;
        }
        error
    }
}

/// What the file says, with a marker where a secret is stored.
struct Loaded {
    settings: Document,
    failure: Option<String>,
    skipped: Skipped,
}

pub struct SettingsStore {
    state_dir: PathBuf,
    path: PathBuf,
    secrets: SecretStore,
    owner: Arc<Ownership>,
    /// Held while the settings are loaded or changed.
    loaded: Mutex<Option<Loaded>>,
    /// The settings in force, secrets included, so that reading waits for nothing.
    shown: RwLock<Option<Settings>>,
    changes: broadcast::Sender<Settings>,
}

fn normalize(settings: Document) -> Result<Document, SettingsError> {
    let normalized = codec::encode(settings.into()).and_then(codec::decode);
    let normalized = normalized.map_err(|reason| {
        SettingsError::because(Path::new("<memory>"), "normalize", "SchemaError", &reason)
    })?;
    let mut settings = object(&normalized);
    providers::normalize(&mut settings);
    let mode = idle_compaction(&settings);
    set_idle_compaction(&mut settings, mode);
    derive_legacy_overrides(&mut settings);
    Ok(settings)
}

impl SettingsStore {
    pub fn open(state_dir: &Path, owner: Arc<Ownership>) -> std::io::Result<Self> {
        Ok(Self {
            state_dir: state_dir.to_owned(),
            path: state_dir.join("settings.json"),
            secrets: SecretStore::open(state_dir.join("secrets"))?,
            owner,
            loaded: Mutex::new(None),
            shown: RwLock::new(None),
            changes: broadcast::channel(BACKLOG).0,
        })
    }

    /// Every later value of the settings. Subscribe before reading them, so
    /// that no change is missed.
    pub fn subscribe(&self) -> broadcast::Receiver<Settings> {
        self.changes.subscribe()
    }

    /// The settings in force.
    pub fn get(&self) -> Result<Settings, SettingsError> {
        let shown = self.shown.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(settings) = &*shown {
            return Ok(settings.clone());
        }
        drop(shown);
        let mut loaded = self.lock();
        let shown = self
            .shown
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match shown {
            Some(settings) => Ok(settings),
            None => self.reload(&mut loaded),
        }
    }

    /// The settings in force, or the careful ones when they cannot be read.
    pub fn get_or_careful(&self) -> Settings {
        self.get().unwrap_or_else(|error| {
            eprintln!("{} {:?}", error.message(), error.cause);
            Settings::unreadable()
        })
    }

    fn lock(&self) -> MutexGuard<'_, Option<Loaded>> {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn show(&self, settings: Document) -> Settings {
        let settings = Settings::new(providers::effective(settings));
        *self.shown.write().unwrap_or_else(PoisonError::into_inner) = Some(settings.clone());
        settings
    }

    fn reload(&self, slot: &mut Option<Loaded>) -> Result<Settings, SettingsError> {
        let loaded = slot.insert(self.load()?);
        let filled = self.with_secrets(loaded.settings.clone())?;
        Ok(self.show(filled))
    }

    fn error(&self, operation: &'static str, error: &std::io::Error) -> SettingsError {
        SettingsError::io(&self.path, operation, error)
    }

    fn load(&self) -> Result<Loaded, SettingsError> {
        let read = match std::fs::read(&self.path) {
            Ok(bytes) => file::read(&String::from_utf8_lossy(&bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => file::Read {
                settings: DEFAULTS.clone(),
                ..file::Read::default()
            },
            Err(error) => return Err(self.error("read-file", &error)),
        };
        let file::Read {
            mut settings,
            legacy,
            failure,
            skipped,
        } = read;
        if let Some(reason) = &failure {
            eprintln!("failed to parse settings.json, using defaults: {reason}");
        } else if !skipped.ids.is_empty() {
            let count = skipped.ids.len();
            eprintln!("skipped {count} invalid provider instance keys in settings.json");
        }
        let mode = idle_compaction(&settings);
        set_idle_compaction(&mut settings, mode);
        // A file that could not be read stays as it is, for the user to repair.
        if failure.is_some() {
            providers::normalize(&mut settings);
            migrations::display_names(&mut settings);
            return Ok(Loaded {
                settings,
                failure,
                skipped,
            });
        }
        // Another server's folder is only read, so what is out of date stays so.
        let owned = self.owner.take().is_ok();
        let unread = |operation, error: crate::shell::ReadError| {
            SettingsError::because(&self.path, operation, "SqlError", &error.to_string())
        };
        let rows = if field(&settings, "projectSettingsFolded") == true {
            Vec::new()
        } else {
            migrations::project_rows(&self.state_dir)
                .map_err(|error| unread("read-project-settings", error))?
        };
        let mut changed = legacy.providers.is_some();
        if let Some(older) = legacy.providers.clone() {
            let history = migrations::provider_history(&self.state_dir)
                .map_err(|error| unread("read-provider-history", error))?;
            migrations::legacy_providers(&mut settings, older, &history);
        }
        providers::normalize(&mut settings);
        migrations::display_names(&mut settings);
        changed |= migrations::fold_project_settings(&mut settings, &rows);
        let (hosts, moves) = migrations::source_control_hosts(&settings, &legacy);
        let has_legacy_hosts = legacy.bitbucket.is_some() || legacy.github.is_some();
        // Copied first and removed last, so that a failure is tried again on the next load.
        let copied = owned
            && moves.iter().fold(true, |copied, entry| {
                let copy = self
                    .secrets
                    .get(&entry.from)
                    .and_then(|secret| match secret {
                        Some(secret) => self.secrets.set(&entry.to, &secret),
                        None => Ok(()),
                    });
                if copy.is_err() {
                    eprintln!("failed to copy a source control secret to its new name");
                }
                copied && copy.is_ok()
            });
        let moves = if has_legacy_hosts && copied {
            settings.insert("sourceControlHosts".into(), hosts);
            changed = true;
            moves
        } else {
            Vec::new()
        };
        changed |= owned && self.move_inline_secrets(&mut settings);
        if changed && owned {
            self.write(&settings, &skipped)?;
            for entry in moves {
                let _ = self.secrets.remove(&entry.from);
            }
        }
        Ok(Loaded {
            settings,
            failure,
            skipped,
        })
    }

    /// Moves credentials written into the file by hand to the store. Whether
    /// the settings changed by it.
    fn move_inline_secrets(&self, settings: &mut Document) -> bool {
        let mut moved = HashSet::new();
        for secret in secrets::list(settings) {
            if secret.is_variable || secret.redacted || secret.value.is_empty() {
                continue;
            }
            match self.secrets.set(&secret.name, secret.value.as_bytes()) {
                Ok(()) => {
                    moved.insert(secret.name);
                }
                Err(error) => {
                    eprintln!("failed to move a settings secret into the secret store: {error}");
                }
            }
        }
        if !moved.is_empty() {
            secrets::map(settings, &mut |secret| {
                if moved.contains(&secret.name) {
                    return Kept::stored();
                }
                Kept {
                    value: secret.value,
                    redacted: secret.redacted,
                }
            });
        }
        // A failed read counts as stored.
        let is_stored = |name: &String| !matches!(self.secrets.get(name), Ok(None));
        let names = mcp_secrets::stored_names(settings).into_iter();
        let stored: HashSet<String> = names.filter(is_stored).collect();
        let missing = mcp_secrets::forget_missing(settings, &stored);
        if !missing.is_empty() {
            let names = missing.join(", ");
            eprintln!("MCP server secrets missing from the secret store: {names}");
        }
        !moved.is_empty() || !missing.is_empty()
    }

    fn read_secret(
        &self,
        name: &str,
        instance: Option<&String>,
        variable: Option<&String>,
    ) -> Result<Option<Vec<u8>>, SettingsError> {
        self.secrets.get(name).map_err(|error| SettingsError {
            instance: instance.cloned(),
            variable: variable.cloned(),
            ..self.error("read-secret", &error)
        })
    }

    /// The settings with the stored secrets in them, for the server's own use.
    fn with_secrets(&self, mut settings: Document) -> Result<Document, SettingsError> {
        let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
        let mut values = HashMap::new();
        for secret in secrets::list(&settings) {
            if secret.sensitive && secret.redacted {
                let (instance, variable) = (secret.instance.as_ref(), secret.variable.as_ref());
                let value = self.read_secret(&secret.name, instance, variable)?;
                values.insert(secret.name, value.map(text).unwrap_or_default());
            }
        }
        let mut for_servers = HashMap::new();
        for name in mcp_secrets::stored_names(&settings) {
            if let Some(value) = self.read_secret(&name, None, None)? {
                for_servers.insert(name, text(value));
            }
        }
        secrets::map(&mut settings, &mut |secret| {
            if !(secret.sensitive && secret.redacted) {
                return Kept::plain(secret.value);
            }
            Kept {
                value: values.get(&secret.name).cloned().unwrap_or_default(),
                redacted: secret.is_variable,
            }
        });
        mcp_secrets::fill_in(&mut settings, &for_servers);
        Ok(settings)
    }

    fn write(&self, settings: &Document, skipped: &Skipped) -> Result<(), SettingsError> {
        let text = file::text(settings, skipped).map_err(|reason| {
            SettingsError::because(&self.path, "write-file", "SchemaError", &reason)
        })?;
        atomic_file::write(&self.path, &text).map_err(|error| self.error("write-file", &error))
    }

    /// Makes the changes to the store, giving back what undoes them.
    fn change_secrets(&self, changes: &[Change]) -> Result<Undo<'_>, SettingsError> {
        let mut undo = Undo {
            secrets: &self.secrets,
            replaced: Vec::new(),
        };
        // Read before anything is written, so that two names can swap.
        let mut copies = HashMap::new();
        for change in changes {
            if let Action::CopyFrom(from) = &change.action {
                copies.insert(&change.name, self.read_secret(from, None, None)?);
            }
        }
        for change in changes {
            let (instance, variable) = (change.instance.as_ref(), change.variable.as_ref());
            let outcome = self
                .read_secret(&change.name, instance, variable)
                .and_then(|before| {
                    undo.replaced.push((change.name.clone(), before));
                    let value = match &change.action {
                        Action::Write(value) => Some(value),
                        Action::CopyFrom(_) => copies.get(&change.name).and_then(Option::as_ref),
                        Action::Remove(_) => None,
                    };
                    let done = match value {
                        Some(value) => self.secrets.set(&change.name, value),
                        None => self.secrets.remove(&change.name),
                    };
                    done.map_err(|error| SettingsError {
                        instance: instance.cloned(),
                        variable: variable.cloned(),
                        ..self.error(
                            match (&change.action, value) {
                                (Action::Remove(operation), _) => operation,
                                (_, None) => "remove-secret",
                                _ => "write-secret",
                            },
                            &error,
                        )
                    })
                });
            if let Err(error) = outcome {
                undo.run();
                return Err(error);
            }
        }
        Ok(undo)
    }

    /// Changes the settings as they are on disk now, so that no other change
    /// is lost, and tells everyone.
    fn change(
        &self,
        update: impl FnOnce(&Document) -> Result<Document, SettingsError>,
    ) -> Result<Settings, SettingsError> {
        self.owner.take().map_err(|error| {
            let (name, message) = ("ServerAlreadyRunningError", error.to_string());
            SettingsError::because(&self.path, "write-file", name, &message)
        })?;
        let mut slot = self.lock();
        let Loaded {
            settings: current,
            failure,
            skipped,
        } = self.load()?;
        if let Some(reason) = &failure {
            let error = SettingsError::because(&self.path, "read-file", "SchemaError", reason);
            *slot = Some(Loaded {
                settings: current,
                failure,
                skipped,
            });
            return Err(error);
        }
        let mut next = update(&current)?;
        secrets::restore_echoed_references(&current, &mut next);
        client::restore_echoed_urls(&current, &mut next);
        secrets::clear_redirected(&current, &mut next);
        let mut next = normalize(next)?;
        secrets::drop_removed_providers(&current, &mut next);
        let changes = secrets::plan(&current, &mut next);
        let next = normalize(next)?;
        let undo = self.change_secrets(&changes)?;
        let written = self.with_secrets(next.clone()).and_then(|filled| {
            self.write(&next, &skipped)?;
            Ok(filled)
        });
        let filled = written.inspect_err(|_| undo.run())?;
        *slot = Some(Loaded {
            settings: next,
            failure: None,
            skipped,
        });
        let settings = self.show(filled);
        // Still holding the lock, so that changes are told in order.
        let _ = self.changes.send(settings.clone());
        Ok(settings)
    }

    fn refuse_unknown_secret_providers(&self, patch: &Document) -> Result<(), SettingsError> {
        for (id, entry) in object(field(patch, "secretProviders")) {
            if entry.is_null() {
                continue;
            }
            let kind = entry["kind"].as_str().unwrap_or_default();
            let problem = match codec::is_secret_provider_config(kind, entry.get("config")) {
                Some(true) => continue,
                Some(false) => format!("Invalid {kind} config for secret provider {id}."),
                None => format!("Unsupported secret provider kind: {kind}."),
            };
            let operation = "write-secret-provider";
            return Err(SettingsError::because(
                &self.path, operation, "Error", &problem,
            ));
        }
        Ok(())
    }

    /// Applies a decoded patch, and with it a change to one provider.
    pub fn update(
        &self,
        patch: Document,
        mutation: Option<&Value>,
    ) -> Result<Settings, SettingsError> {
        self.change(|current| {
            self.refuse_unknown_secret_providers(&patch)?;
            if let Some(mutation) = mutation {
                let id = mutation["instanceId"].as_str().unwrap_or_default();
                let exists = field(current, "providerInstances").get(id).is_some();
                if mutation["operation"] == "create" && exists {
                    return Err(SettingsError {
                        path: self.path.to_string_lossy().into(),
                        operation: "create-provider-instance",
                        instance: Some(id.to_owned()),
                        variable: None,
                        cause: None,
                    });
                }
            }
            let mut next = patch::apply(current, patch);
            if let Some(mutation) = mutation {
                providers::mutate(&mut next, mutation);
            }
            Ok(next)
        })
    }

    /// Sets some of one project's own settings; `null` goes back to the shared one.
    pub fn update_project(
        &self,
        project: &str,
        changes: Document,
    ) -> Result<Settings, SettingsError> {
        self.change(|current| {
            let mut next = current.clone();
            let mut projects = object(field(current, "projectSettingsOverrides"));
            let mut entry = object(projects.get(project).unwrap_or(&Value::Null));
            for (key, value) in changes {
                if value.is_null() {
                    entry.shift_remove(&key);
                } else {
                    entry.insert(key, value);
                }
            }
            projects.insert(project.into(), entry.into());
            next.insert("projectSettingsOverrides".into(), projects.into());
            Ok(next)
        })
    }

    /// Clears a deleted project's own settings.
    pub fn forget_project(&self, project: &str) -> Result<(), SettingsError> {
        let settings = self.get()?;
        let saved = settings.get("projectSettingsOverrides").get(project);
        let mut kept = Document::new();
        kept.insert(
            project.into(),
            kept_of_deleted(saved.unwrap_or(&Value::Null)),
        );
        self.keep_of_projects(kept)
    }

    fn keep_of_projects(&self, kept: Document) -> Result<(), SettingsError> {
        let mut patch = Document::new();
        patch.insert("projectSettingsOverrides".into(), kept.into());
        self.update(patch, None).map(|_| ())
    }

    /// Clears what is saved for projects that are gone, as a crash between
    /// deleting one and clearing it leaves behind.
    fn sweep_projects(&self) -> Result<(), SettingsError> {
        let Ok(projects) = migrations::projects(&self.state_dir) else {
            return Ok(());
        };
        let settings = self.get()?;
        let mut kept = object(settings.get("projectSettingsOverrides"));
        kept.retain(|id, entry| {
            let project = projects
                .iter()
                .find(|project| project["project_id"] == id.as_str());
            let next = match project {
                Some(project) if project["deleted_at"].is_null() => return false,
                Some(_) => kept_of_deleted(entry),
                None => Value::Null,
            };
            let differs = *entry != next;
            *entry = next;
            differs
        });
        match kept.is_empty() {
            true => Ok(()),
            false => self.keep_of_projects(kept),
        }
    }

    /// Reads the file again and tells everyone what it says now.
    fn revalidate(&self) {
        let mut loaded = self.lock();
        match self.reload(&mut loaded) {
            Ok(settings) => {
                let _ = self.changes.send(settings);
            }
            Err(error) => eprintln!("{} {:?}", error.message(), error.cause),
        }
    }

    /// Loads the settings, then follows the file for as long as the server runs.
    pub fn start(self: &Arc<Self>) -> impl Future<Output = ()> + Send + use<> {
        let seen = watch::look(&self.path);
        if let Err(error) = self.get().and_then(|_| self.sweep_projects()) {
            eprintln!("{} {:?}", error.message(), error.cause);
        }
        let store = self.clone();
        watch::forever(
            self.path.clone(),
            seen,
            Arc::new(move || store.revalidate()),
        )
    }
}

/// What stays of a deleted project's settings: the cleanup rule its threads are
/// still under.
fn kept_of_deleted(entry: &Value) -> Value {
    match entry.get("worktreeCleanup") {
        Some(cleanup) => json!({ "worktreeCleanup": cleanup, "providerInstances": {} }),
        None => Value::Null,
    }
}

/// The secrets a change replaced, oldest first.
struct Undo<'a> {
    secrets: &'a SecretStore,
    replaced: Vec<(String, Option<Vec<u8>>)>,
}

impl Undo<'_> {
    fn run(&self) {
        for (name, before) in self.replaced.iter().rev() {
            let undone = match before {
                Some(value) => self.secrets.set(name, value),
                None => self.secrets.remove(name),
            };
            if let Err(error) = undone {
                eprintln!("failed to roll back settings secret: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::settings::SettingsClient;

    const SHOWN: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

    fn store(home: &Path) -> SettingsStore {
        SettingsStore::open(home, Arc::new(Ownership::of(home))).unwrap()
    }

    fn patch(patch: Value) -> Document {
        let payload = codec::payload("server.updateSettings", &json!({ "patch": patch }));
        object(&payload.unwrap()["patch"])
    }

    fn generator(key: &str, url: &str) -> Value {
        json!({ "textGenerators": { "mine": {
            "kind": "openaiCompatible", "label": "Mine", "model": "m", "baseUrl": url, "apiKey": key,
        } } })
    }

    #[test]
    fn a_secret_goes_to_the_store_and_only_the_server_reads_it_back() {
        let home = tempfile::tempdir().unwrap();
        let settings = store(home.path());
        let mut changes = settings.subscribe();
        let key = |settings: &Settings| {
            settings.get("textGenerators")["mine"]["apiKey"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let update = |sent: Value| settings.update(patch(sent), None).unwrap();

        let saved = update(generator("sk-1", "https://a.test/v1"));
        assert_eq!(key(&saved), "sk-1");
        assert_eq!(key(&changes.try_recv().unwrap()), "sk-1");
        let shown = saved.for_client(SettingsClient::default());
        assert_eq!(shown["textGenerators"]["mine"]["apiKey"], SHOWN);
        let text = fs::read_to_string(home.path().join("settings.json")).unwrap();
        assert!(!text.contains("sk-1") && text.contains(SHOWN));
        let files = || -> Vec<PathBuf> {
            let files = fs::read_dir(home.path().join("secrets")).unwrap();
            files.map(|file| file.unwrap().path()).collect()
        };
        assert_eq!(fs::read(&files()[0]).unwrap(), b"sk-1");
        assert_eq!(
            fs::metadata(&files()[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Another server reads the same.
        assert_eq!(key(&store(home.path()).get().unwrap()), "sk-1");

        // Sending the marker back keeps the secret, but not for another address.
        assert_eq!(key(&update(generator(SHOWN, "https://a.test/v1/"))), "sk-1");
        assert_eq!(key(&update(generator(SHOWN, "https://b.test/v1"))), "");
        assert!(files().is_empty());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_for_its_owner_to_repair() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.json");
        fs::write(&path, "{ \"branchNamePrefix\": 7 }").unwrap();
        let settings = store(home.path());
        // One that may have held an opt-out gives nothing the benefit of the doubt.
        assert_eq!(settings.get().unwrap().get("telemetryTier"), "off");
        let refused = settings.update(patch(json!({ "environmentName": "x" })), None);
        let Err(error) = refused else {
            panic!("expected a refusal")
        };
        assert_eq!(error.to_wire()["operation"], "read-file");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{ \"branchNamePrefix\": 7 }"
        );
    }

    #[test]
    fn what_another_server_owns_is_not_changed() {
        let home = tempfile::tempdir().unwrap();
        let other = Ownership::of(home.path());
        other.take().unwrap();
        let settings = store(home.path());
        let refused = settings.update(patch(json!({ "environmentName": "x" })), None);
        assert_eq!(refused.err().unwrap().to_wire()["operation"], "write-file");
        assert!(!home.path().join("settings.json").exists());
    }
}
