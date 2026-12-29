//! `settings.json`: the forms of it the server reads, and the one it writes.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::codec;
use super::patch::object;
use super::{DEFAULTS, Document, NULL, RULES, field, names_in};
use crate::js_value::{ordered, parse_lenient, pretty};

/// Entries under ids that are not valid, by where they sit. They are kept out
/// of the settings, and put back on every write.
#[derive(Clone, Default)]
pub struct Skipped {
    pub ids: Vec<String>,
    top_level: Vec<(&'static str, Document)>,
    projects: Vec<(String, Document)>,
}

/// Keys older versions used, for the migrations.
#[derive(Default)]
pub struct Legacy {
    pub providers: Option<Document>,
    pub bitbucket: Option<Document>,
    pub github: Option<Document>,
}

#[derive(Default)]
pub struct Read {
    pub settings: Document,
    pub legacy: Legacy,
    /// Why the file was set aside, in the original's words.
    pub failure: Option<String>,
    pub skipped: Skipped,
}

/// What the server assumes of a file it cannot read: one that may hold an
/// opt-out, so what is opt-in stays off.
pub fn unreadable() -> Document {
    let mut settings = DEFAULTS.clone();
    settings.extend(object(&RULES["unreadable"]));
    settings
}

pub fn read(text: &str) -> Read {
    let failed = |failure: String| Read {
        settings: unreadable(),
        failure: Some(failure),
        ..Read::default()
    };
    let Some(parsed) = parse_lenient(text) else {
        return failed("Expected a valid JSON string".into());
    };
    let legacy = codec::legacy(parsed.clone());
    let mut file = parsed;
    let skipped = skip_invalid_instances(&mut file);
    read_server_snippets(&mut file);
    read_binary_paths(&mut file);
    let settings = match codec::from_file(file) {
        Ok(settings) => object(&settings),
        Err(failure) => return failed(failure),
    };
    let legacy = match legacy {
        Ok(legacy) => legacy,
        Err(failure) => return failed(failure),
    };
    let of = |key: &str| legacy.get(key).and_then(Value::as_object).cloned();
    Read {
        settings,
        legacy: Legacy {
            providers: of("providers"),
            bitbucket: of("bitbucket"),
            github: of("github"),
        },
        failure: None,
        skipped,
    }
}

/// Takes out what is under an invalid id, so that one bad entry does not
/// discard the whole file.
fn skip_invalid_instances(file: &mut Value) -> Skipped {
    let mut skipped = Skipped::default();
    let mut filter = |entries: Option<&mut Value>| {
        let entries = entries.and_then(Value::as_object_mut)?;
        let (kept, invalid): (Document, Document) = std::mem::take(entries)
            .into_iter()
            .partition(|(id, _)| codec::is_provider_instance_id(id));
        *entries = kept;
        for id in invalid
            .keys()
            .filter(|id| !skipped.ids.contains(id))
            .cloned()
            .collect::<Vec<_>>()
        {
            skipped.ids.push(id);
        }
        (!invalid.is_empty()).then_some(invalid)
    };
    let mut top_level = Vec::new();
    for key in [
        "providerInstances",
        "providerModelPreferences",
        "textGenerators",
    ] {
        top_level.extend(filter(file.get_mut(key)).map(|invalid| (key, invalid)));
    }
    let mut in_projects = Vec::new();
    let projects = file
        .get_mut("projectSettingsOverrides")
        .and_then(Value::as_object_mut);
    for (id, entry) in projects.into_iter().flatten() {
        let invalid = filter(entry.get_mut("providerInstances"));
        in_projects.extend(invalid.map(|invalid| (id.clone(), invalid)));
    }
    skipped.top_level = top_level;
    skipped.projects = in_projects;
    skipped
}

fn put_back(entries: Option<&Value>, skipped: &Document) -> Value {
    let mut entries = object(entries.unwrap_or(&NULL));
    for (id, entry) in skipped {
        if !entries.contains_key(id) {
            entries.insert(id.clone(), entry.clone());
        }
    }
    ordered(entries).into()
}

fn read_server_snippets(file: &mut Value) {
    let servers = |servers: Option<&mut Value>| {
        for (_, entry) in servers.and_then(Value::as_object_mut).into_iter().flatten() {
            if let Some(read) = server_snippet(entry) {
                *entry = read;
            }
        }
    };
    servers(file.get_mut("mcpServers"));
    let projects = file
        .get_mut("projectSettingsOverrides")
        .and_then(Value::as_object_mut);
    for (_, entry) in projects.into_iter().flatten() {
        servers(entry.get_mut("mcpServers"));
    }
}

/// A server written the way other agents' configs write one, as `{command,
/// args, env}` or `{url, headers, oauth}`. Headers and the client secret are
/// often a login, so they read as sensitive.
fn server_snippet(entry: &Value) -> Option<Value> {
    let entry = entry
        .as_object()
        .filter(|entry| !entry.contains_key("transport"))?;
    let variables = |values: &Value, sensitive: bool| match values {
        Value::Object(values) => values
            .iter()
            .map(|(name, value)| {
                let mut variable = json!({ "name": name, "value": value });
                if sensitive {
                    variable["sensitive"] = true.into();
                }
                variable
            })
            .collect(),
        other => other.clone(),
    };
    let mut server = Map::new();
    if let Some(enabled) = entry.get("enabled") {
        server.insert("enabled".into(), enabled.clone());
    } else if entry.get("disabled") == Some(&true.into()) {
        // Other agents' configs write `disabled`.
        server.insert("enabled".into(), false.into());
    }
    let mut transport = Map::new();
    if let Some(command @ Value::String(_)) = entry.get("command") {
        transport.insert("type".into(), "stdio".into());
        transport.insert("command".into(), command.clone());
        if let Some(args) = entry.get("args") {
            transport.insert("args".into(), args.clone());
        }
        if let Some(env) = entry.get("env") {
            transport.insert("env".into(), variables(env, false));
        }
    } else {
        // Google's docs and some editors write `serverUrl`.
        let named = ["url", "serverUrl"]
            .into_iter()
            .filter_map(|key| entry.get(key));
        let url = named.into_iter().find(|url| url.is_string())?;
        transport.insert("type".into(), "http".into());
        transport.insert("url".into(), url.clone());
        if let Some(headers) = entry.get("headers") {
            transport.insert("headers".into(), variables(headers, true));
        }
        if let Some(oauth) = entry.get("oauth") {
            let mut oauth = oauth.clone();
            if let Some(secret @ Value::String(_)) = oauth.get("clientSecret").cloned().as_ref() {
                oauth["clientSecret"] = json!({ "value": secret, "sensitive": true });
            }
            transport.insert("oauth".into(), oauth);
        }
    }
    server.insert("transport".into(), transport.into());
    Some(server.into())
}

/// Drivers read `config.binaryPath` only, so one written beside `driver` moves there.
fn read_binary_paths(file: &mut Value) {
    let instances = file
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut);
    for (_, instance) in instances.into_iter().flatten() {
        let Some(instance) = instance.as_object_mut() else {
            continue;
        };
        let config = instance.get("config").filter(|config| !config.is_null());
        let mut config = match config {
            None => Map::new(),
            Some(Value::Object(config)) if !config.contains_key("binaryPath") => config.clone(),
            Some(_) => continue,
        };
        if instance.get("binaryPath").is_some_and(Value::is_string) {
            let path = instance.shift_remove("binaryPath").expect("just looked at");
            config.insert("binaryPath".into(), path);
            instance.insert("config".into(), config.into());
        }
    }
}

