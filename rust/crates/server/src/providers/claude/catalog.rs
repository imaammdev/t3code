//! Claude's models: which there are, what each can be asked for, and the words
//! the program wants for a choice made here.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::DATA;
use crate::contract_data::js_trim;

pub const FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

static DATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-[0-9]{8}$").expect("a valid pattern"));
static WINDOW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]$").expect("a valid pattern"));
/// What clouds put around a model's own name.
static DECORATIONS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        r"^(?:[a-z-]+\.)?anthropic\.",
        r"-v[0-9]+(?::[0-9]+)?$",
        r"@[^@]*$",
    ]
    .map(|pattern| Regex::new(pattern).expect("a valid pattern"))
});

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// The parts of a version, before any `-` or `+`.
fn version(text: &str) -> Option<[u64; 3]> {
    let text = text.trim().trim_start_matches('v');
    let mut parts = text.split(['-', '+']).next()?.split('.');
    let mut next = || parts.next().map_or(Some(0), |part| part.parse().ok());
    Some([next()?, next()?, next()?])
}

pub fn compare_versions(one: &str, other: &str) -> Ordering {
    version(one).cmp(&version(other))
}

/// Whether a version lies in a range such as `>=1.2 <2 || ^3`.
pub fn is_in_range(wanted: &str, range: &str) -> bool {
    let Some(wanted) = version(wanted) else {
        return false;
    };
    range.split("||").any(|group| {
        let mut parts = group.split_whitespace().peekable();
        parts.peek().is_some()
            && parts.all(|part| {
                let at = part.find(|c: char| c.is_ascii_digit() || c == 'v');
                let (operator, bound) = part.split_at(at.unwrap_or(part.len()));
                let Some(bound) = version(bound) else {
                    return false;
                };
                match operator {
                    "^" => {
                        let kept = bound.iter().position(|part| *part > 0).unwrap_or(2);
                        wanted >= bound && wanted[..=kept] == bound[..=kept]
                    }
                    ">=" => wanted >= bound,
                    ">" => wanted > bound,
                    "<=" => wanted <= bound,
                    "<" => wanted < bound,
                    _ => wanted == bound,
                }
            })
    })
}

/// A model's name without the size of its context.
fn without_window(name: &str) -> String {
    js_trim(&WINDOW.replace(name, "")).to_owned()
}

fn undecorated(name: &str) -> String {
    let parts = DECORATIONS.iter();
    parts.fold(name.to_owned(), |name, part| {
        part.replace(&name, "").into_owned()
    })
}

fn rank(effort: &str) -> Option<usize> {
    EFFORTS.iter().position(|known| *known == effort)
}

/// One model with how the program is asked for it.
#[derive(Clone)]
pub struct Entry {
    pub model: Value,
    runtime: Value,
    compatibility: Value,
    /// What the program itself calls it, where that is not its slug.
    api_model: Option<String>,
}

#[derive(Clone)]
pub struct Catalog(Vec<Entry>);

/// What the program is asked for when someone picked a model and its options.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub model: String,
    pub effort: Option<String>,
    /// An effort that is asked for in the words of each message.
    pub prompt_effort: Option<String>,
    /// Switches such as the fast mode, in the program's own settings.
    pub settings: Value,
    /// A model of the user's that is named like a family of Claude's.
    pub pinned: Option<String>,
}

fn option<'a>(selection: &'a Value, id: &str) -> Option<&'a Value> {
    list(&selection["options"])
        .find(|option| option["id"] == id)
        .map(|option| &option["value"])
}

/// What an option of a model is set to by a choice.
fn current(descriptor: &Value, chosen: Option<&Value>) -> Value {
    if descriptor["type"] == "boolean" {
        let chosen = chosen.filter(|chosen| chosen.is_boolean());
        return chosen.unwrap_or(&descriptor["currentValue"]).clone();
    }
    let by_default = || {
        let found = list(&descriptor["options"]).find(|option| option["isDefault"] == true);
        found.map_or(Value::Null, |option| option["id"].clone())
    };
    let known = |descriptor: &Value| match &descriptor["currentValue"] {
        Value::Null => by_default(),
        value => value.clone(),
    };
    let chosen = chosen.and_then(Value::as_str).map(js_trim);
    let Some(chosen) = chosen.filter(|chosen| !chosen.is_empty()) else {
        return known(descriptor);
    };
    let is_offered = list(&descriptor["options"]).any(|option| option["id"] == chosen);
    if is_offered && list(&descriptor["promptInjectedValues"]).any(|value| value == chosen) {
        return by_default();
    }
    match is_offered {
        true => chosen.into(),
        false => known(descriptor),
    }
}

