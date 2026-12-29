//! Server settings: the defaults from the contract, overlaid with what the
//! user saved in `settings.json`, and the copy of them a client may see.
//!
//! The document sent to clients is kept as JSON, exactly as merged. The
//! generated types check it and give typed access, but are never serialized
//! back, because they turn `null` into an absent key and integers into floats.

use std::fmt;
use std::path::Path;
use std::sync::LazyLock;

use contract::settings::ServerSettings;
use serde_json::{Map, Value};

/// What a client sees in place of a saved secret.
pub const SECRET_REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

pub const CLIENT_CAPABILITIES_QUERY_PARAM: &str = "clientCapabilities";
const SECRET_REFERENCES_CAPABILITY: &str = "settingsSecretReferences";
const HTTP_USAGE_LIMIT_SOURCES_CAPABILITY: &str = "httpUsageLimitSources";

/// Settings holding one whole value: a saved one replaces the default instead
/// of being merged into it. Settings that default to `null` join them.
const ATOMIC_KEYS: [&str; 8] = [
    "backgroundActivity",
    "automaticGitFetchInterval",
    "providerHealthRefreshInterval",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
    "textGenerationModelSelection",
    "fallbackModelSelection",
    "pullRequestMergeMethod",
];

static DEFAULTS: LazyLock<Map<String, Value>> =
    LazyLock::new(|| parse_object(contract::SETTINGS_DEFAULTS_JSON));
static SECRET_FIELDS: LazyLock<Map<String, Value>> =
    LazyLock::new(|| parse_object(contract::SETTINGS_SECRETS_JSON));
/// Every settings key, in the order the contract declares them.
static KNOWN_KEYS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let schema = parse_object(contract::SETTINGS_SCHEMA_JSON);
    let properties = schema["properties"].as_object().expect("schema properties");
    properties.keys().cloned().collect()
});

fn parse_object(json: &str) -> Map<String, Value> {
    match serde_json::from_str(json).expect("contract data is JSON") {
        Value::Object(object) => object,
        _ => panic!("contract data is an object"),
    }
}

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

/// Why a settings file was set aside in favour of the defaults.
#[derive(Debug, PartialEq)]
pub enum Unreadable {
    Io(String),
    NotAnObject(String),
    DoesNotFit(String),
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(reason) => write!(f, "could not be read: {reason}"),
            Self::NotAnObject(reason) => write!(f, "is not a JSON object: {reason}"),
            Self::DoesNotFit(reason) => write!(f, "does not fit the settings schema: {reason}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    document: Map<String, Value>,
}

impl Settings {
    pub fn defaults() -> Self {
        Self {
            document: DEFAULTS.clone(),
        }
    }

    /// The defaults overlaid with a settings file's contents. Keys the schema
    /// does not know are dropped at the top level.
    pub fn from_file_text(text: &str) -> Result<Self, Unreadable> {
        let saved = match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(saved)) => saved,
            Ok(_) => return Err(Unreadable::NotAnObject("another JSON value".into())),
            Err(error) => return Err(Unreadable::NotAnObject(error.to_string())),
        };
        let mut merged = DEFAULTS.clone();
        for (key, value) in saved {
            overlay(&mut merged, key, value);
        }
        // Keep the keys the schema knows, in its order, as the original's
        // encoder writes them.
        let document: Map<String, Value> = KNOWN_KEYS
            .iter()
            .filter_map(|key| Some((key.clone(), merged.remove(key)?)))
            .collect();
        serde_json::from_value::<ServerSettings>(Value::Object(document.clone()))
            .map_err(|error| Unreadable::DoesNotFit(error.to_string()))?;
        Ok(Self { document })
    }

    /// Reads `<state dir>/settings.json`. A missing file means the defaults; a
    /// file that cannot be used also means the defaults, with the reason.
    pub fn load(state_dir: &Path) -> (Self, Option<Unreadable>) {
        match std::fs::read_to_string(state_dir.join("settings.json")) {
            Ok(text) => match Self::from_file_text(&text) {
                Ok(settings) => (settings, None),
                Err(unreadable) => (Self::defaults(), Some(unreadable)),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Self::defaults(), None),
            Err(error) => (Self::defaults(), Some(Unreadable::Io(error.to_string()))),
        }
    }

    /// One setting as the file and the defaults leave it.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.document.get(key)
    }

    /// Typed access for server code. Never serialize this back to a client.
    pub fn typed(&self) -> ServerSettings {
        serde_json::from_value(Value::Object(self.document.clone()))
            .expect("checked when the settings were built")
    }

    /// The settings as one client may see them: secrets blanked, and shapes
    /// an older client cannot decode left out.
    pub fn for_client(&self, client: SettingsClient) -> Value {
        let mut document = self.document.clone();
        redact_secret_fields(&mut document, client);
        redact_mcp_variables(&mut document);
        if let Some(Value::Object(observability)) = document.get_mut("observability") {
            for key in ["otlpTracesUrl", "otlpMetricsUrl", "otlpLogsUrl"] {
                if let Some(Value::String(url)) = observability.get_mut(key) {
                    *url = redact_url(url);
                }
            }
        }
        // This server has loaded no secret provider, so it can vouch for no
        // provider's config; a client gets the entry without it.
        for entry in entries_mut(&mut document, "secretProviders") {
            entry.remove("config");
        }
        if !client.http_usage_limit_sources
            && let Some(Value::Object(sources)) = document.get_mut("usageLimitSources")
        {
            sources
                .retain(|_, source| source.get("kind").and_then(Value::as_str) == Some("cliproxy"));
        }
        Value::Object(document)
    }
}

