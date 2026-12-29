//! How often the server works in the background: a preset, or a preset with
//! some of its values changed, and the older fields that say the same.

use serde_json::{Value, json};

use super::patch::{deep_merge, object};
use super::{Document, RULES, field};
use crate::presence::Rules;

const INTERVALS: [&str; 2] = ["automaticGitFetchInterval", "providerHealthRefreshInterval"];

fn preset(profile: &str) -> &'static Document {
    let preset = RULES["activity"]["presets"][profile].as_object();
    preset.expect("a preset for every profile")
}

fn standard() -> &'static str {
    RULES["activity"]["profile"]
        .as_str()
        .expect("contract data")
}

fn base_profile(activity: &Value) -> &str {
    let named = if activity["profile"] == "custom" {
        &activity["baseProfile"]
    } else {
        &activity["profile"]
    };
    named.as_str().unwrap_or(standard())
}

/// Every value in effect, `profile` being the preset it starts from.
fn resolve(activity: &Value) -> Document {
    let mut resolved = preset(base_profile(activity)).clone();
    if activity["profile"] == "custom" {
        resolved.extend(object(&activity["overrides"]));
    }
    resolved
}

fn same(left: &Value, right: &Value) -> bool {
    match (left.as_f64(), right.as_f64()) {
        (Some(left), Some(right)) => left == right,
        _ => left == right,
    }
}

/// Only what differs from the preset is an override, and with none it is the preset.
fn normalize(activity: &Value) -> Value {
    let base = base_profile(activity);
    let resolved = resolve(activity);
    let differing = preset(base)
        .iter()
        .filter(|(key, value)| !same(value, &resolved[*key]))
        .map(|(key, _)| (key.clone(), resolved[key].clone()));
    let overrides: Document = differing.collect();
    if overrides.is_empty() {
        return json!({ "schemaVersion": 1, "profile": base, "overrides": {} });
    }
    json!({
        "schemaVersion": 1,
        "profile": "custom",
        "baseProfile": base,
        "overrides": overrides,
    })
}

/// The settings' activity, read from the older fields when only they are set.
fn of(settings: &Document) -> Value {
    let activity = field(settings, "backgroundActivity");
    let is_default = activity["profile"] == standard()
        && activity.get("baseProfile").is_none()
        && object(&activity["overrides"]).is_empty();
    let legacy = field(settings, "backgroundActivityProfile");
    let legacy = legacy.as_str().unwrap_or(standard());
    let differs_from = |profile: &str| {
        INTERVALS
            .iter()
            .any(|key| !same(field(settings, key), &preset(profile)[*key]))
    };
    if is_default && (legacy != standard() || differs_from(standard())) {
        let overrides: Document = INTERVALS
            .iter()
            .map(|key| ((*key).to_owned(), field(settings, key).clone()))
            .collect();
        return normalize(&json!({
            "profile": "custom",
            "baseProfile": legacy,
            "overrides": overrides,
        }));
    }
    normalize(&json!({
        "profile": "custom",
        "baseProfile": base_profile(activity),
        "overrides": resolve(activity),
    }))
}

/// Milliseconds between fetches of a branch that is watched, 0 for never.
pub fn git_fetch_interval(settings: &Document) -> u64 {
    let interval = &resolve(&of(settings))["automaticGitFetchInterval"];
    interval.as_f64().unwrap_or(30_000.0) as u64
}

/// Which clients count as looking at something.
pub fn watching(settings: &Document) -> Rules {
    let activity = of(settings);
    Rules {
        hidden: base_profile(&activity) == "performance",
        pause_on_low_power: resolve(&activity)["pauseWhenClientLowPower"] == true,
    }
}

/// The four activity settings after `patch`, whose own keys for them are taken out.
pub fn patched(current: &Document, patch: &mut Document) -> Document {
    let before = of(current);
    let mut intervals = Document::new();
    for key in INTERVALS {
        if let Some(value) = patch.shift_remove(key) {
            intervals.insert(key.into(), value);
        }
    }
    let profile = patch.shift_remove("backgroundActivityProfile");
    let after = match (patch.shift_remove("backgroundActivity"), profile) {
        (Some(Value::Object(changes)), _) => {
            let mut merged = object(&before);
            let overrides = changes.get("overrides").cloned();
            deep_merge(&mut merged, changes);
            if let Some(overrides) = overrides {
                merged.insert("overrides".into(), overrides);
            }
            merged.into()
        }
        (_, Some(profile)) if intervals.is_empty() => json!({ "profile": profile }),
        (_, Some(profile)) => {
            json!({ "profile": "custom", "baseProfile": profile, "overrides": intervals })
        }
        (_, None) if intervals.is_empty() => before,
        (_, None) => {
            let mut overrides = object(&before["overrides"]);
            overrides.extend(intervals);
            json!({
                "profile": "custom",
                "baseProfile": base_profile(&before),
                "overrides": overrides,
            })
        }
    };
    let activity = normalize(&after);
    let resolved = resolve(&activity);
    let mut settings = Document::new();
    settings.insert(
        "backgroundActivityProfile".into(),
        resolved["profile"].clone(),
    );
    for key in INTERVALS {
        settings.insert(key.into(), resolved[key].clone());
    }
    settings.insert("backgroundActivity".into(), activity);
    settings
}
