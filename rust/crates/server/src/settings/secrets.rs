//! The credentials settings hold. Each belongs to a named entry of the secret
//! store; the settings file and clients see only that there is one.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value};

use super::codec::is_secret_reference;
use super::mcp_secrets;
use super::patch::object;
use super::{Document, NULL, RULES, field, names_in};

/// What stands in a secret's place wherever it is not kept.
pub const SECRET_REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

static FIELDS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::SETTINGS_SECRETS_JSON).expect("contract data"));

pub(super) fn encoded(name: &str) -> String {
    URL_SAFE_NO_PAD.encode(name)
}

/// One credential, and what is known of it. Never printed.
#[derive(Clone)]
pub struct Secret {
    pub name: String,
    /// An environment variable of a provider, not a credential field.
    pub is_variable: bool,
    pub value: String,
    pub redacted: bool,
    pub sensitive: bool,
    /// The provider and the variable, to name them in an error.
    pub instance: Option<String>,
    pub variable: Option<String>,
}

/// What takes a secret's place in the settings.
pub struct Kept {
    pub value: String,
    pub redacted: bool,
}

impl Kept {
    pub fn plain(value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            value,
            redacted: false,
        }
    }

    pub fn stored() -> Self {
        Self {
            value: String::new(),
            redacted: true,
        }
    }
}

type Slot<'a> = &'a dyn Fn(Option<&str>) -> String;

/// Visits every credential field that is present, with the name its value has
/// in the store, for a field with one value per host too.
fn each_field(settings: &mut Document, visit: &mut dyn FnMut(&mut Value, Slot)) {
    let mut fields = |fields: &mut Value, names: &Value, slot: &dyn Fn(&str) -> String| {
        for name in names_in(names) {
            if let Some(value) = fields.get_mut(name) {
                visit(value, &|host| match host {
                    Some(host) => format!("{}-{}", slot(name), encoded(host)),
                    None => slot(name),
                });
            }
        }
    };
    let entries = |settings: &mut Document, key: &str, each: &mut dyn FnMut(&str, &mut Value)| {
        for (id, entry) in settings
            .get_mut(key)
            .and_then(Value::as_object_mut)
            .into_iter()
            .flatten()
        {
            each(id, entry);
        }
    };
    entries(settings, "providerInstances", &mut |id, instance| {
        let driver = instance["driver"].as_str().unwrap_or_default().to_owned();
        let prefix = format!("provider-config-{}-{}", encoded(id), encoded(&driver));
        if let Some(config) = instance.get_mut("config") {
            fields(config, &FIELDS["providerConfig"][&driver], &|field| {
                format!("{prefix}-{}", encoded(field))
            });
        }
    });
    entries(settings, "sourceControlHosts", &mut |kind, host| {
        fields(host, &FIELDS["sourceControlHosts"][kind], &|field| {
            format!("source-control-{}-{}", encoded(kind), encoded(field))
        });
    });
    entries(settings, "usageLimitSources", &mut |id, source| {
        fields(source, &FIELDS["usageLimitSources"], &|field| match field {
            "managementKey" => format!("usage-limit-source-{}", encoded(id)),
            field => format!("usage-limit-source-{}-{}", encoded(id), encoded(field)),
        });
    });
    entries(settings, "textGenerators", &mut |id, generator| {
        fields(generator, &FIELDS["textGenerators"], &|field| {
            format!("text-generator-{}-{}", encoded(id), encoded(field))
        });
    });
    // Its own prefix: an Expo and a Simlock host may share an id.
    for (key, prefix) in [
        ("easDeviceHosts", "device-host"),
        ("simlockDeviceHosts", "simlock-device-host"),
    ] {
        let hosts = settings.get_mut(key).and_then(Value::as_array_mut);
        for host in hosts.into_iter().flatten() {
            let id = encoded(host["id"].as_str().unwrap_or_default());
            fields(host, &FIELDS[key], &|field| {
                format!("{prefix}-{id}-{}", encoded(field))
            });
        }
    }
    if let Some(credentials) = settings.get_mut("cloudSpeechCredentials") {
        for name in names_in(&FIELDS["cloudSpeechCredentials"]) {
            if let Some(value) = credentials.get_mut(name) {
                visit(value, &|_| format!("voice-cloud-{name}"));
            }
        }
    }
}

fn host_key(host: &str) -> String {
    host.trim().to_lowercase()
}