/// Settings sent field by field in the sparse form.
static NESTED_KEYS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let data = parse_object(contract::STARTUP_JSON);
    serde_json::from_value(data["nestedSettings"].clone()).expect("a list of keys")
});

/// Older per-project settings a client works out from `projectSettingsOverrides`.
const LEGACY_PROJECT_OVERRIDES: [(&str, &str); 3] = [
    (
        "projectAgentBrowserAccessOverrides",
        "enableAgentBrowserAccess",
    ),
    ("projectAutoPullOverrides", "defaultAutoPull"),
    ("projectScriptOverrides", "defaultProjectScripts"),
];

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

fn is_atomic(key: &str) -> bool {
    ATOMIC_KEYS.contains(&key) || DEFAULTS.get(key).is_some_and(Value::is_null)
}

fn overlay(target: &mut Map<String, Value>, key: String, value: Value) {
    match (target.get_mut(&key), value) {
        (Some(Value::Object(existing)), Value::Object(saved)) if !is_atomic(&key) => {
            for (key, value) in saved {
                overlay(existing, key, value);
            }
        }
        (_, value) => {
            target.insert(key, value);
        }
    }
}

/// The object-valued entries of the record (or list) stored under `key`.
fn entries_mut<'a>(
    document: &'a mut Map<String, Value>,
    key: &str,
) -> Vec<&'a mut Map<String, Value>> {
    let values: Vec<&mut Value> = match document.get_mut(key) {
        Some(Value::Object(record)) => record.values_mut().collect(),
        Some(Value::Array(list)) => list.iter_mut().collect(),
        _ => Vec::new(),
    };
    values
        .into_iter()
        .filter_map(Value::as_object_mut)
        .collect()
}

fn secret_fields(group: &str) -> Vec<&'static str> {
    list_of(SECRET_FIELDS.get(group))
}

