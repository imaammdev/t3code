//! Server settings: the defaults from the contract overlaid with what the user
//! saved in `settings.json`, kept up to date with that file, and the copy of
//! them a client may see.
//!
//! They stay JSON throughout, read and written by the original's own schemas,
//! which `codec` walks. Everything else here is what the original does between
//! reading and writing.

mod activity;
mod client;
mod codec;
mod file;
mod mcp_secrets;
mod migrations;
mod patch;
mod providers;
mod redact_url;
pub mod scopes;
mod secrets;
mod store;

use std::sync::{Arc, LazyLock};

use serde_json::{Map, Value};

pub use client::{CLIENT_CAPABILITIES_QUERY_PARAM, SettingsClient, difference, sparse};
pub use codec::{keybinding_entries, keybinding_rule, payload};
pub use providers::is_enabled;
pub use store::{SettingsError, SettingsStore};

pub(crate) type Document = Map<String, Value>;

const NULL: Value = Value::Null;

/// Presets, fallbacks and key lists of the original.
static RULES: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::SETTINGS_RULES_JSON).expect("contract data"));
/// The settings of an empty file, as the server holds them.
static DEFAULTS: LazyLock<Document> =
    LazyLock::new(|| patch::object(&codec::decode(Map::new().into()).expect("contract data")));

/// Older per-project settings worked out from `projectSettingsOverrides`.
const LEGACY_PROJECT_OVERRIDES: [(&str, &str); 3] = [
    (
        "projectAgentBrowserAccessOverrides",
        "enableAgentBrowserAccess",
    ),
    ("projectAutoPullOverrides", "defaultAutoPull"),
    ("projectScriptOverrides", "defaultProjectScripts"),
];

fn field<'a>(settings: &'a Document, key: &str) -> &'a Value {
    settings.get(key).unwrap_or(&NULL)
}

fn keys_of(value: &Value) -> impl Iterator<Item = &String> {
    value.as_object().into_iter().flat_map(Map::keys)
}

fn names_in(list: &Value) -> Vec<&str> {
    let names = list.as_array().map(Vec::as_slice).unwrap_or_default();
    names.iter().filter_map(Value::as_str).collect()
}

/// The settings in force. They hold secrets, so they are never printed or sent;
/// a client gets [`Settings::for_client`].
#[derive(Clone)]
pub struct Settings(Arc<Document>);

impl Settings {
    fn new(settings: Document) -> Self {
        Self(Arc::new(settings))
    }

    pub fn defaults() -> Self {
        Self::new(DEFAULTS.clone())
    }

    /// What to act on when the settings cannot be read.
    pub fn unreadable() -> Self {
        Self::new(file::unreadable())
    }

    pub fn get(&self, key: &str) -> &Value {
        field(&self.0, key)
    }

    /// A setting as a project has it.
    pub fn of_project(&self, project: &str, key: &str) -> &Value {
        let own = &self.get("projectSettingsOverrides")[project];
        own.get(key).unwrap_or_else(|| self.get(key))
    }

    pub fn allows(&self, project: &str, instance: &str) -> bool {
        providers::is_enabled_for(&self.0, project, instance)
    }

    /// Whether a provider is one that exists, turned on or not.
    pub fn knows_provider(&self, instance: &str) -> bool {
        !self.get("providerInstances")[instance].is_null()
            || !RULES["displayNames"][instance].is_null()
    }

    pub fn git_fetch_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(activity::git_fetch_interval(&self.0))
    }

    pub fn watching(&self) -> crate::presence::Rules {
        activity::watching(&self.0)
    }

    #[cfg(test)]
    pub fn of_file(text: &str) -> Self {
        let read = file::read(text);
        assert_eq!(read.failure, None);
        Self::new(read.settings)
    }
}
