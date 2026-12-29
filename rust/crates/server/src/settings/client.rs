//! Settings as a client may see them, and the short forms it can expand.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::redact_url::redact_url;
use super::secrets::{self, Kept, SECRET_REDACTED};
use super::{Document, LEGACY_PROJECT_OVERRIDES, Settings, codec, mcp_secrets};

pub const CLIENT_CAPABILITIES_QUERY_PARAM: &str = "clientCapabilities";
const SECRET_REFERENCES_CAPABILITY: &str = "settingsSecretReferences";
const HTTP_USAGE_LIMIT_SOURCES_CAPABILITY: &str = "httpUsageLimitSources";

static DEFAULTS: LazyLock<Document> = LazyLock::new(|| {
    serde_json::from_str(contract::SETTINGS_DEFAULTS_JSON).expect("contract data")
});

/// What the connected client can decode, from its `clientCapabilities`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SettingsClient {
    /// Understands a secret field that names a secret instead of holding one.
    pub secret_references: bool,
    /// Understands usage-limit sources other than the original kind.
    pub http_usage_limit_sources: bool,
}

impl SettingsClient {
    pub fn from_capabilities(capabilities: Option<&str>) -> Self {
        let has = |name| capabilities.is_some_and(|list| list.split(',').any(|item| item == name));
        Self {
            secret_references: has(SECRET_REFERENCES_CAPABILITY),
            http_usage_limit_sources: has(HTTP_USAGE_LIMIT_SOURCES_CAPABILITY),
        }
    }
}

const OBSERVABILITY_URLS: [&str; 3] = ["otlpTracesUrl", "otlpMetricsUrl", "otlpLogsUrl"];

/// A client shown a saved address redacted can send that form back; it keeps
/// the saved one.
pub(super) fn restore_echoed_urls(current: &Document, next: &mut Document) {
    let saved = &current["observability"];
    for key in OBSERVABILITY_URLS {
        let saved = saved[key].as_str().unwrap_or_default();
        if let Some(Value::String(url)) = next["observability"].get_mut(key)
            && *url == redact_url(saved)
        {
            *url = saved.to_owned();
        }
    }
}

impl Settings {
    /// The settings as one client may see them: secrets blanked, and shapes
    /// an older client cannot decode left out.
    pub fn for_client(&self, client: SettingsClient) -> Value {
        let mut settings = (*self.0).clone();
        secrets::map(&mut settings, &mut |secret| match secret.sensitive {
            true if secret.redacted || !secret.value.is_empty() => Kept::stored(),
            true => Kept::plain(""),
            false => Kept::plain(secret.value),
        });
        if !client.secret_references {
            secrets::replace_values(&mut settings, &mut |value, _| {
                value.is_object().then(|| SECRET_REDACTED.into())
            });
        }
        mcp_secrets::redact(&mut settings);
        for key in OBSERVABILITY_URLS {
            if let Some(Value::String(url)) = settings["observability"].get_mut(key) {
                *url = redact_url(url);
            }
        }
        // A newer kind's config may hold credentials this build cannot tell apart.
        let providers = settings
            .get_mut("secretProviders")
            .and_then(Value::as_object_mut);
        for entry in providers.into_iter().flat_map(Map::values_mut) {
            if !codec::known_secret_provider(entry["kind"].as_str().unwrap_or_default())
                && let Some(entry) = entry.as_object_mut()
            {
                entry.shift_remove("config");
            }
        }
        if !client.http_usage_limit_sources
            && let Some(Value::Object(sources)) = settings.get_mut("usageLimitSources")
        {
            sources.retain(|_, source| source["kind"] == "cliproxy");
        }
        codec::encode(settings.into()).unwrap_or_else(|reason| {
            eprintln!("the settings could not be sent, so the defaults are: {reason}");
            Value::Object(DEFAULTS.clone())
        })
    }
}

/// The settings patch that takes a client from one short form to the next.
pub fn difference(previous: &Value, next: &Value) -> Value {
    let (previous, next) = (sparse(previous), sparse(next));
    let entries = |value: &Value| value.as_object().cloned().unwrap_or_default();
    let set = entries(&next).into_iter();
    let set: Document = set
        .filter(|(key, value)| previous.get(key) != Some(value))
        .collect();
    let reset = entries(&previous).into_iter().map(|(key, _)| key);
    let reset: Vec<String> = reset.filter(|key| next.get(key).is_none()).collect();
    match reset.is_empty() {
        true => json!({ "set": set }),
        false => json!({ "set": set, "reset": reset }),
    }
}

