//! Brings a settings file an older version wrote up to date.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::codec;
use super::file::Legacy;
use super::patch::{derive_legacy_overrides, object};
use super::providers::is_enabled;
use super::secrets::{SECRET_REDACTED, encoded};
use super::{Document, LEGACY_PROJECT_OVERRIDES, NULL, RULES, field, names_in};
use crate::shell::{Object, ReadError, open_to_read, rows};

const PROVIDER_HISTORY: &str = "
    SELECT DISTINCT provider_name, provider_instance_id FROM projection_thread_sessions
    WHERE provider_name IN ('cursor', 'opencode')
    UNION
    SELECT DISTINCT provider_name, provider_instance_id FROM provider_session_runtime
    WHERE provider_name IN ('cursor', 'opencode')";

const PROJECT_SETTINGS: &str = "
    SELECT project_id, default_model_selection_json, default_thread_env_mode, auto_pull, scripts_json
    FROM projection_projects WHERE deleted_at IS NULL";

const PROJECTS: &str = "SELECT project_id, deleted_at FROM projection_projects";

/// The rows older versions kept settings in; none before there is a database.
fn stored(state_dir: &Path, sql: &str) -> Result<Vec<Object>, ReadError> {
    let path = state_dir.join("statev2.sqlite");
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(rows(&open_to_read(&path)?, sql, &[])?)
}

pub fn provider_history(state_dir: &Path) -> Result<Vec<Object>, ReadError> {
    stored(state_dir, PROVIDER_HISTORY)
}

pub fn project_rows(state_dir: &Path) -> Result<Vec<Object>, ReadError> {
    stored(state_dir, PROJECT_SETTINGS)
}

/// Every project there is or was, by its row.
pub fn projects(state_dir: &Path) -> Result<Vec<Object>, ReadError> {
    stored(state_dir, PROJECTS)
}

/// `providers`, one entry a driver, became `providerInstances`. Two drivers are
/// off unless chosen, so having used one counts as choosing it.
pub fn legacy_providers(settings: &mut Document, legacy: Document, history: &[Object]) {
    let restored = names_in(&RULES["historyDrivers"]);
    let used = |id: &str| {
        history.iter().any(|row| {
            let instance = Some(&row["provider_instance_id"]).filter(|id| !id.is_null());
            instance.unwrap_or(&row["provider_name"]) == id
        })
    };
    let used_driver = |driver: &str| history.iter().any(|row| row["provider_name"] == driver);
    let mut instances = object(field(settings, "providerInstances"));
    for (id, instance) in &mut instances {
        let is_restored = restored.iter().any(|driver| instance["driver"] == *driver);
        if instance.get("enabled").is_none() && is_restored && used(id) {
            instance["enabled"] = true.into();
        }
    }
    let mut legacy = legacy;
    for driver in &restored {
        if !legacy.contains_key(*driver) {
            legacy.insert((*driver).into(), json!({}));
        }
    }
    for (driver, blob) in legacy {
        let Value::Object(mut config) = blob else {
            continue;
        };
        if !codec::is_provider_instance_id(&driver) {
            continue;
        }
        let explicit = config
            .shift_remove("enabled")
            .and_then(|enabled| enabled.as_bool());
        if let Some(existing) = instances.get_mut(&driver) {
            // Older builds saved enabled-only instances and still read config from here.
            if existing.get("config").is_none()
                && existing["driver"] == driver.as_str()
                && !config.is_empty()
            {
                existing["config"] = config.into();
            }
            continue;
        }
        let was_used = restored.contains(&driver.as_str()) && used_driver(&driver);
        let enabled = explicit.or(was_used.then_some(true));
        let by_default = is_enabled(&json!({ "driver": driver }));
        if config.is_empty() && enabled.is_none_or(|enabled| enabled == by_default) {
            continue;
        }
        let mut instance = Map::new();
        instance.insert("driver".into(), driver.as_str().into());
        if let Some(enabled) = enabled {
            instance.insert("enabled".into(), enabled.into());
        }
        instance.insert("config".into(), config.into());
        instances.insert(driver, instance.into());
    }
    settings.insert("providerInstances".into(), instances.into());
}