/// Ultracode as a switch of its own rather than an effort.
fn with_ultracode(capabilities: &Value) -> Value {
    let mut capabilities = capabilities.clone();
    let found = capabilities.get_mut("optionDescriptors");
    let Some(descriptors) = found.and_then(Value::as_array_mut) else {
        return capabilities;
    };
    let offers = |descriptor: &Value, id: &str| {
        list(&descriptor["options"]).any(|option| option["id"] == id)
    };
    let found = descriptors.iter().position(|descriptor| {
        descriptor["id"] == "effort"
            && descriptor["type"] == "select"
            && offers(descriptor, "ultracode")
    });
    let Some(at) = found else {
        return capabilities;
    };
    let effort = &mut descriptors[at];
    let is_default = match effort["currentValue"].as_str() {
        Some(current) => current == "ultracode",
        None => list(&effort["options"])
            .find(|option| option["isDefault"] == true)
            .is_some_and(|option| option["id"] == "ultracode"),
    };
    let has_xhigh = offers(effort, "xhigh");
    let options = list(&effort["options"]).filter_map(|option| {
        let mut kept = option.clone();
        let fields = kept.as_object_mut()?;
        let was_default = fields.shift_remove("isDefault");
        if option["id"] == "ultracode" {
            if has_xhigh {
                return None;
            }
            kept = json!({ "id": "xhigh", "label": "Extra High" });
            if is_default {
                kept["isDefault"] = true.into();
            }
        } else if is_default && option["id"] == "xhigh" {
            kept["isDefault"] = true.into();
        } else if let Some(was_default) = was_default.filter(|_| !is_default) {
            kept["isDefault"] = was_default;
        }
        Some(kept)
    });
    effort["options"] = options.collect();
    if effort
        .get("currentValue")
        .is_some_and(|value| value == "ultracode")
    {
        effort["currentValue"] = "xhigh".into();
    }
    let mut switch = json!({ "id": "ultracode", "label": "Ultracode", "type": "boolean" });
    if is_default {
        switch["currentValue"] = true.into();
    }
    descriptors.insert(at + 1, switch);
    capabilities
}

/// A model the user named, as it is listed.
pub fn with_custom(mut models: Vec<Value>, custom: &Value) -> Vec<Value> {
    for entry in custom_entries(custom) {
        let known = models
            .iter_mut()
            .find(|model| model["slug"] == entry["slug"]);
        match known {
            Some(known) if entry["name"] != entry["slug"] => {
                let fields = known.as_object_mut().expect("a model");
                fields.shift_remove("shortName");
                fields.insert("name".into(), entry["name"].clone());
            }
            Some(_) => {}
            None => models.push(json!({
                "slug": entry["slug"],
                "name": entry["name"],
                "isCustom": true,
                "capabilities": match &entry["capabilities"] {
                    Value::Null => json!({ "optionDescriptors": [] }),
                    own => with_ultracode(own),
                },
            })),
        }
    }
    models
}

fn custom_entries(custom: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    let entries = list(custom).filter_map(|entry| {
        let named = |value: &Value| {
            let text = value.as_str().map(js_trim).unwrap_or_default();
            (!text.is_empty()).then(|| text.to_owned())
        };
        let slug = named(if entry.is_string() {
            entry
        } else {
            &entry["slug"]
        })?;
        seen.insert(slug.clone()).then(|| {
            json!({
                "slug": slug,
                "name": named(&entry["name"]).unwrap_or_else(|| slug.clone()),
                "capabilities": entry["capabilities"],
            })
        })
    });
    entries.collect()
}

/// The models the program says it has beside the known ones.
pub struct Reported {
    pub models: Vec<Value>,
    /// Whether any is one that only a gateway offers.
    pub has_others: bool,
}