/// Replaces each credential by what `keep` makes of it. References to secrets
/// kept elsewhere are not credentials, and stay.
pub fn map(settings: &mut Document, keep: &mut dyn FnMut(Secret) -> Kept) {
    let mut kept = |name: String, value: &str| {
        let kept = keep(Secret {
            name,
            is_variable: false,
            value: value.into(),
            redacted: value == SECRET_REDACTED,
            sensitive: true,
            instance: None,
            variable: None,
        });
        Value::from(if kept.redacted {
            SECRET_REDACTED
        } else {
            &kept.value
        })
    };
    each_field(settings, &mut |value, slot| {
        if let Value::String(text) = value {
            *value = kept(slot(None), text);
        } else if !is_secret_reference(value) {
            let entries = object(value).into_iter();
            let (references, others): (Vec<_>, Vec<_>) =
                entries.partition(|(_, entry)| is_secret_reference(entry));
            let references = references.into_iter();
            let mut next: Document = references
                .map(|(host, entry)| (host_key(&host), entry))
                .collect();
            for (host, entry) in others {
                if let Value::String(text) = entry {
                    let host = host_key(&host);
                    next.insert(host.clone(), kept(slot(Some(&host)), &text));
                }
            }
            *value = next.into();
        }
    });
    let instances = settings
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut);
    for (id, instance) in instances.into_iter().flatten() {
        let variables = instance
            .get_mut("environment")
            .and_then(Value::as_array_mut);
        for variable in variables
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            let was_redacted = variable.shift_remove("valueRedacted") == Some(true.into());
            let name = variable["name"].as_str().unwrap_or_default().to_owned();
            let text = variable["value"].as_str().map(str::to_owned);
            let kept = keep(Secret {
                name: format!("provider-env-{}-{}", encoded(id), encoded(&name)),
                is_variable: true,
                value: text.clone().unwrap_or_default(),
                redacted: text.is_some() && was_redacted,
                sensitive: variable["sensitive"] == true,
                instance: Some(id.clone()),
                variable: Some(name),
            });
            if text.is_some() {
                variable.insert("value".into(), kept.value.into());
                if kept.redacted {
                    variable.insert("valueRedacted".into(), true.into());
                }
            }
        }
    }
}

/// Every credential in the settings.
pub fn list(settings: &Document) -> Vec<Secret> {
    let mut found = Vec::new();
    map(&mut settings.clone(), &mut |secret| {
        found.push(secret);
        Kept::stored()
    });
    found
}

/// Offers each value a credential field holds, a reference too, to `replace`,
/// which may give another. A provider's variables are left alone.
pub fn replace_values(
    settings: &mut Document,
    replace: &mut dyn FnMut(&Value, &str) -> Option<Value>,
) {
    let mut offer = |value: &mut Value, name: String| {
        if (value.is_string() || is_secret_reference(value))
            && let Some(other) = replace(value, &name)
        {
            *value = other;
        }
    };
    each_field(settings, &mut |value, slot| match value {
        Value::Object(by_host) if !is_secret_reference(&by_host.clone().into()) => {
            for (host, entry) in by_host {
                offer(entry, slot(Some(&host_key(host))));
            }
        }
        value => offer(value, slot(None)),
    });
}

/// A client shown a reference as a saved secret sends that marker back.
pub fn restore_echoed_references(current: &Document, next: &mut Document) {
    let mut references = HashMap::new();
    replace_values(&mut current.clone(), &mut |value, name| {
        if value.is_object() {
            references.insert(name.to_owned(), value.clone());
        }
        None
    });
    if !references.is_empty() {
        replace_values(next, &mut |value, name| {
            (value == SECRET_REDACTED).then(|| references.get(name).cloned())?
        });
    }
}

/// Unsets the references to a secret provider that `next` no longer has.
pub fn drop_removed_providers(current: &Document, next: &mut Document) {
    let kept = object(field(next, "secretProviders"));
    let removed: HashSet<String> = super::keys_of(field(current, "secretProviders"))
        .filter(|id| !kept.contains_key(*id))
        .cloned()
        .collect();
    if removed.is_empty() {
        return;
    }
    let is_removed = |value: &Value| {
        is_secret_reference(value)
            && value["provider"]
                .as_str()
                .is_some_and(|provider| removed.contains(provider))
    };
    replace_values(next, &mut |value, _| is_removed(value).then(|| "".into()));
    let instances = next
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut);
    for (_, instance) in instances.into_iter().flatten() {
        if let Some(Value::Array(variables)) = instance.get_mut("environment") {
            variables.retain(|variable| !is_removed(&variable["value"]));
        }
    }
}

/// An address in the form its spellings share.
fn destination(url: &Value) -> Value {
    let Some(mut parsed) = url.as_str().and_then(|url| url::Url::parse(url).ok()) else {
        return url.clone();
    };
    let path = parsed.path().trim_end_matches('/').to_owned();
    parsed.set_path(&path);
    parsed.as_str().into()
}