/// Two providers were renamed. The flag is saved with the next write, so users
/// can pick the old names again.
pub fn display_names(settings: &mut Document) {
    if field(settings, "providerDisplayNamesMigrated") == true {
        return;
    }
    let instances = settings
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut);
    for (_, instance) in instances.into_iter().flatten() {
        for (driver, name) in [("cursor", "Cursor"), ("grok", "Grok")] {
            if instance["driver"] == driver && instance["displayName"] == name {
                instance["displayName"] = RULES["displayNames"][driver].clone();
            }
        }
    }
    settings.insert("providerDisplayNamesMigrated".into(), true.into());
}

/// Settings of projects moved from their rows, and from three older maps, into
/// `projectSettingsOverrides`. Once only, so a later reset is not undone.
pub fn fold_project_settings(settings: &mut Document, rows: &[Object]) -> bool {
    let is_empty = |key: &str| object(field(settings, key)).is_empty();
    if field(settings, "projectSettingsFolded") == true
        || (rows.is_empty()
            && LEGACY_PROJECT_OVERRIDES
                .iter()
                .all(|(map, _)| is_empty(map)))
    {
        return false;
    }
    let mut entries = object(field(settings, "projectSettingsOverrides"));
    let mut set = |project: &str, key: &str, value: Value| {
        let entry = entries.entry(project).or_insert_with(|| json!({}));
        if entry.get(key).is_none() {
            entry[key] = value;
        }
    };
    // A stored null resets to the machine's scripts, so the project's own must not return.
    let mut reset = Vec::new();
    for (map, key) in LEGACY_PROJECT_OVERRIDES {
        for (project, value) in object(field(settings, map)) {
            if value.is_null() {
                reset.push(project);
            } else {
                set(&project, key, value);
            }
        }
    }
    for row in rows {
        let project = row["project_id"].as_str().unwrap_or_default();
        let parsed = |column: &str| serde_json::from_str(row[column].as_str()?).ok();
        let model = parsed("default_model_selection_json").and_then(codec::model_selection);
        if let Some(model) = model.filter(|model| !model.is_null()) {
            set(project, "defaultModelSelection", model);
        }
        let mode = &row["default_thread_env_mode"];
        if mode == "local" || mode == "worktree" {
            set(project, "defaultThreadEnvMode", mode.clone());
        }
        if row["auto_pull"] == 1 {
            set(project, "defaultAutoPull", true.into());
        }
        let scripts = parsed("scripts_json").and_then(codec::project_scripts);
        let has_scripts = |scripts: &Value| scripts.as_array().is_some_and(|all| !all.is_empty());
        if let Some(scripts) = scripts.filter(has_scripts)
            && !reset.iter().any(|other| other == project)
        {
            set(project, "defaultProjectScripts", scripts);
        }
    }
    entries.retain(|_, entry| super::keys_of(entry).next().is_some());
    settings.insert("projectSettingsOverrides".into(), entries.into());
    settings.insert("projectSettingsFolded".into(), true.into());
    derive_legacy_overrides(settings);
    true
}

/// A secret to copy to its new name.
pub struct Move {
    pub from: String,
    pub to: String,
}

/// `bitbucket` and `github` became entries of `sourceControlHosts`. Returns the
/// hosts after that, and the secrets that go with them.
pub fn source_control_hosts(settings: &Document, legacy: &Legacy) -> (Value, Vec<Move>) {
    let mut hosts = object(field(settings, "sourceControlHosts"));
    let mut moves = Vec::new();
    let name =
        |kind: &str, field: &str| format!("source-control-{}-{}", encoded(kind), encoded(field));
    if let Some(bitbucket) = &legacy.bitbucket
        && !hosts.contains_key("bitbucket")
    {
        for (field, from) in [
            ("accessToken", "bitbucket-access-token"),
            ("apiToken", "bitbucket-api-token"),
        ] {
            if bitbucket
                .get(field)
                .is_some_and(|value| value == SECRET_REDACTED)
            {
                let (from, to) = (from.to_owned(), name("bitbucket", field));
                moves.push(Move { from, to });
            }
        }
        hosts.insert("bitbucket".into(), bitbucket.clone().into());
    }
    if let Some(github) = &legacy.github
        && !hosts.contains_key("github")
    {
        for (host, value) in object(github.get("tokens").unwrap_or(&NULL)) {
            if value == SECRET_REDACTED {
                let host = encoded(&host.trim().to_lowercase());
                moves.push(Move {
                    from: format!("github-token-{host}"),
                    to: format!("{}-{host}", name("github", "tokens")),
                });
            }
        }
        hosts.insert("github".into(), github.clone().into());
    }
    (hosts.into(), moves)
}