impl Catalog {
    /// The models as the program of the original ships them, with the user's own.
    pub fn new(custom: &Value) -> Self {
        let custom = custom_entries(custom);
        let taken: HashSet<String> = (custom.iter())
            .map(|entry| text(&entry["slug"]).to_lowercase())
            .collect();
        let mut entries: Vec<Entry> = list(&DATA["models"])
            .map(|entry| {
                let mut model = entry["model"].clone();
                if let Some(aliases) = model.get_mut("aliases").and_then(Value::as_array_mut) {
                    aliases.retain(|alias| !taken.contains(&text(alias).to_lowercase()));
                }
                Entry {
                    model,
                    runtime: entry["runtime"].clone(),
                    compatibility: entry["compatibility"].clone(),
                    api_model: None,
                }
            })
            .collect();
        for entry in custom {
            let known = entries
                .iter()
                .any(|known| known.model["slug"] == entry["slug"]);
            if known || entry["capabilities"].is_null() {
                continue;
            }
            entries.push(Entry {
                model: json!({
                    "slug": entry["slug"],
                    "name": entry["name"],
                    "isCustom": true,
                    "capabilities": with_ultracode(&entry["capabilities"]),
                }),
                runtime: json!({}),
                compatibility: json!({}),
                api_model: None,
            });
        }
        Self(entries)
    }

    pub fn models(&self) -> Vec<Value> {
        self.0.iter().map(|entry| entry.model.clone()).collect()
    }

    fn find(&self, name: &str) -> Option<&Entry> {
        let name = js_trim(name);
        let is_alias = |entry: &&Entry| {
            list(&entry.model["aliases"]).any(|alias| text(alias).eq_ignore_ascii_case(name))
        };
        (self.0.iter())
            .find(|entry| entry.model["slug"] == name)
            .or_else(|| self.0.iter().find(is_alias))
    }

    /// The models a version of the program can run.
    pub fn for_version(&self, installed: Option<&str>) -> Vec<Value> {
        let runs = |entry: &&Entry| {
            let bound = |name: &str| entry.compatibility[name].as_str();
            let (least, below) = (bound("minVersion"), bound("maxVersionExclusive"));
            match installed {
                None => least.is_none() && below.is_none(),
                Some(installed) => {
                    least.is_none_or(|least| compare_versions(installed, least).is_ge())
                        && below.is_none_or(|below| compare_versions(installed, below).is_lt())
                }
            }
        };
        let found = self.0.iter().filter(runs);
        found.map(|entry| entry.model.clone()).collect()
    }

    /// The models that wait for a newer program, and what to say of the nearest.
    pub fn out_of_reach(&self, installed: Option<&str>) -> (Vec<Value>, Option<String>) {
        let waits = |entry: &&Entry| {
            let least = entry.compatibility["minVersion"].as_str();
            least.is_some_and(|least| {
                installed.is_none_or(|installed| compare_versions(installed, least).is_lt())
            })
        };
        let waiting: Vec<&Entry> = self.0.iter().filter(waits).collect();
        let models = (waiting.iter())
            .filter(|entry| installed.is_some() && entry.model["isLegacy"] != true)
            .map(|entry| {
                let mut model = json!({
                    "slug": entry.model["slug"],
                    "name": entry.model["name"],
                });
                if let Some(badge) = entry.model.get("badge") {
                    model["badge"] = badge.clone();
                }
                model["minVersion"] = entry.compatibility["minVersion"].clone();
                model
            })
            .collect();
        let least = |entry: &&&Entry| version(text(&entry.compatibility["minVersion"]));
        let message = waiting.iter().min_by_key(least).map(|entry| {
            let installed = installed.map_or("the installed version".to_owned(), |installed| {
                format!("v{installed}")
            });
            format!(
                "Claude Code {installed} is too old for {}. Upgrade to v{} or newer to access it.",
                text(&entry.model["name"]),
                text(&entry.compatibility["minVersion"]),
            )
        });
        (models, message)
    }