fn list_of(value: Option<&'static Value>) -> Vec<&'static str> {
    let items = value
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    items.iter().filter_map(Value::as_str).collect()
}

fn redact_secret_fields(document: &mut Map<String, Value>, client: SettingsClient) {
    let redact = |fields: &mut Map<String, Value>, names: &[&str]| {
        for name in names {
            if let Some(value) = fields.get_mut(*name) {
                *value = redact_secret_value(value.take(), client);
            }
        }
    };
    for instance in entries_mut(document, "providerInstances") {
        let driver = instance
            .get("driver")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let names = list_of(
            SECRET_FIELDS
                .get("providerConfig")
                .and_then(|by| by.get(driver)),
        );
        if let Some(Value::Object(config)) = instance.get_mut("config") {
            redact(config, &names);
        }
        if let Some(Value::Array(environment)) = instance.get_mut("environment") {
            for variable in environment.iter_mut().filter_map(Value::as_object_mut) {
                redact_environment_variable(variable);
            }
        }
    }
    if let Some(Value::Object(hosts)) = document.get_mut("sourceControlHosts") {
        for (kind, fields) in hosts.iter_mut() {
            let names = list_of(
                SECRET_FIELDS
                    .get("sourceControlHosts")
                    .and_then(|by| by.get(kind)),
            );
            if let Value::Object(fields) = fields {
                redact(fields, &names);
            }
        }
    }
    for group in [
        "usageLimitSources",
        "textGenerators",
        "easDeviceHosts",
        "simlockDeviceHosts",
    ] {
        let names = secret_fields(group);
        for entry in entries_mut(document, group) {
            redact(entry, &names);
        }
    }
    if let Some(Value::Object(credentials)) = document.get_mut("cloudSpeechCredentials") {
        redact(credentials, &secret_fields("cloudSpeechCredentials"));
    }
}

/// A secret field holds a literal, a reference to a secret kept elsewhere, or
/// one of either per server host.
fn redact_secret_value(value: Value, client: SettingsClient) -> Value {
    let literal = |text: &str| Value::from(if text.is_empty() { "" } else { SECRET_REDACTED });
    let reference = |reference: Value| {
        if client.secret_references {
            reference
        } else {
            Value::from(SECRET_REDACTED)
        }
    };
    match value {
        Value::String(text) => literal(&text),
        value if is_secret_reference(&value) => reference(value),
        Value::Object(by_host) => {
            let host = |host: &str| host.trim().to_lowercase();
            let (references, others): (Vec<_>, Vec<_>) = by_host
                .into_iter()
                .partition(|(_, entry)| is_secret_reference(entry));
            let mut redacted = Map::new();
            for (name, entry) in references {
                redacted.insert(host(&name), reference(entry));
            }
            for (name, entry) in others {
                if let Value::String(text) = entry {
                    redacted.insert(host(&name), literal(&text));
                }
            }
            Value::Object(redacted)
        }
        _ => Value::Object(Map::new()),
    }
}

/// `{provider, reference}`, both well-formed: the name of a secret, not a secret.
fn is_secret_reference(value: &Value) -> bool {
    let trimmed = |text: &str| {
        !text.is_empty()
            && text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}') == text
    };
    let text = |key| value.get(key).and_then(Value::as_str);
    let (Some(provider), Some(reference)) = (text("provider"), text("reference")) else {
        return false;
    };
    let slug = provider.len() <= 64
        && provider.starts_with(|c: char| c.is_ascii_alphanumeric())
        && provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let path = trimmed(reference)
        && reference.encode_utf16().count() <= 1024
        && !reference.contains(['\r', '\n']);
    slug && path
}

/// A provider's environment variable. Anything not marked non-sensitive is
/// treated as a secret.
fn redact_environment_variable(variable: &mut Map<String, Value>) {
    let was_redacted = variable.remove("valueRedacted") == Some(Value::Bool(true));
    let Some(Value::String(text)) = variable.get("value") else {
        return; // A reference to a secret, which is not itself secret.
    };
    if variable.get("sensitive") != Some(&Value::Bool(false)) {
        let redacted = was_redacted || !text.is_empty();
        variable.insert("value".into(), Value::from(""));
        if redacted {
            variable.insert("valueRedacted".into(), Value::Bool(true));
        }
    }
}

fn redact_mcp_variables(document: &mut Map<String, Value>) {
    for server in entries_mut(document, "mcpServers") {
        redact_mcp_server(server);
    }
    for overrides in entries_mut(document, "projectSettingsOverrides") {
        for server in entries_mut(overrides, "mcpServers") {
            redact_mcp_server(server);
        }
    }
}

fn redact_mcp_server(server: &mut Map<String, Value>) {
    let Some(Value::Object(transport)) = server.get_mut("transport") else {
        return;
    };
    for list in ["env", "headers"] {
        if let Some(Value::Array(variables)) = transport.get_mut(list) {
            variables
                .iter_mut()
                .filter_map(Value::as_object_mut)
                .for_each(redact_mcp_variable);
        }
    }
    if let Some(Value::Object(oauth)) = transport.get_mut("oauth")
        && let Some(Value::Object(secret)) = oauth.get_mut("clientSecret")
    {
        redact_mcp_variable(secret);
    }
}

fn redact_mcp_variable(variable: &mut Map<String, Value>) {
    if variable.get("sensitive") == Some(&Value::Bool(false)) {
        variable.remove("valueRedacted");
        return;
    }
    let had_value = variable
        .get("value")
        .is_some_and(|value| value.as_str() != Some(""));
    variable.insert("value".into(), Value::from(""));
    if had_value || variable.get("valueRedacted") == Some(&Value::Bool(true)) {
        variable.insert("valueRedacted".into(), Value::Bool(true));
    }
}

