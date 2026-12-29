//! Sensitive variables of MCP servers, of the environment and of each project.
//! In the settings each is `{value: "", valueRedacted: true}`; sending that
//! back keeps the secret.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::Document;
use super::secrets::{Action, Change, encoded};

/// Where a variable sits.
struct Site {
    /// `env`, or the project whose own server it is.
    owner: String,
    server: String,
    kind: &'static str,
}

impl Site {
    fn secret(&self, variable: &str) -> String {
        self.secret_of(&self.server, variable)
    }

    fn secret_of(&self, server: &str, variable: &str) -> String {
        let Self { owner, kind, .. } = self;
        format!(
            "mcp-{owner}-{}-{kind}-{}",
            encoded(server),
            encoded(variable)
        )
    }
}

type Visit<'a> = &'a mut dyn FnMut(&Site, &mut Document);

fn servers(owner: &str, servers: Option<&mut Value>, visit: Visit) {
    for (server, entry) in servers.and_then(Value::as_object_mut).into_iter().flatten() {
        let Some(transport) = entry.get_mut("transport") else {
            continue;
        };
        let site = |kind| Site {
            owner: owner.to_owned(),
            server: server.clone(),
            kind,
        };
        for (list, kind) in [("env", "env"), ("headers", "header")] {
            let variables = transport.get_mut(list).and_then(Value::as_array_mut);
            for variable in variables
                .into_iter()
                .flatten()
                .filter_map(Value::as_object_mut)
            {
                visit(&site(kind), variable);
            }
        }
        // An OAuth client secret is a variable without a name.
        if let Some(Value::Object(secret)) = transport.pointer_mut("/oauth/clientSecret") {
            secret.insert("name".into(), "clientSecret".into());
            if let Some(Value::Object(stored_as)) = secret.get_mut("storedAs") {
                stored_as.insert("variable".into(), "clientSecret".into());
            }
            visit(&site("oauth"), secret);
            secret.shift_remove("name");
            if let Some(Value::Object(stored_as)) = secret.get_mut("storedAs") {
                stored_as.shift_remove("variable");
            }
        }
    }
}

fn each(settings: &mut Document, visit: Visit) {
    servers("env", settings.get_mut("mcpServers"), visit);
    let projects = settings.get_mut("projectSettingsOverrides");
    for (id, entry) in projects
        .and_then(Value::as_object_mut)
        .into_iter()
        .flatten()
    {
        let owner = format!("project-{}", encoded(id));
        servers(&owner, entry.get_mut("mcpServers"), visit);
    }
}

fn text<'a>(variable: &'a Map<String, Value>, key: &str) -> &'a str {
    variable
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn is(variable: &Document, key: &str) -> bool {
    variable.get(key) == Some(&true.into())
}

/// Whether the settings say that the store holds this one's value.
fn is_stored(variable: &Document) -> bool {
    is(variable, "sensitive") && is(variable, "valueRedacted") && text(variable, "value").is_empty()
}

/// What a client sees: values blanked, with a flag where one is stored.
pub fn redact(settings: &mut Document) {
    each(settings, &mut |_, variable| {
        if !is(variable, "sensitive") {
            variable.shift_remove("valueRedacted");
            return;
        }
        if !text(variable, "value").is_empty() {
            variable.insert("valueRedacted".into(), true.into());
        }
        variable.insert("value".into(), "".into());
    });
}

/// The names of the secrets the settings say are stored.
pub fn stored_names(settings: &Document) -> Vec<String> {
    let mut names = Vec::new();
    each(&mut settings.clone(), &mut |site, variable| {
        if is_stored(variable) {
            names.push(site.secret(text(variable, "name")));
        }
    });
    names
}

/// Puts the stored values back, for the server's own use.
pub fn fill_in(settings: &mut Document, secrets: &HashMap<String, String>) {
    each(settings, &mut |site, variable| {
        if is_stored(variable) {
            let value = secrets.get(&site.secret(text(variable, "name")));
            variable.insert("value".into(), value.cloned().unwrap_or_default().into());
        }
    });
}

/// Shows as empty each variable whose secret is missing from the store, as
/// after a server is renamed by hand, and returns which those were.
pub fn forget_missing(settings: &mut Document, stored: &HashSet<String>) -> Vec<String> {
    let mut missing = Vec::new();
    each(settings, &mut |site, variable| {
        let name = text(variable, "name");
        if is_stored(variable) && !stored.contains(&site.secret(name)) {
            missing.push(format!("{} {name}", site.server));
            variable.shift_remove("valueRedacted");
        }
    });
    missing
}

/// Takes the values out of `next`, and says what that asks of the store.
pub(super) fn plan(current: &Document, next: &mut Document) -> Vec<Change> {
    let mut stored: Map<String, Value> = Map::new();
    each(&mut current.clone(), &mut |site, variable| {
        if is(variable, "sensitive") {
            let inline = !is(variable, "valueRedacted") && !text(variable, "value").is_empty();
            let value = if inline {
                variable["value"].clone()
            } else {
                Value::Null
            };
            stored.insert(site.secret(text(variable, "name")), value);
        }
    });
    let mut changes = Vec::new();
    let mut kept = HashSet::new();
    let mut change = |name: &str, action| {
        changes.push(Change {
            name: name.into(),
            action,
            instance: None,
            variable: None,
        });
    };
    each(next, &mut |site, variable| {
        let name = site.secret(text(variable, "name"));
        let was_redacted = variable.shift_remove("valueRedacted") == Some(true.into());
        let stored_as = variable.shift_remove("storedAs");
        if !is(variable, "sensitive") {
            return;
        }
        let value = text(variable, "value").to_owned();
        if value.is_empty() {
            if !was_redacted {
                return;
            }
            let from = stored_as.map_or(name.clone(), |stored_as| {
                let part = |key: &str| stored_as[key].as_str().unwrap_or_default().to_owned();
                site.secret_of(&part("server"), &part("variable"))
            });
            match stored.get(&from) {
                None => return,
                Some(Value::String(inline)) => {
                    change(&name, Action::Write(inline.clone().into_bytes()));
                }
                Some(_) if from != name => change(&name, Action::CopyFrom(from)),
                Some(_) => {}
            }
        } else {
            change(&name, Action::Write(value.into_bytes()));
        }
        kept.insert(name);
        variable.extend(object_of(json!({ "value": "", "valueRedacted": true })));
    });
    for name in stored.keys().filter(|name| !kept.contains(*name)) {
        change(name, Action::Remove("remove-secret"));
    }
    changes
}

fn object_of(value: Value) -> Document {
    super::patch::object(&value)
}
