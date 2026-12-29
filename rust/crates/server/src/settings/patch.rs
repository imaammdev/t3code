//! What a settings patch does to the settings it lands on. Everything here
//! works on settings as the server holds them, which `codec` puts in order.

use serde_json::{Map, Value, json};

use super::activity;
use super::{Document, RULES, field, keys_of, names_in};

const NULL: Value = Value::Null;

/// `patch` laid over `current`: fields of nested objects one by one, any other
/// value whole.
pub fn deep_merge(current: &mut Document, patch: Document) {
    for (key, value) in patch {
        match (current.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(changes)) => {
                deep_merge(existing, changes);
            }
            (_, value) => {
                current.insert(key, value);
            }
        }
    }
}

/// `patch` laid over `current` by entry; `null` removes one.
fn merge_entries(current: &Value, patch: Document) -> Value {
    let mut next = object(current);
    for (id, entry) in patch {
        if entry.is_null() {
            next.shift_remove(&id);
        } else {
            next.insert(id, entry);
        }
    }
    next.into()
}

pub(super) fn object(value: &Value) -> Document {
    value.as_object().cloned().unwrap_or_default()
}

fn take_object(patch: &mut Document, key: &str) -> Option<Document> {
    match patch.shift_remove(key)? {
        Value::Object(fields) => Some(fields),
        _ => None,
    }
}

/// Older clients patch three maps that `projectSettingsOverrides` replaced.
fn translate_project_overrides(current: &Document, patch: &mut Document) {
    let maps: Vec<_> = super::LEGACY_PROJECT_OVERRIDES
        .iter()
        .filter_map(|(map, key)| Some((take_object(patch, map)?, *key)))
        .collect();
    if maps.is_empty() {
        return;
    }
    let canonical = take_object(patch, "projectSettingsOverrides").unwrap_or_default();
    let mut entries = canonical.clone();
    let stored = field(current, "projectSettingsOverrides");
    for (map, key) in maps {
        for (project, value) in map {
            if canonical.contains_key(&project) {
                continue;
            }
            let base = entries.get(&project).filter(|entry| !entry.is_null());
            let mut entry = object(base.unwrap_or_else(|| field_of(stored, &project)));
            if value.is_null() {
                entry.shift_remove(key);
            } else {
                entry.insert(key.into(), value);
            }
            let entry = if entry.is_empty() { NULL } else { entry.into() };
            entries.insert(project, entry);
        }
    }
    patch.insert("projectSettingsOverrides".into(), entries.into());
}

fn field_of<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&NULL)
}

/// Entries are replaced whole, except what the client could not have sent: keys
/// a newer server stored, and provider switches an older client leaves out.
fn merge_project_overrides(current: &Value, patch: Document) -> Value {
    let known = names_in(&RULES["projectOverrideKeys"]);
    let mut next = object(current);
    for (project, entry) in patch {
        let Value::Object(entry) = entry else {
            next.shift_remove(&project);
            continue;
        };
        let stored = object(field_of(current, &project));
        let switches = stored.get("providerInstances").cloned();
        let sent_switches = entry.contains_key("providerInstances");
        let unknown = stored
            .into_iter()
            .filter(|(key, _)| !known.contains(&key.as_str()));
        let mut merged: Document = unknown.collect();
        merged.extend(
            entry
                .into_iter()
                .filter(|(key, _)| known.contains(&key.as_str())),
        );
        if let Some(switches) = switches.filter(|_| !sent_switches) {
            merged.insert("providerInstances".into(), switches);
        }
        next.insert(project, merged.into());
    }
    next.retain(|_, entry| keys_of(entry).next().is_some());
    next.into()
}

/// The three older maps, worked out from `projectSettingsOverrides`.
pub fn derive_legacy_overrides(settings: &mut Document) {
    for (map, key) in super::LEGACY_PROJECT_OVERRIDES {
        let projects = field(settings, "projectSettingsOverrides").as_object();
        let derived: Document = projects
            .into_iter()
            .flatten()
            .filter_map(|(project, entry)| Some((project.clone(), entry.get(key)?.clone())))
            .collect();
        settings.insert(map.into(), derived.into());
    }
}

/// When idle threads are compacted, from whichever field the settings carry.
pub fn idle_compaction(settings: &Document) -> Value {
    if let Some(mode) = settings.get("idleCompaction") {
        return mode.clone();
    }
    match field(settings, "compactIdleThreads") {
        Value::String(mode) => mode.as_str().into(),
        Value::Bool(true) => "beforeCacheExpires".into(),
        _ => "onReturn".into(),
    }
}