    /// Reads the program's own list of models.
    pub fn reported(&self, custom: &Value, reported: &Value) -> Reported {
        let plain = |name: &str| without_window(name).to_lowercase();
        let own: HashSet<String> = (self.0.iter())
            .flat_map(|entry| {
                std::iter::once(&entry.model["slug"]).chain(list(&entry.model["aliases"]))
            })
            .map(|name| plain(text(name)))
            .collect();
        let named: HashSet<String> = (custom_entries(custom).iter())
            .map(|entry| plain(text(&entry["slug"])))
            .collect();
        let mut known: HashSet<String> = own.union(&named).cloned().collect();
        let is_family = |id: &str| FAMILIES.contains(&id);
        let mut labels: Vec<(String, String)> = Vec::new();
        for info in list(reported) {
            let (value, label) = (
                js_trim(text(&info["value"])),
                js_trim(text(&info["displayName"])),
            );
            let id = plain(value);
            let is_labelled = labels.iter().any(|(known, _)| *known == id);
            if !is_family(&id) && !label.is_empty() && label != value && !is_labelled {
                labels.push((id, label.to_owned()));
            }
        }
        let mut found = Reported {
            models: Vec::new(),
            has_others: false,
        };
        for info in list(reported) {
            let slug = js_trim(text(&info["value"]));
            if slug.is_empty() || slug == "default" {
                continue;
            }
            let value = plain(slug);
            let resolved = plain(text(&info["resolvedModel"]));
            let is_own = |id: &str| own.contains(id) || own.contains(&undecorated(id));
            let from_gateway = match own.contains(&value) {
                false => named.contains(&value) || !own.contains(&resolved),
                true => {
                    !resolved.is_empty()
                        && (named.contains(&value) || named.contains(&resolved))
                        && !is_own(&resolved)
                }
            };
            found.has_others |= from_gateway && !is_family(&value);
            let routed = (is_family(&value)
                && !resolved.is_empty()
                && !is_own(&resolved)
                && !own.contains(DATED.replace(&resolved, "").as_ref()))
            .then(|| without_window(text(&info["resolvedModel"])));
            let ids: Vec<String> = match routed {
                Some(_) => vec![resolved.clone()],
                None => [value, resolved.clone()]
                    .into_iter()
                    .filter(|id| !id.is_empty())
                    .collect(),
            };
            if ids.iter().any(|id| known.contains(id)) {
                continue;
            }
            known.extend(ids);
            let label = js_trim(text(&info["displayName"]));
            let name = match &routed {
                Some(routed) => {
                    let label = labels.iter().find(|(id, _)| *id == resolved);
                    label.map_or(routed.as_str(), |(_, label)| label)
                }
                None if label.is_empty() => slug,
                None => label,
            };
            let mut descriptors = json!([]);
            let efforts: Vec<&Value> = list(&info["supportedEffortLevels"]).collect();
            if info["supportsEffort"] == true && !efforts.is_empty() {
                let mut options =
                    vec![json!({ "id": "default", "label": "Default", "isDefault": true })];
                options.extend(efforts.into_iter().map(|effort| {
                    let label = match text(effort) {
                        "low" => "Low",
                        "medium" => "Medium",
                        "high" => "High",
                        "xhigh" => "Extra High",
                        "max" => "Max",
                        other => other,
                    };
                    json!({ "id": effort, "label": label })
                }));
                descriptors = json!([{
                    "id": "effort",
                    "label": "Reasoning",
                    "type": "select",
                    "options": options,
                }]);
            }
            found.models.push(json!({
                "slug": routed.as_deref().unwrap_or(slug),
                "name": name,
                "isCustom": false,
                "capabilities": { "optionDescriptors": descriptors },
            }));
        }
        found
    }

    /// Asks for models by the names the program gives them on other clouds.
    pub fn routed(mut self, reported: &Value) -> Self {
        for info in list(reported).filter(|info| info["value"] != "default") {
            let value = text(&info["value"]);
            let wire = without_window(info["resolvedModel"].as_str().unwrap_or(value));
            let plain = undecorated(&wire);
            if plain == wire {
                continue;
            }
            let slug = self.find(&plain).map(|entry| entry.model["slug"].clone());
            let entry = self
                .0
                .iter_mut()
                .find(|entry| Some(&entry.model["slug"]) == slug.as_ref());
            if let Some(entry) = entry.filter(|entry| entry.api_model.is_none()) {
                entry.api_model = Some(without_window(value));
            }
        }
        self
    }