/// Settings that are one value: saved whole when they differ from the default.
static ATOMIC: LazyLock<Vec<String>> = LazyLock::new(|| {
    let named = names_in(&RULES["atomic"]).into_iter().map(str::to_owned);
    let unset = DEFAULTS.iter().filter(|(_, value)| value.is_null());
    named.chain(unset.map(|(key, _)| key.clone())).collect()
});

fn without_defaults(current: &Value, defaults: &Value) -> Option<Value> {
    let (Value::Object(current), Value::Object(defaults)) = (current, defaults) else {
        return (current != defaults).then(|| current.clone());
    };
    let differing = current.iter().filter_map(|(key, value)| {
        let default = defaults.get(key);
        let value = if ATOMIC.contains(key) {
            (Some(value) != default).then(|| value.clone())
        } else {
            match default {
                Some(default) => without_defaults(value, default),
                None => Some(value.clone()),
            }
        };
        Some((key.clone(), value?))
    });
    let differing: Document = differing.collect();
    (!differing.is_empty()).then(|| differing.into())
}

/// The text of `settings.json` for these settings: what differs from the
/// defaults, as the original lays it out.
pub fn text(settings: &Document, skipped: &Skipped) -> Result<String, String> {
    let defaults = Value::Object(DEFAULTS.clone());
    let sparse = without_defaults(&settings.clone().into(), &defaults);
    let mut file = object(&codec::encode(sparse.unwrap_or_else(|| json!({})))?);
    for (key, entries) in &skipped.top_level {
        let entries = put_back(file.get(*key), entries);
        file.insert((*key).into(), entries);
    }
    if !skipped.projects.is_empty() {
        let mut projects = object(field(&file, "projectSettingsOverrides"));
        for (id, entries) in &skipped.projects {
            let mut entry = object(projects.get(id).unwrap_or(&NULL));
            let entries = put_back(entry.get("providerInstances"), entries);
            entry.insert("providerInstances".into(), entries);
            projects.insert(id.clone(), entry.into());
        }
        file.insert("projectSettingsOverrides".into(), ordered(projects).into());
    }
    Ok(format!("{}\n", pretty(&file.into())))
}