/// Sets the mode, and the switch that shipped clients still read beside it.
pub fn set_idle_compaction(settings: &mut Document, mode: Value) {
    let switch = mode == "beforeCacheExpires";
    settings.insert("idleCompaction".into(), mode);
    settings.insert("compactIdleThreads".into(), switch.into());
}

/// A client from before `idleCompaction` patches the old switch. Turning it off
/// keeps "Never" rather than going back to the default.
fn patched_idle_compaction(current: &Document, patch: &Document) -> Value {
    if let Some(mode) = patch.get("idleCompaction") {
        return mode.clone();
    }
    match patch.get("compactIdleThreads") {
        None => idle_compaction(current),
        Some(mode @ Value::String(_)) => mode.clone(),
        Some(Value::Bool(true)) => "beforeCacheExpires".into(),
        Some(_) if idle_compaction(current) == "off" => "off".into(),
        Some(_) => "onReturn".into(),
    }
}

fn set_member(settings: &mut Document, list: &str, change: Option<Document>, switch: &str) {
    let (Some(change), Some(Value::Array(names))) = (change, settings.get_mut(list)) else {
        return;
    };
    let name = &change["name"];
    if names.contains(name) == (change[switch] == true) {
        return;
    }
    if change[switch] == true {
        names.push(name.clone());
    } else {
        names.retain(|other| other != name);
    }
}

fn tool_approvals(current: &Value, patch: &mut Document) -> Value {
    let key = |approval: &Value| {
        ["projectId", "instanceId", "server", "tool"].map(|name| approval.get(name).cloned())
    };
    let mut approvals = current.as_array().cloned().unwrap_or_default();
    if let Some(added) = patch.shift_remove("rememberCodexMcpToolApproval")
        && !approvals
            .iter()
            .any(|approval| key(approval) == key(&added))
    {
        approvals.push(added);
    }
    if let Some(Value::Array(revoked)) = patch.shift_remove("revokeCodexMcpToolApprovals") {
        approvals.retain(|approval| !revoked.iter().any(|other| key(other) == key(approval)));
    }
    approvals.into()
}

fn favorites(current: &Document, patch: &mut Document, migrated: &Value) -> Value {
    let saved = [patch.get("favorites"), current.get("favorites")];
    let saved = saved.into_iter().flatten().find(|value| !value.is_null());
    let initial = saved
        .unwrap_or_else(|| field_of(migrated, "favorites"))
        .clone();
    let Some(Value::Array(changes)) = patch.shift_remove("setModelFavorites") else {
        return initial;
    };
    let mut favorites = initial.as_array().cloned().unwrap_or_default();
    for change in changes {
        let same = |favorite: &Value| {
            favorite["provider"] == change["provider"] && favorite["model"] == change["model"]
        };
        if change["favorite"] != true {
            favorites.retain(|favorite| !same(favorite));
        } else if !favorites.iter().any(same) {
            favorites.push(json!({ "provider": change["provider"], "model": change["model"] }));
        }
    }
    favorites.into()
}

fn model_preferences(current: &Document, patch: &mut Document, migrated: &Value) -> Value {
    let sent = patch.shift_remove("providerModelPreferences");
    let saved = [sent.as_ref(), current.get("providerModelPreferences")];
    let saved = saved.into_iter().flatten().find(|value| !value.is_null());
    let mut next = saved
        .unwrap_or_else(|| field_of(migrated, "providerModelPreferences"))
        .clone();
    let hidden = patch.shift_remove("setModelsHidden");
    let order = patch.shift_remove("setProviderModelOrder");
    let hidden = hidden
        .and_then(|changes| changes.as_array().cloned())
        .unwrap_or_default();
    if hidden.is_empty() && order.is_none() {
        return next;
    }
    if next.is_null() {
        next = json!({});
    }
    let mut entry = |provider: &Value, change: &dyn Fn(&mut Value)| {
        let entries = next.as_object_mut().expect("a record");
        let entry = entries
            .entry(provider.as_str().unwrap_or_default())
            .or_insert_with(|| json!({ "hiddenModels": [], "modelOrder": [] }));
        change(entry);
    };
    for change in &hidden {
        entry(&change["provider"], &|entry| {
            if let Some(Value::Array(models)) = entry.get_mut("hiddenModels") {
                models.retain(|model| *model != change["model"]);
                if change["hidden"] == true {
                    models.push(change["model"].clone());
                }
            }
        });
    }
    if let Some(order) = order {
        entry(&order["provider"], &|entry| {
            entry["modelOrder"] = order["modelOrder"].clone();
        });
    }
    next
}