    /// The model that a key of the program's settings limits.
    fn limited(&self, key: &str) -> Option<&str> {
        let key = js_trim(key).to_lowercase();
        let family = key.strip_suffix("[1m]").unwrap_or(&key);
        let own = self
            .0
            .iter()
            .filter(|entry| entry.model["isCustom"] != true);
        if FAMILIES.contains(&family) {
            return own
                .filter(|entry| list(&entry.model["aliases"]).any(|alias| alias == family))
                .map(|entry| text(&entry.model["slug"]))
                .next();
        }
        own.map(|entry| text(&entry.model["slug"]))
            .filter(|slug| key.contains(slug))
            .max_by_key(|slug| slug.len())
    }

    /// Says of each effort which one it really runs at, where settings cap it.
    pub fn capped(&self, models: &mut [Value], settings: &[Value]) {
        let level = |settings: &Value| rank(text(&settings["maxEffortLevel"]));
        for model in models.iter_mut().filter(|model| model["isCustom"] != true) {
            let slug = text(&model["slug"]).to_owned();
            let caps = settings.iter().filter_map(|settings| {
                let own = settings["modelSettings"].as_object().into_iter().flatten();
                let own = own
                    .filter(|(key, _)| self.limited(key) == Some(&slug))
                    .filter_map(|(_, settings)| level(settings))
                    .min();
                own.or(level(settings))
                    .filter(|level| EFFORTS[*level] != "max")
            });
            let Some(cap) = caps.min() else {
                continue;
            };
            let descriptors = model["capabilities"]["optionDescriptors"].as_array_mut();
            for descriptor in descriptors.into_iter().flatten() {
                if descriptor["id"] != "effort" || descriptor["type"] != "select" {
                    continue;
                }
                let under = list(&descriptor["options"]).filter_map(|option| {
                    let rank = rank(text(&option["id"])).filter(|rank| *rank <= cap)?;
                    Some((rank, text(&option["label"]).to_owned()))
                });
                let Some((cap, label)) = under.max_by_key(|(rank, _)| *rank) else {
                    continue;
                };
                let options = descriptor["options"].as_array_mut();
                for option in options.into_iter().flatten() {
                    let id = text(&option["id"]);
                    let sent = self.sent_effort(&slug, id);
                    let (shown, sent) = (rank(id), sent.as_deref().and_then(rank));
                    let above = |rank: Option<usize>| rank.is_some_and(|rank| rank > cap);
                    if above(shown.or(sent)) && above(sent.or(shown)) {
                        let own = text(&option["label"]);
                        option["label"] = format!("{own} (capped to {label})").into();
                    }
                }
            }
        }
    }

    fn sent_effort(&self, model: &str, effort: &str) -> Option<String> {
        let map = self.find(model).map(|entry| &entry.runtime["effortMap"]);
        match map.and_then(|map| map.get(effort)) {
            Some(mapped) => mapped.as_str().map(str::to_owned),
            None => Some(effort.to_owned()),
        }
    }

