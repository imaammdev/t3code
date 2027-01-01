//! Provider instances: whether one is on, and which one writes titles when the
//! chosen one is off. No provider runs here; these only decide what settings say.

use serde_json::{Map, Value, json};

use super::patch::object;
use super::{DEFAULTS, Document, NULL, RULES, field, names_in};
use crate::contract_data::js_trim;

fn is_listed(list: &str, name: &Value) -> bool {
    name.as_str()
        .is_some_and(|name| names_in(&RULES[list]).contains(&name))
}

pub fn is_enabled(instance: &Value) -> bool {
    let switches = [&instance["enabled"], &instance["config"]["enabled"]];
    if instance["driver"] == "grok" || switches.contains(&&false.into()) {
        return false;
    }
    switches.contains(&&true.into()) || !is_listed("disabledDrivers", &instance["driver"])
}

/// Whether a project may use a provider. Its own switch wins.
pub fn is_enabled_for(settings: &Document, project: &str, id: &str) -> bool {
    let instance = field(settings, "providerInstances").get(id);
    if instance.is_some_and(|instance| instance["driver"] == "grok") {
        return false;
    }
    let own = &field(settings, "projectSettingsOverrides")[project]["providerInstances"][id];
    own["enabled"].as_bool().unwrap_or_else(|| match instance {
        Some(instance) => is_enabled(instance),
        None => is_listed("enabledInstances", &id.into()),
    })
}

/// A switch in `config` moves beside it. When the two disagree the provider is off.
pub fn normalize(settings: &mut Document) {
    let instances = settings
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut);
    for (_, instance) in instances.into_iter().flatten() {
        let Some(Value::Bool(in_config)) = instance["config"].get("enabled").cloned() else {
            continue;
        };
        let beside = instance.get("enabled").and_then(Value::as_bool);
        let enabled = in_config && beside != Some(false);
        instance["enabled"] = enabled.into();
        if let Some(config) = instance["config"].as_object_mut() {
            config.shift_remove("enabled");
        }
    }
}

fn default_model(driver: &str) -> &'static Value {
    let of = |models: &str| RULES[models].get(driver);
    of("textModels")
        .or_else(|| of("models"))
        .unwrap_or(&RULES["textModel"])
}

/// The settings as the server acts on them: another provider writes titles
/// while the chosen one is off. Never saved.
pub fn effective(mut settings: Document) -> Document {
    let chosen = field(&settings, "textGenerationModelSelection");
    let id = chosen["instanceId"].as_str().unwrap_or_default();
    let instances = field(&settings, "providerInstances");
    let generator = field(&settings, "textGenerators").get(id);
    let generator = generator.and_then(|generator| generator["enabled"].as_bool());
    let is_on = generator.unwrap_or_else(|| match instances.get(id) {
        Some(instance) => is_enabled(instance),
        None => is_listed("enabledInstances", &chosen["instanceId"]),
    });
    if !is_on && let Some(fallback) = fallback(&settings, instances) {
        settings.insert("textGenerationModelSelection".into(), fallback);
    }
    settings
}

fn fallback(settings: &Document, instances: &Value) -> Option<Value> {
    let drivers = names_in(&RULES["fallbackDrivers"]);
    let defaults = drivers.iter().map(|driver| (*driver, *driver));
    let configured = instances.as_object().into_iter().flatten();
    let configured = configured.filter_map(|(id, instance)| {
        let driver = instance["driver"].as_str()?;
        drivers.contains(&driver).then_some((id.as_str(), driver))
    });
    let (id, driver) = defaults.chain(configured).find(|(id, driver)| {
        let assumed = json!({ "driver": driver });
        let instance = instances.get(*id).unwrap_or(&assumed);
        instance["driver"] == *driver && is_enabled(instance)
    })?;
    // The thread default's own model wins on its instance.
    let thread_default = field(settings, "defaultModelSelection");
    let models = instances.get(id).unwrap_or(&NULL)["config"].get("customModels");
    let is_own = |entry: &Value| {
        let slug = entry
            .as_str()
            .or_else(|| entry["slug"].as_str())
            .map(js_trim);
        slug.is_some_and(|slug| !slug.is_empty() && thread_default["model"] == slug)
    };
    let owns = models
        .and_then(Value::as_array)
        .is_some_and(|models| models.iter().any(is_own));
    if thread_default["instanceId"] == id && owns {
        return Some(thread_default.clone());
    }
    Some(json!({ "instanceId": id, "model": default_model(driver) }))
}

/// Adds, changes or removes one provider, and with it whatever named one that
/// is gone: a new instance given the same id must not inherit it.
pub fn mutate(settings: &mut Document, mutation: &Value) {
    let id = mutation["instanceId"].as_str().unwrap_or_default();
    let mut instances = object(field(settings, "providerInstances"));
    if mutation["operation"] != "remove" {
        instances.insert(id.into(), mutation["instance"].clone());
        settings.insert("providerInstances".into(), instances.into());
        return;
    }
    let removed = instances.shift_remove(id);
    settings.insert("providerInstances".into(), instances.into());
    // Resetting a built-in default keeps its per-project switches.
    if removed.is_none_or(|removed| removed["driver"] == id) {
        return;
    }
    let names_it = |selection: &Value| selection["instanceId"] == id;
    for key in names_in(&RULES["nullableModelKeys"]) {
        if names_it(field(settings, key)) {
            settings.insert(key.into(), NULL);
        }
    }
    if names_it(field(settings, "textGenerationModelSelection")) {
        let default = DEFAULTS["textGenerationModelSelection"].clone();
        settings.insert("textGenerationModelSelection".into(), default);
    }
    let projects = settings
        .get_mut("projectSettingsOverrides")
        .and_then(Value::as_object_mut);
    for entry in projects
        .into_iter()
        .flat_map(Map::values_mut)
        .filter_map(Value::as_object_mut)
    {
        if let Some(Value::Object(switches)) = entry.get_mut("providerInstances") {
            switches.shift_remove(id);
        }
        for key in names_in(&RULES["projectModelKeys"]) {
            if entry.get(key).is_some_and(names_it) {
                entry.shift_remove(key);
            }
        }
    }
    if let Some(Value::Array(favorites)) = settings.get_mut("favorites") {
        favorites.retain(|favorite| favorite["provider"] != id);
    }
    if let Some(Value::Object(preferences)) = settings.get_mut("providerModelPreferences") {
        preferences.shift_remove(id);
    }
}