/// Clears a kept secret whose address changed: a saved secret goes only to the
/// address it was saved for. One newly entered stays.
fn rebind(entry: &mut Value, previous: &Value, secret: &str, url: &str) {
    let of = |entry: &Value, key: &str| entry.get(key).cloned().unwrap_or(NULL);
    let (sent, saved) = (of(entry, secret), of(previous, secret));
    let kept = sent == SECRET_REDACTED
        || (is_secret_reference(&sent)
            && is_secret_reference(&saved)
            && sent["provider"] == saved["provider"]
            && sent["reference"] == saved["reference"]);
    if kept && destination(&of(entry, url)) != destination(&of(previous, url)) {
        entry[secret] = "".into();
    }
}

pub fn clear_redirected(current: &Document, next: &mut Document) {
    for (key, secret, url) in [
        ("providerInstances", "serverPassword", "serverUrl"),
        ("usageLimitSources", "managementKey", "url"),
        ("textGenerators", "apiKey", "baseUrl"),
    ] {
        let saved = field(current, key);
        let entries = next.get_mut(key).and_then(Value::as_object_mut);
        for (id, entry) in entries.into_iter().flatten() {
            let Some(previous) = saved.get(id) else {
                continue;
            };
            if key != "providerInstances" {
                rebind(entry, previous, secret, url);
            } else if entry["driver"] == RULES["openCodeDriver"]
                && previous["driver"] == entry["driver"]
                && let (Some(config @ Value::Object(_)), Some(previous @ Value::Object(_))) =
                    (entry.get_mut("config"), previous.get("config"))
            {
                rebind(config, previous, secret, url);
            }
        }
    }
    let saved = field(current, "simlockDeviceHosts")
        .as_array()
        .cloned()
        .unwrap_or_default();
    let hosts = next
        .get_mut("simlockDeviceHosts")
        .and_then(Value::as_array_mut);
    for host in hosts.into_iter().flatten() {
        if let Some(previous) = saved.iter().rfind(|saved| saved["id"] == host["id"]) {
            rebind(host, previous, "agentToken", "gatewayUrl");
        }
    }
}

pub enum Action {
    Write(Vec<u8>),
    /// A renamed MCP server or variable: the value moves to the new name.
    CopyFrom(String),
    /// The operation an error names.
    Remove(&'static str),
}

/// One change to the secret store that goes with a change to the settings.
pub struct Change {
    pub name: String,
    pub action: Action,
    pub instance: Option<String>,
    pub variable: Option<String>,
}

/// Takes the secrets out of `next`, leaving a marker for each, and says what
/// that asks of the store given what `current` keeps there.
pub fn plan(current: &Document, next: &mut Document) -> Vec<Change> {
    // Only sensitive rows own a stored secret; a plain duplicate must not hide one from cleanup.
    let mut previous: Map<String, Value> = Map::new();
    let mut owners = HashMap::new();
    for secret in list(current).into_iter().filter(|secret| secret.sensitive) {
        let inline = !secret.redacted && !secret.value.is_empty();
        if inline || !previous.contains_key(&secret.name) {
            let value = if inline {
                secret.value.as_str().into()
            } else {
                NULL
            };
            previous.insert(secret.name.clone(), value);
        }
        owners.insert(secret.name.clone(), secret);
    }
    let change = |secret: &Secret, action| Change {
        name: secret.name.clone(),
        action,
        instance: secret.instance.clone(),
        variable: secret.variable.clone(),
    };
    let mut changes: Vec<Change> = Vec::new();
    let (mut kept, mut written) = (HashSet::new(), HashSet::new());
    let mut inline_writes: Vec<Change> = Vec::new();
    restore_echoed_references(current, next);
    map(next, &mut |secret| {
        if !secret.sensitive {
            changes.push(change(&secret, Action::Remove("remove-secret")));
            return Kept::plain(secret.value);
        }
        if secret.redacted {
            kept.insert(secret.name.clone());
            if let Some(Value::String(inline)) = previous.get(&secret.name)
                && !inline_writes.iter().any(|write| write.name == secret.name)
            {
                let write = Action::Write(inline.clone().into_bytes());
                inline_writes.push(change(&secret, write));
            }
            return Kept::stored();
        }
        if secret.value.is_empty() {
            changes.push(change(&secret, Action::Remove("remove-secret")));
            return Kept::plain("");
        }
        written.insert(secret.name.clone());
        let write = Action::Write(secret.value.clone().into_bytes());
        changes.push(change(&secret, write));
        Kept::stored()
    });
    // A value still in the file only moves to the store when no row replaces it.
    changes.extend(
        inline_writes
            .into_iter()
            .filter(|write| !written.contains(&write.name)),
    );
    for name in previous.keys() {
        let named = |change: &Change| change.name == *name;
        if !kept.contains(name) && !written.contains(name) && !changes.iter().any(named) {
            changes.push(change(&owners[name], Action::Remove("remove-stale-secret")));
        }
    }
    // A redacted row still claims its stored secret, so a duplicate row must not remove it.
    changes
        .retain(|change| matches!(change.action, Action::Write(_)) || !kept.contains(&change.name));
    changes.extend(mcp_secrets::plan(current, next));
    changes
}