/// `url` with its userinfo and every query value replaced, for an address an
/// operator configured, where a credential can sit under any parameter name.
/// Everything else keeps its original spelling.
pub fn redact_url(url: &str) -> String {
    let url = if url.contains('@') {
        redact_userinfo(url)
    } else {
        url.to_owned()
    };
    let Some(query_start) = url.find('?') else {
        return url;
    };
    let hash_start = url.find('#');
    if hash_start.is_some_and(|hash| hash < query_start) {
        return url;
    }
    let query_end = hash_start.unwrap_or(url.len());
    let query: Vec<String> = url[query_start + 1..query_end]
        .split('&')
        .map(|part| match part.find('=') {
            Some(index) => format!("{}REDACTED", &part[..=index]),
            None => part.to_owned(),
        })
        .collect();
    format!(
        "{}{}{}",
        &url[..=query_start],
        query.join("&"),
        &url[query_end..]
    )
}

fn redact_userinfo(url: &str) -> String {
    // Browsers drop tabs, newlines and leading spaces before parsing; do the
    // same to find the userinfo, keeping each character's place in `url`.
    let mut seen_any = false;
    let normalized: Vec<(usize, char)> = url
        .char_indices()
        .filter(|&(_, c)| {
            let skipped = matches!(c, '\t' | '\n' | '\r') || (!seen_any && c <= ' ');
            seen_any |= !skipped;
            !skipped
        })
        .collect();
    let at = |index: usize| normalized.get(index).map(|&(_, c)| c);
    let is_slash = |c: Option<char>| matches!(c, Some('/' | '\\'));

    // Where the authority starts, and whether the scheme is one whose
    // authority a backslash also ends.
    let scheme_end = normalized.iter().position(|&(_, c)| c == ':');
    let scheme: String = normalized[..scheme_end.unwrap_or(0)]
        .iter()
        .map(|&(_, c)| c.to_ascii_lowercase())
        .collect();
    let (start, special) = if let Some(colon) = scheme_end
        && matches!(scheme.as_str(), "http" | "https" | "ftp" | "ws" | "wss")
    {
        let mut start = colon + 1;
        while is_slash(at(start)) {
            start += 1;
        }
        (start, true)
    } else if let Some(colon) = scheme_end
        && scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
        && at(colon + 1) == Some('/')
        && at(colon + 2) == Some('/')
    {
        (colon + 3, false)
    } else if is_slash(at(0)) && is_slash(at(1)) {
        let mut start = 2;
        while is_slash(at(start)) {
            start += 1;
        }
        (start, true)
    } else {
        return url.to_owned();
    };

    let ends_authority = |c: char| matches!(c, '/' | '?' | '#') || (special && c == '\\');
    let rest = &normalized[start.min(normalized.len())..];
    let end = rest
        .iter()
        .position(|&(_, c)| ends_authority(c))
        .unwrap_or(rest.len());
    match rest[..end].iter().rposition(|&(_, c)| c == '@') {
        Some(userinfo_end) => format!(
            "{}REDACTED:REDACTED{}",
            &url[..rest[0].0],
            &url[rest[userinfo_end].0..]
        ),
        None => url.to_owned(),
    }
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
        Settings::from_file_text(&saved.to_string()).unwrap()
    }

    #[test]
    fn an_empty_file_gives_the_contract_defaults() {
        assert_eq!(settings(json!({})), Settings::defaults());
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
        let document = &saved.document;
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
            json!({ "profile": "battery-saver" })
        );
        assert!(!document.contains_key("notASetting"));
        assert_eq!(saved.typed().branch_name_prefix.as_deref(), Some("mine"));
    }

    #[test]
    fn a_file_that_cannot_be_used_is_reported() {
        assert!(matches!(
            Settings::from_file_text("[]"),
            Err(Unreadable::NotAnObject(_))
        ));
        assert!(matches!(
            Settings::from_file_text("{"),
            Err(Unreadable::NotAnObject(_))
        ));
        assert!(matches!(
            Settings::from_file_text(r#"{"branchNamePrefix": 7}"#),
            Err(Unreadable::DoesNotFit(_))
        ));
    }

    #[test]
    fn no_saved_secret_reaches_a_client() {
        let mut saved = Settings::defaults();
        let document = &mut saved.document;
        document.insert(
            "providerInstances".into(),
            json!({
                "ag": {
                    "driver": "antigravity",
                    "config": { "apiKey": "sk-live", "binaryPath": "/bin/ag" },
                    "environment": [
                        { "name": "TOKEN", "value": "abc", "sensitive": true },
                        { "name": "EMPTY", "value": "", "sensitive": true },
                        { "name": "REGION", "value": "eu", "sensitive": false, "valueRedacted": true },
                        { "name": "NAMED", "value": { "provider": "op", "reference": "vault/x" }, "sensitive": true },
                    ],
                },
                "oc": { "driver": "opencode", "config": { "serverPassword": { "provider": "op", "reference": "vault/pw" } } },
            }),
        );
        document.insert(
            "sourceControlHosts".into(),
            json!({ "github": { "tokens": { " GitHub.com ": "ghp_x", "ghe.test": "" } }, "gitcafe": { "token": "t" } }),
        );
        document.insert(
            "cloudSpeechCredentials".into(),
            json!({ "openai": "sk-o", "xai": "" }),
        );
        document.insert(
            "mcpServers".into(),
            json!({
                "local": { "transport": { "type": "stdio", "env": [{ "name": "K", "value": "v", "sensitive": true }] } },
                "remote": { "transport": {
                    "type": "http",
                    "headers": [{ "name": "X", "value": "plain", "sensitive": false }],
                    "oauth": { "clientSecret": { "value": "shh", "sensitive": true } },
                } },
            }),
        );
        document.insert(
            "observability".into(),
            json!({ "otlpTracesUrl": "https://user:pw@otlp.test/v1?key=abc&plain#frag", "otlpMetricsUrl": "", "otlpLogsUrl": "" }),
        );
        document.insert(
            "secretProviders".into(),
            json!({ "op": { "kind": "onepassword", "config": { "token": "x" } } }),
        );
        document.insert(
            "usageLimitSources".into(),
            json!({ "a": { "kind": "cliproxy", "managementKey": "mk" }, "b": { "kind": "http", "managementKey": "mk2" } }),
        );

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
            "mk",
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
                { "name": "NAMED", "value": { "provider": "op", "reference": "vault/x" }, "sensitive": true },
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
            json!({ "openai": SECRET_REDACTED, "xai": "" })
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
            json!({ "op": { "kind": "onepassword" } })
        );
        assert_eq!(
            seen["usageLimitSources"],
            json!({ "a": { "kind": "cliproxy", "managementKey": SECRET_REDACTED } })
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

    /// Expected values are what the original's `redactUrl` returned for these inputs.
    #[test]
    fn url_redaction_matches_the_reference_cases() {
        for (url, expected) in [
            ("https://otlp.test/v1/traces", "https://otlp.test/v1/traces"),
            (
                "https://otlp.test/?a=1&b=&c",
                "https://otlp.test/?a=REDACTED&b=REDACTED&c",
            ),
            ("https://u:p@h.test/x", "https://REDACTED:REDACTED@h.test/x"),
            (
                "HTTP:\\\\u@h.test\\x@y",
                "HTTP:\\\\REDACTED:REDACTED@h.test\\x@y",
            ),
            (" \thttps://u@h.test", " \thttps://REDACTED:REDACTED@h.test"),
            (
                "custom://u:p@h/x?k=v",
                "custom://REDACTED:REDACTED@h/x?k=REDACTED",
            ),
            ("//u@h.test/p", "//REDACTED:REDACTED@h.test/p"),
            ("mailto:someone@h.test", "mailto:someone@h.test"),
            ("https://h.test/a@b", "https://h.test/a@b"),
            ("https://h.test/#frag?x=1", "https://h.test/#frag?x=1"),
            ("ht\ntps://u@h/", "ht\ntps://REDACTED:REDACTED@h/"),
            ("foo:u@h", "foo:u@h"),
            ("https:u@h/x", "https:REDACTED:REDACTED@h/x"),
            ("\\\\/u@h", "\\\\/REDACTED:REDACTED@h"),
            ("custom:\\\\u@h", "custom:\\\\u@h"),
        ] {
            assert_eq!(redact_url(url), expected, "{url}");
        }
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
        let settings = Settings::from_file_text(
            r#"{
                "environmentName": "Lab",
                "observability": { "otlpTracesUrl": "http://h/" },
                "projectSettingsOverrides": { "p": { "defaultAutoPull": true } },
                "projectAutoPullOverrides": { "p": true }
            }"#,
        )
        .unwrap()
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