/// Secrets are kept by trimmed, lowercased host, so tokens merge on the same key.
fn by_host(tokens: &Value) -> Document {
    let tokens = object(tokens).into_iter();
    let keyed = tokens.map(|(host, token)| (host.trim().to_lowercase(), token));
    keyed.collect()
}

fn source_control_hosts(current: &Value, patch: Document) -> Value {
    let mut hosts = object(current);
    for (kind, fields) in patch {
        let saved = field_of(current, &kind);
        let mut merged = object(saved);
        merged.extend(object(&fields));
        // Older clients send the whole token map; a host missing from it keeps
        // its saved token. An empty map still clears them all.
        if keys_of(field_of(&fields, "tokens")).next().is_some() {
            let mut tokens = by_host(field_of(saved, "tokens"));
            tokens.extend(by_host(&fields["tokens"]));
            merged.insert("tokens".into(), tokens.into());
        }
        hosts.insert(kind, merged.into());
    }
    hosts.into()
}

fn worktree_cleanup(current: &Document, next: &Document, patch: Value) -> Value {
    if patch["mode"] != "custom" {
        return patch;
    }
    let shared = field(next, "storageCleanup");
    let mut rules: Document = object(shared)
        .into_iter()
        .filter(|(key, _)| key.starts_with("worktree"))
        .collect();
    let saved = field(current, "worktreeCleanup");
    if saved["mode"] == "custom" {
        rules.extend(object(&saved["rules"]));
    }
    rules.extend(object(&patch["rules"]));
    json!({ "mode": "custom", "rules": rules })
}

fn previous_worktree_directories(current: &Document, chosen: &Value) -> Option<Value> {
    let leaving = field(current, "worktreesDirectory");
    if chosen == leaving {
        return None;
    }
    let previous = field(current, "previousWorktreesDirectories").as_array();
    let previous = previous.map(Vec::as_slice).unwrap_or_default();
    let kept = previous.iter().filter(|directory| *directory != chosen);
    let mut kept: Vec<Value> = kept.cloned().collect();
    if leaving != "" && !previous.contains(leaving) {
        kept.push(leaving.clone());
    }
    Some(kept.into())
}

fn text_generators(current: &Value, patch: Document) -> Value {
    let entries = patch.into_iter().filter_map(|(id, entry)| {
        let Some(update) = entry.get("update") else {
            return Some((id, entry));
        };
        // An update must not bring back a generator another client removed.
        current.get(&id).is_some().then(|| (id, update.clone()))
    });
    merge_entries(current, entries.collect())
}

/// One server in a project's overrides, set or (with `null`) removed.
fn set_project_server(settings: &mut Document, project: &str, name: &str, server: Value) {
    let overrides = field(settings, "projectSettingsOverrides");
    let mut entry = object(field_of(overrides, project));
    let mut servers = object(entry.get("mcpServers").unwrap_or(&NULL));
    let replaced = servers.shift_remove(name);
    if server.is_null() && replaced.is_none() {
        return;
    }
    if let Value::Object(mut server) = server {
        // Saved without a startup choice, it keeps the stored one.
        if server.contains_key("transport")
            && !server.contains_key("eager")
            && let Some(eager) = replaced.as_ref().and_then(|stored| stored.get("eager"))
        {
            server.insert("eager".into(), eager.clone());
        }
        servers.insert(name.into(), server.into());
    }
    entry.insert("mcpServers".into(), servers.into());
    let mut overrides = object(overrides);
    overrides.insert(project.into(), entry.into());
    settings.insert("projectSettingsOverrides".into(), overrides.into());
}

fn text_generation_model(current: &Value, patch: &Value) -> Value {
    let chosen = |key: &str| patch.get(key).or_else(|| current.get(key)).cloned();
    let mut options = patch["options"].as_array().cloned().unwrap_or_default();
    let replaces = patch
        .get("instanceId")
        .or_else(|| patch.get("model"))
        .is_some();
    if !replaces && (patch.get("options").is_none() || !options.is_empty()) {
        let changes = std::mem::take(&mut options);
        options = current["options"].as_array().cloned().unwrap_or_default();
        for change in changes {
            match options
                .iter_mut()
                .find(|option| option["id"] == change["id"])
            {
                Some(option) => *option = change,
                None => options.push(change),
            }
        }
    }
    let mut selection = Map::new();
    selection.insert("instanceId".into(), chosen("instanceId").unwrap_or(NULL));
    selection.insert("model".into(), chosen("model").unwrap_or(NULL));
    if !options.is_empty() {
        selection.insert("options".into(), options.into());
    }
    selection.into()
}