    /// What to ask the program for.
    pub fn compile(&self, selection: &Value) -> Choice {
        let model = text(&selection["model"]);
        let entry = self.find(model);
        let none = json!([]);
        let descriptors = entry.map_or(
            &none,
            |entry| &entry.model["capabilities"]["optionDescriptors"],
        );
        let has = |id: &str| {
            list(descriptors)
                .any(|descriptor| descriptor["id"] == id && descriptor["type"] == "boolean")
        };
        let effort = option(selection, "effort").and_then(Value::as_str);
        // Ultracode was an effort before it became a switch.
        let is_old = effort == Some("ultracode") && has("ultracode");
        let (xhigh, on) = (Value::from("xhigh"), Value::from(true));
        let of = |id: &str| {
            let descriptor = list(descriptors).find(|descriptor| descriptor["id"] == id)?;
            let chosen = match id {
                "effort" if is_old => Some(&xhigh),
                "ultracode" if is_old => option(selection, id).or(Some(&on)),
                _ => option(selection, id),
            };
            Some(current(descriptor, chosen)).filter(|value| !value.is_null())
        };
        let resolved = match entry {
            Some(_) => of("effort").and_then(|value| value.as_str().map(str::to_owned)),
            None => effort
                .map(js_trim)
                .filter(|effort| EFFORTS.contains(effort))
                .map(str::to_owned),
        };
        let mut settings = json!({});
        let switch = |id: &str| option(selection, id).filter(|value| value.is_boolean());
        if let Some(thinks) = switch("thinking").filter(|_| entry.is_none() || has("thinking")) {
            settings["alwaysThinkingEnabled"] = thinks.clone();
        }
        if has("fastMode") {
            settings["fastMode"] = switch("fastMode").cloned().unwrap_or(false.into());
        }
        if let Some(ultracode) = of("ultracode").filter(Value::is_boolean) {
            settings["ultracode"] = ultracode;
        }
        let slug = entry.map_or(model, |entry| {
            let slug = text(&entry.model["slug"]);
            entry.api_model.as_deref().unwrap_or(slug)
        });
        let suffixes = entry.and_then(|entry| entry.runtime["modelSuffixes"].as_object());
        let suffix = suffixes.into_iter().flatten().find_map(|(id, suffixes)| {
            let value = of(id)?;
            suffixes[value.as_str()?]
                .as_str()
                .filter(|suffix| !suffix.is_empty())
        });
        let api_model = format!("{slug}{}", suffix.unwrap_or_default());
        let own = entry.map_or(model, |entry| text(&entry.model["slug"]));
        let pinned = FAMILIES.contains(&api_model.as_str()) && own == api_model;
        let trimmed = effort.map(js_trim).filter(|effort| !effort.is_empty());
        let in_words = |effort: &&str| {
            list(descriptors)
                .flat_map(|descriptor| list(&descriptor["promptInjectedValues"]))
                .any(|value| value == *effort)
        };
        Choice {
            effort: resolved.and_then(|effort| self.sent_effort(model, &effort)),
            prompt_effort: trimmed.filter(in_words).map(str::to_owned),
            settings,
            pinned: pinned.then(|| api_model.clone()),
            model: api_model,
        }
    }

    /// How many tokens the chosen model holds, when that is known.
    pub fn context_window(&self, selection: &Value) -> Option<u64> {
        let entry = self.find(text(&selection["model"]))?;
        if let Some(fixed) = entry.runtime["fixedContextWindowTokens"].as_u64() {
            return Some(fixed);
        }
        let descriptors = &entry.model["capabilities"]["optionDescriptors"];
        let descriptor =
            list(descriptors).find(|descriptor| descriptor["id"] == "contextWindow")?;
        let size = current(descriptor, option(selection, "contextWindow"));
        entry.runtime["contextWindowTokens"][size.as_str()?].as_u64()
    }

    /// The model the program means by a name it reports.
    pub fn slug_of(&self, reported: &str) -> String {
        let found = self
            .find(reported)
            .or_else(|| self.find(&DATED.replace(reported, "")));
        found
            .map_or(reported, |entry| text(&entry.model["slug"]))
            .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_are_asked_for_as_the_original_asks() {
        let cases: Value = serde_json::from_str(contract::CLAUDE_CASES_JSON).expect("json");
        let cases = &cases["selections"];
        let catalog = Catalog::new(&cases["customModels"]);
        let cases = cases["cases"].as_array().expect("cases");
        assert!(cases.len() > 50);
        for case in cases {
            let (selection, expected) = (&case["selection"], &case["compiled"]);
            let choice = catalog.compile(selection);
            let held = |name: &str| expected[name].as_str().map(str::to_owned);
            let expected = Choice {
                model: held("apiModelId").expect("a model"),
                effort: held("effort"),
                prompt_effort: held("promptEffort"),
                settings: expected["settings"].clone(),
                pinned: held("pinnedAlias"),
            };
            assert_eq!(choice, expected, "{selection}");
            let window = catalog.context_window(selection);
            assert_eq!(window, case["contextWindow"].as_u64(), "{selection}");
        }
    }

    #[test]
    fn ranges_hold_the_versions_they_name() {
        for (version, range, expected) in [
            ("2.1.358", ">=2.1.301", true),
            ("2.1.100", ">=2.1.111 <2.1.280", false),
            ("2.1.200", ">=2.1.111 <2.1.280", true),
            ("2.0.0", "^1.2 || ^2", true),
            ("0.3.1", "^0.2", false),
            ("x", ">=1", false),
        ] {
            assert_eq!(is_in_range(version, range), expected, "{version} {range}");
        }
    }
}
