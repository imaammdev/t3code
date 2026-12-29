//! Which permissions a change needs, by what it touches.

use serde_json::{Value, json};

use super::codec;
use super::{Document, NULL, field};

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_object()
        .into_iter()
        .flat_map(serde_json::Map::values)
}

/// Whether a reference to a secret appears anywhere in `value`.
pub fn names_a_secret(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(names_a_secret),
        Value::Object(fields) => {
            codec::is_secret_reference(value) || fields.values().any(names_a_secret)
        }
        _ => false,
    }
}

/// The scopes a decoded settings patch needs, in the order they are checked.
pub fn for_patch(patch: &Document) -> Vec<&'static str> {
    let projects = || values(field(patch, "projectSettingsOverrides"));
    let mut providers = names_a_secret(&patch.clone().into());
    let (mut settings, mut access) = (false, false);
    for key in patch.keys() {
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => access = true,
            "providers"
            | "providerInstances"
            | "usageLimitSources"
            | "textGenerators"
            | "secretProviders"
            | "autoUpdateProviders"
            | "mcpServers" => providers = true,
            "removeProjectMcpServer" | "setProjectMcpServer" => {
                providers = true;
                settings = true;
            }
            _ => settings = true,
        }
    }
    // Removing a secret provider also clears the settings that read from it.
    settings |= values(field(patch, "secretProviders")).any(Value::is_null);
    // A project's own server is a command to run, like a provider's.
    providers |= projects().any(|entry| {
        let servers = entry.get("mcpServers").unwrap_or(&NULL);
        values(servers).any(|server| server.get("transport").is_some())
    });
    // So is a saved script, wherever the patch carries it.
    let scripts = patch.contains_key("defaultProjectScripts")
        || values(field(patch, "projectScriptOverrides")).any(|scripts| !scripts.is_null())
        || projects().any(|entry| entry.get("defaultProjectScripts").is_some());
    let needed = [
        (settings || (!providers && !access), "settings:write"),
        (providers, "providers:manage"),
        (access, "access:write"),
        (scripts, "orchestration:operate"),
    ];
    let needed = needed.into_iter().filter(|(needed, _)| *needed);
    needed.map(|(_, scope)| scope).collect()
}

/// The scopes `server.updateSettings` needs for its decoded payload.
pub fn for_update(payload: &Value) -> Vec<&'static str> {
    let patch = payload["patch"].as_object().cloned().unwrap_or_default();
    if payload.get("providerInstanceMutation").is_none() {
        return for_patch(&patch);
    }
    let mut scopes = if patch.is_empty() {
        Vec::new()
    } else {
        for_patch(&patch)
    };
    if !scopes.contains(&"providers:manage") {
        scopes.push("providers:manage");
    }
    scopes
}

/// The scopes `projects.mutate` needs: saving scripts is also a settings write.
pub fn for_project(mutation: &Value) -> Vec<&'static str> {
    let mut scopes = vec!["orchestration:operate"];
    if mutation["type"] != "project.delete"
        && let Some(scripts) = mutation.get("scripts")
    {
        let patch = json!({ "defaultProjectScripts": scripts });
        for scope in for_patch(patch.as_object().expect("an object")) {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    scopes
}
