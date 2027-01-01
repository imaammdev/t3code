//! The provider list in the forms a client of `subscribeServerConfig` can ask
//! for: without what it holds already, and with repeated options named once.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::snapshot::PROVIDERS;

/// How old the check time a client holds may get before it is told of a new one.
const STAMP_AFTER_MS: i64 = 5 * 60_000;

const LISTS: [&str; 3] = ["models", "slashCommands", "skills"];

fn asked(payload: &Value, key: &str) -> bool {
    payload[key] == true
}

/// The list as this client reads it, before anything it holds is left out.
pub fn shown(reports: &[Value], payload: &Value) -> Vec<Value> {
    if !asked(payload, "workspaceSnapshotsOnDemand") {
        return reports.to_vec();
    }
    let mut shown = super::without_folders(reports);
    if asked(payload, "providerCatalogsOnDemand") {
        let digests = asked(payload, "providerCatalogDigests");
        for report in &mut shown {
            let scans = PROVIDERS["scansFolders"].as_array().expect("contract data");
            if scans.contains(&report["driver"]) && report.get("availability").is_none() {
                shorten(report, digests);
            }
        }
    }
    shown
}

fn shorten(report: &mut Value, digests: bool) {
    let commands = report["slashCommands"].take();
    let skills = report["skills"].take();
    let digest = hex::encode(Sha256::digest(json!([commands, skills]).to_string()));
    let names = commands.as_array().into_iter().flatten();
    let names = names.filter(|command| !digests || command["name"] == "compact");
    report["slashCommands"] = names
        .map(|command| json!({ "name": command["name"] }))
        .collect();
    if digests {
        report["skills"] = json!([]);
        report["catalogDigest"] = digest[..16].into();
        return;
    }
    let mut skills = skills.as_array().cloned().unwrap_or_default();
    for skill in skills.iter_mut().filter_map(Value::as_object_mut) {
        skill.shift_remove("description");
        skill.shift_remove("shortDescription");
    }
    report["skills"] = skills.into();
}

fn unstamped(reports: &[Value], every_stamp: bool) -> Vec<Value> {
    let mut reports = reports.to_vec();
    for report in &mut reports {
        report["checkedAt"] = "".into();
        for key in ["usageLimits", "versionAdvisory"] {
            if every_stamp && report[key].get("checkedAt").is_some() {
                report[key]["checkedAt"] = "".into();
            }
        }
    }
    reports
}

fn stamps(held: &[Value], next: &[Value]) -> Vec<Value> {
    let changed = |before: &Value, after: &Value| before["checkedAt"] != after["checkedAt"];
    held.iter()
        .zip(next)
        .filter_map(|(before, after)| {
            let mut stamp = Map::new();
            stamp.insert("instanceId".into(), after["instanceId"].clone());
            if changed(before, after) {
                stamp.insert("checkedAt".into(), after["checkedAt"].clone());
            }
            for (key, name) in [
                ("usageLimits", "usageLimitsCheckedAt"),
                ("versionAdvisory", "versionAdvisoryCheckedAt"),
            ] {
                if changed(&before[key], &after[key]) {
                    stamp.insert(name.into(), after[key]["checkedAt"].clone());
                }
            }
            (stamp.len() > 1).then(|| stamp.into())
        })
        .collect()
}

fn is_fresh_stamp(held: &[Value], next: &[Value]) -> bool {
    let time = |report: &Value| {
        let text = report["checkedAt"].as_str()?;
        crate::auth::from_iso(text)
    };
    held.iter().zip(next).all(|(before, after)| {
        let elapsed = time(after)
            .zip(time(before))
            .map(|(after, before)| after - before);
        elapsed.is_some_and(|elapsed| (0..STAMP_AFTER_MS).contains(&elapsed))
    })
}

fn deltas(held: &[Value], next: &[Value]) -> Vec<Value> {
    let held: HashMap<&str, &Value> = held
        .iter()
        .filter_map(|report| Some((report["instanceId"].as_str()?, report)))
        .collect();
    next.iter()
        .map(|report| {
            let id = report["instanceId"].as_str().unwrap_or_default();
            let Some(base) = held.get(id) else {
                return report.clone();
            };
            let mut report = report.clone();
            let fields = report.as_object_mut().expect("a report");
            for key in LISTS {
                let list = fields.shift_remove(key).unwrap_or_default();
                if base[key] != list {
                    fields.insert(key.into(), list);
                }
            }
            report
        })
        .collect()
}

/// The event that brings a client from the list it holds to the next one, if
/// it has to be told, and whether it then holds the next one.
pub fn change(held: &[Value], next: &[Value], payload: &Value) -> (Option<Value>, bool) {
    if held == next {
        return (None, false);
    }
    let event = |kind: &str, payload: Value| {
        Some(json!({ "version": 1, "type": kind, "payload": payload }))
    };
    if asked(payload, "checkStampDeltas") && unstamped(held, true) == unstamped(next, true) {
        let stamps = stamps(held, next);
        let news = (!stamps.is_empty()).then(|| json!({ "providers": stamps }));
        return (
            news.and_then(|news| event("checkStampsUpdated", news)),
            true,
        );
    }
    if !asked(payload, "providerStatusDeltas") {
        return (
            event("providerStatuses", compact(next.to_vec(), payload)),
            true,
        );
    }
    if !asked(payload, "checkStampDeltas")
        && unstamped(held, false) == unstamped(next, false)
        && is_fresh_stamp(held, next)
    {
        return (None, false);
    }
    let news = compact(deltas(held, next), payload);
    (event("providerStatusDeltas", news), true)
}

/// `{providers}`, and with it the option lists that several models share.
pub fn compact(mut reports: Vec<Value>, payload: &Value) -> Value {
    if !asked(payload, "modelCapabilityProfiles") {
        return json!({ "providers": reports });
    }
    let options = |model: &Value| {
        let options = &model["capabilities"]["optionDescriptors"];
        let is_some = options
            .as_array()
            .is_some_and(|options| !options.is_empty());
        is_some.then(|| options.to_string())
    };
    let mut seen = HashSet::new();
    let mut shared = HashSet::new();
    let mut order: Vec<(String, Value)> = Vec::new();
    let models = |report: &Value| report["models"].as_array().cloned().unwrap_or_default();
    for model in reports.iter().flat_map(models) {
        let Some(key) = options(&model) else { continue };
        if seen.insert(key.clone()) {
            order.push((key, model["capabilities"]["optionDescriptors"].clone()));
        } else {
            shared.insert(key);
        }
    }
    let profiles: Vec<(String, Value)> = order
        .into_iter()
        .filter(|(key, _)| shared.contains(key))
        .collect();
    if profiles.is_empty() {
        return json!({ "providers": reports });
    }
    let models = reports
        .iter_mut()
        .filter_map(|report| report.get_mut("models")?.as_array_mut())
        .flatten();
    for model in models {
        let Some(key) = options(model) else { continue };
        if let Some(at) = profiles.iter().position(|(profile, _)| *profile == key) {
            let capabilities = model["capabilities"].as_object_mut().expect("options");
            capabilities.shift_remove("optionDescriptors");
            capabilities.insert("optionProfileId".into(), format!("p{at}").into());
        }
    }
    let profiles: Map<String, Value> = profiles
        .into_iter()
        .enumerate()
        .map(|(at, (_, options))| (format!("p{at}"), options))
        .collect();
    json!({ "providers": reports, "modelCapabilityProfiles": profiles })
}