/// Settings sent field by field in the sparse form.
static NESTED_KEYS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let data: Value = serde_json::from_str(contract::STARTUP_JSON).expect("contract data");
    serde_json::from_value(data["nestedSettings"].clone()).expect("a list of keys")
});

/// Only what differs from the defaults, for a client that has the same ones.
pub fn sparse(settings: &Value) -> Value {
    let mut kept = Map::new();
    for (key, value) in settings.as_object().into_iter().flatten() {
        let legacy = LEGACY_PROJECT_OVERRIDES
            .iter()
            .find(|(name, _)| name == key);
        if let Some((_, field)) = legacy {
            let by_project = settings["projectSettingsOverrides"].as_object();
            let derived: Map<String, Value> = by_project
                .into_iter()
                .flatten()
                .filter_map(|(id, entry)| Some((id.clone(), entry.get(field)?.clone())))
                .collect();
            if *value != Value::Object(derived) {
                kept.insert(key.clone(), value.clone());
            }
            continue;
        }
        let default = DEFAULTS.get(key);
        match (value, default) {
            (Value::Object(fields), Some(Value::Object(defaults))) if NESTED_KEYS.contains(key) => {
                let differing: Map<String, Value> = fields
                    .iter()
                    .filter(|(name, value)| defaults.get(*name) != Some(value))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                if !differing.is_empty() {
                    kept.insert(key.clone(), differing.into());
                }
            }
            _ if Some(value) != default => {
                kept.insert(key.clone(), value.clone());
            }
            _ => {}
        }
    }
    kept.into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const OLD_CLIENT: SettingsClient = SettingsClient {
        secret_references: false,
        http_usage_limit_sources: false,
    };
    const NEW_CLIENT: SettingsClient = SettingsClient {
        secret_references: true,
        http_usage_limit_sources: true,
    };

    fn settings(saved: Value) -> Settings {
        Settings::of_file(&saved.to_string())
    }

    #[test]
    fn an_empty_file_gives_the_contract_defaults() {
        assert_eq!(
            Settings::defaults().for_client(NEW_CLIENT),
            serde_json::from_str::<Value>(contract::SETTINGS_DEFAULTS_JSON).unwrap()
        );
    }

    #[test]
    fn saved_values_overlay_the_defaults() {
        let saved = settings(json!({
            "branchNamePrefix": "mine",
            "storageCleanup": { "logsAfterDays": 3 },
            "backgroundActivity": { "profile": "battery-saver" },
            "notASetting": true,
        }));
        let document = &saved.0;
        assert_eq!(document["branchNamePrefix"], "mine");
        // A struct keeps the defaults of the keys the file leaves out.
        assert_eq!(document["storageCleanup"]["logsAfterDays"], 3);
        assert!(
            document["storageCleanup"]
                .get("worktreeAfterDays")
                .is_some()
        );
        // An atomic setting is replaced whole.
        assert_eq!(
            document["backgroundActivity"],
            json!({ "schemaVersion": 1, "profile": "battery-saver", "overrides": {} })
        );
        assert!(!document.contains_key("notASetting"));
    }

    #[test]
    fn no_saved_secret_reaches_a_client() {
        let mut document = json!({});
        document["providerInstances"] = json!({
            "ag": {
                "driver": "antigravity",
                "config": { "apiKey": "sk-live", "binaryPath": "/bin/ag" },
                "environment": [
                    { "name": "TOKEN", "value": "abc", "sensitive": true },
                    { "name": "EMPTY", "value": "", "sensitive": true },
                    { "name": "REGION", "value": "eu", "sensitive": false, "valueRedacted": true },
                    { "name": "NAMED", "value": "", "sensitive": true, "secret": { "provider": "op", "reference": "vault/x" } },
                ],
            },
            "oc": { "driver": "opencode", "config": { "serverPassword": { "provider": "op", "reference": "vault/pw" } } },
        });
        document["sourceControlHosts"] = json!({ "github": { "tokens": { " GitHub.com ": "ghp_x", "ghe.test": "" } }, "gitcafe": { "token": "t" } });
        document["cloudSpeechCredentials"] = json!({ "openai": "sk-o", "xai": "" });
        document["mcpServers"] = json!({
            "local": { "transport": { "type": "stdio", "command": "run", "env": [{ "name": "K", "value": "v", "sensitive": true }] } },
            "remote": { "transport": {
                "type": "http", "url": "http://a/",
                "headers": [{ "name": "X", "value": "plain", "sensitive": false }],
                "oauth": { "clientId": "c", "clientSecret": { "value": "shh", "sensitive": true } },
            } },
        });
        document["observability"] = json!({ "otlpTracesUrl": "https://user:pw@otlp.test/v1?key=abc&plain#frag", "otlpMetricsUrl": "", "otlpLogsUrl": "" });
        document["secretProviders"] =
            json!({ "op": { "kind": "onepassword", "label": "V", "config": { "token": "x" } } });
        document["usageLimitSources"] = json!({ "a": { "kind": "cliproxy", "url": "http://a", "managementKey": "mk" }, "b": { "kind": "http", "url": "http://b", "managementKey": "mk2" } });

        let saved = settings(document);
        let seen = saved.for_client(OLD_CLIENT);
        let text = seen.to_string();
        for secret in [
            "sk-live",
            "abc",
            "ghp_x",
            "sk-o",
            "shh",
            "\"v\"",
            "pw@",
            "\"mk\"",
            "vault/pw",
            "\"token\":\"x\"",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        let instance = &seen["providerInstances"]["ag"];
        assert_eq!(
            instance["config"],
            json!({ "apiKey": SECRET_REDACTED, "binaryPath": "/bin/ag" })
        );
        assert_eq!(
            instance["environment"],
            json!([
                { "name": "TOKEN", "value": "", "sensitive": true, "valueRedacted": true },
                { "name": "EMPTY", "value": "", "sensitive": true },
                { "name": "REGION", "value": "eu", "sensitive": false },
                { "name": "NAMED", "value": "", "sensitive": true, "secret": { "provider": "op", "reference": "vault/x" } },
            ])
        );
        assert_eq!(
            seen["providerInstances"]["oc"]["config"]["serverPassword"],
            SECRET_REDACTED
        );
        assert_eq!(
            seen["sourceControlHosts"]["github"]["tokens"],
            json!({ "github.com": SECRET_REDACTED, "ghe.test": "" })
        );
        assert_eq!(
            seen["cloudSpeechCredentials"],
            json!({ "openai": SECRET_REDACTED, "xai": "", "openrouter": "", "elevenlabs": "" })
        );
        assert_eq!(
            seen["mcpServers"]["local"]["transport"]["env"][0],
            json!({ "name": "K", "value": "", "sensitive": true, "valueRedacted": true })
        );
        assert_eq!(
            seen["mcpServers"]["remote"]["transport"]["headers"][0]["value"],
            "plain"
        );
        assert_eq!(
            seen["observability"]["otlpTracesUrl"],
            "https://REDACTED:REDACTED@otlp.test/v1?key=REDACTED&plain#frag"
        );
        assert_eq!(
            seen["secretProviders"],
            json!({ "op": { "kind": "onepassword", "label": "V" } })
        );
        assert_eq!(
            seen["usageLimitSources"],
            json!({ "a": { "kind": "cliproxy", "url": "http://a", "managementKey": SECRET_REDACTED, "enabled": true } })
        );

        // A newer client is shown where a secret is kept, never the secret.
        let seen = saved.for_client(NEW_CLIENT);
        assert_eq!(
            seen["providerInstances"]["oc"]["config"]["serverPassword"],
            json!({ "provider": "op", "reference": "vault/pw" })
        );
        assert_eq!(
            seen["usageLimitSources"]["b"]["managementKey"],
            SECRET_REDACTED
        );
    }

    #[test]
    fn client_capabilities_come_from_the_query() {
        assert_eq!(SettingsClient::from_capabilities(None), OLD_CLIENT);
        assert_eq!(
            SettingsClient::from_capabilities(Some(
                "x,settingsSecretReferences,httpUsageLimitSources"
            )),
            NEW_CLIENT
        );
    }

    #[test]
    fn the_sparse_form_holds_only_what_a_client_cannot_work_out() {
        let client = SettingsClient::default();
        assert_eq!(
            sparse(&Settings::defaults().for_client(client)),
            serde_json::json!({})
        );
        let settings = Settings::of_file(
            r#"{
                "environmentName": "Lab",
                "observability": { "otlpTracesUrl": "http://h/" },
                "projectSettingsOverrides": { "p": { "defaultAutoPull": true } },
                "projectAutoPullOverrides": { "p": true }
            }"#,
        )
        .for_client(client);
        let sent = sparse(&settings);
        assert_eq!(sent["environmentName"], "Lab");
        assert_eq!(sent["observability"].as_object().unwrap().len(), 1);
        assert!(sent.get("projectSettingsOverrides").is_some());
        assert!(sent.get("projectAutoPullOverrides").is_none());
        let mut differing = settings;
        differing["projectAutoPullOverrides"] = serde_json::json!({ "p": false });
        assert_eq!(
            sparse(&differing)["projectAutoPullOverrides"]["p"],
            Value::Bool(false)
        );
    }
}