/// Settings a patch replaces whole, though they are objects.
const REPLACED: [&str; 9] = [
    "providerInstances",
    "defaultSidebarRowLayout",
    "defaultModelSelection",
    "fallbackModelSelection",
    "speechPostProcessingModelSelection",
    "defaultProjectScripts",
    "disabledSkills",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
];

/// `current` with a decoded `patch` applied, as the original applies it.
pub fn apply(current: &Document, mut patch: Document) -> Document {
    translate_project_overrides(current, &mut patch);
    let mut settings = current.clone();
    let mode = patched_idle_compaction(current, &patch);
    let approvals = tool_approvals(field(current, "codexMcpToolApprovals"), &mut patch);
    let migrated = patch
        .shift_remove("migrateModelPreferences")
        .unwrap_or(NULL);
    let favorites = favorites(current, &mut patch, &migrated);
    let preferences = model_preferences(current, &mut patch, &migrated);
    let activity = activity::patched(current, &mut patch);
    let cleanup = patch.shift_remove("worktreeCleanup");
    let agent_server = take_object(&mut patch, "setAgentMcpServerOff");
    let eager_server = take_object(&mut patch, "setMcpServerEager");
    let project_server = take_object(&mut patch, "setProjectMcpServer")
        .or_else(|| take_object(&mut patch, "removeProjectMcpServer"));
    patch.shift_remove("removeProjectMcpServer");
    let text_model = patch.shift_remove("textGenerationModelSelection");
    if let Some(chosen) = patch.get("worktreesDirectory")
        && let Some(previous) = previous_worktree_directories(current, chosen)
    {
        settings.insert("previousWorktreesDirectories".into(), previous);
    }
    for key in REPLACED {
        if let Some(value) = patch.shift_remove(key) {
            settings.insert(key.into(), value);
        }
    }
    for key in [
        "usageLimitSources",
        "secretProviders",
        "usagePriceOverrides",
        "usageModelAliases",
        "mcpServers",
        "textGenerators",
        "sourceControlHosts",
        "projectSettingsOverrides",
    ] {
        let Some(changes) = take_object(&mut patch, key) else {
            continue;
        };
        let saved = field(current, key);
        let merged = match key {
            "textGenerators" => text_generators(saved, changes),
            "sourceControlHosts" => source_control_hosts(saved, changes),
            "projectSettingsOverrides" => merge_project_overrides(saved, changes),
            _ => merge_entries(saved, changes),
        };
        settings.insert(key.into(), merged);
    }
    deep_merge(&mut settings, patch);
    set_member(
        &mut settings,
        "disabledAgentMcpServers",
        agent_server,
        "off",
    );
    set_member(&mut settings, "eagerMcpServers", eager_server, "eager");
    settings.insert("favorites".into(), favorites);
    settings.insert("providerModelPreferences".into(), preferences);
    if let Some(cleanup) = cleanup {
        let cleanup = worktree_cleanup(current, &settings, cleanup);
        settings.insert("worktreeCleanup".into(), cleanup);
    }
    set_idle_compaction(&mut settings, mode);
    settings.insert("codexMcpToolApprovals".into(), approvals);
    derive_legacy_overrides(&mut settings);
    settings.extend(activity);
    if let Some(change) = project_server {
        let text = |key: &str| change[key].as_str().unwrap_or_default().to_owned();
        let server = change.get("server").cloned().unwrap_or(NULL);
        set_project_server(&mut settings, &text("projectId"), &text("name"), server);
    }
    if let Some(patch) = text_model {
        let selection =
            text_generation_model(field(current, "textGenerationModelSelection"), &patch);
        settings.insert("textGenerationModelSelection".into(), selection);
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{codec, scopes};

    #[test]
    fn a_chain_of_patches_ends_as_the_original_ends_it() {
        let cases: Value = serde_json::from_str(contract::SETTINGS_CASES_JSON).unwrap();
        let mut settings = object(&codec::decode(json!({})).unwrap());
        for case in cases["patches"].as_array().unwrap() {
            let payload = json!({ "patch": case["patch"] });
            let Ok(payload) = codec::payload("server.updateSettings", &payload) else {
                continue;
            };
            let patch = object(&payload["patch"]);
            assert_eq!(
                json!(scopes::for_patch(&patch)),
                case["scopes"],
                "{}",
                case["patch"]
            );
            let encoded = codec::encode(apply(&settings, patch).into()).unwrap();
            for (key, value) in case["settings"].as_object().unwrap() {
                assert_eq!(
                    encoded[key].to_string(),
                    value.to_string(),
                    "{key} after {}",
                    case["patch"]
                );
            }
            assert_eq!(encoded.to_string(), case["settings"].to_string());
            settings = object(&codec::decode(encoded).unwrap());
        }
    }
}
