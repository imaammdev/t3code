//! The short form of a shell a client may ask for: fields at their usual value
//! are left out, and ids that repeat are sent once and named by position.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{CONTRACT, Object};

#[derive(Clone, Copy, Debug, Default)]
pub struct WireOptions {
    /// Leave out fields at their usual value.
    pub compact: bool,
    /// Send repeated ids once.
    pub intern: bool,
}

/// Shortens a snapshot, returning the ids its positions stand for.
pub fn shorten(mut snapshot: Object, options: WireOptions) -> (Object, Vec<String>) {
    if options.compact {
        for (key, compact) in [
            ("projects", compact_project as fn(Object) -> Object),
            ("threads", compact_thread),
            ("archivedThreads", compact_thread),
        ] {
            let Some(Value::Array(rows)) = snapshot.get_mut(key) else {
                continue;
            };
            if rows.is_empty() {
                snapshot.shift_remove(key);
                continue;
            }
            for row in rows {
                if let Value::Object(fields) = row {
                    *row = Value::Object(compact(std::mem::take(fields)));
                }
            }
        }
    }
    if options.compact
        && snapshot
            .get("counts")
            .is_some_and(|counts| *counts == json!([]))
    {
        snapshot.shift_remove("counts");
    }
    let ids = if options.intern {
        intern(&mut snapshot)
    } else {
        Vec::new()
    };
    (snapshot, ids)
}

/// Tells the client how the message around a snapshot was shortened.
pub fn mark(message: &mut Object, ids: Vec<String>, options: WireOptions) {
    if options.compact {
        message.insert("compactShell".into(), true.into());
    }
    if !ids.is_empty() {
        message.insert("ids".into(), ids.into());
    }
}

/// Whether a field holds the value its rule lets a compact row leave out.
fn is_usual(rule: Option<&Value>, value: &Value) -> bool {
    match rule {
        Some(Value::String(rule)) if rule == "null" => value.is_null(),
        Some(Value::String(rule)) if rule == "empty-array" => {
            value.as_array().is_some_and(Vec::is_empty)
        }
        Some(Value::Object(rule)) => rule.get("default") == Some(value),
        _ => false,
    }
}

pub(super) fn compact_project(row: Object) -> Object {
    let same_update = row["updatedAt"] == row["createdAt"];
    row.into_iter()
        .filter(|(key, value)| {
            let repeated = key == "updatedAt" && same_update;
            !repeated && !is_usual(CONTRACT.project_fields.get(key), value)
        })
        .collect()
}

pub(super) fn compact_thread(row: Object) -> Object {
    let baseline = match &row["settledAt"] {
        settled @ Value::String(_) => settled,
        _ => &row["createdAt"],
    };
    let derived = [
        (
            "providerInstanceId",
            row["providerInstanceId"] == row["modelSelection"]["instanceId"],
        ),
        (
            "visibleItemCount",
            row["visibleItemCount"] == row["itemCount"],
        ),
        ("updatedAt", &row["updatedAt"] == baseline),
    ];
    let id = row["id"].clone();
    let mut compact = Object::new();
    for (key, mut value) in row {
        if is_usual(CONTRACT.thread_fields.get(&key), &value) || derived.contains(&(&key, true)) {
            continue;
        }
        if key == "lineage"
            && let Value::Object(lineage) = &mut value
        {
            lineage.retain(|key, value| match key.as_str() {
                "parentThreadId" | "relationshipToParent" => !value.is_null(),
                "rootThreadId" => *value != id,
                _ => true,
            });
            if lineage.is_empty() {
                continue;
            }
        }
        compact.insert(key, value);
    }
    compact
}

const PROJECT_ID_FIELDS: [&str; 2] = ["id", "workspaceRoot"];
const THREAD_ID_FIELDS: [&str; 8] = [
    "id",
    "projectId",
    "providerInstanceId",
    "branch",
    "worktreePath",
    "activeProviderThreadId",
    "latestRunId",
    "activeRunId",
];

/// Calls `visit` on every value that may repeat across rows, in the order
/// positions are handed out.
fn visit_ids(snapshot: &mut Object, visit: &mut dyn FnMut(&mut Value)) {
    fn fields(row: &mut Value, keys: &[&str], visit: &mut dyn FnMut(&mut Value)) {
        for key in keys {
            if let Some(value) = row.get_mut(*key) {
                visit(value);
            }
        }
    }
    fn model(row: &mut Value, key: &str, visit: &mut dyn FnMut(&mut Value)) {
        if let Some(selection) = row.get_mut(key) {
            fields(selection, &["instanceId", "model"], visit);
        }
    }
    fn list<'a>(container: &'a mut Object, key: &str) -> impl Iterator<Item = &'a mut Value> {
        container
            .get_mut(key)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
    }
    for project in list(snapshot, "projects") {
        fields(project, &PROJECT_ID_FIELDS, visit);
        model(project, "defaultModelSelection", visit);
    }
    for key in ["threads", "archivedThreads"] {
        for thread in list(snapshot, key) {
            fields(thread, &THREAD_ID_FIELDS, visit);
            model(thread, "modelSelection", visit);
            if let Some(lineage) = thread.get_mut("lineage") {
                fields(lineage, &["parentThreadId", "rootThreadId"], visit);
            }
            if let Some(Value::Array(history)) = thread.get_mut("providerInstanceHistory") {
                history.iter_mut().for_each(&mut *visit);
            }
        }
    }
    if let Some(Value::Object(older)) = snapshot.get_mut("olderSettled") {
        for count in list(older, "counts") {
            fields(count, &["projectId"], visit);
        }
    }
}

fn intern(snapshot: &mut Object) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    visit_ids(snapshot, &mut |value| {
        if let Value::String(text) = value
            && text.encode_utf16().nth(1).is_some()
        {
            *seen.entry(text.clone()).or_default() += 1;
        }
    });
    let mut ids: Vec<String> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    visit_ids(snapshot, &mut |value| {
        let Value::String(text) = value else { return };
        if seen.get(text.as_str()).is_none_or(|count| *count < 2) {
            return;
        }
        let position = *positions.entry(text.clone()).or_insert_with(|| {
            ids.push(text.clone());
            ids.len() - 1
        });
        *value = json!(position);
    });
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Object {
        let Value::Object(object) = value else {
            panic!("an object")
        };
        object
    }

    #[test]
    fn a_compact_thread_leaves_out_what_the_client_can_work_out() {
        let thread = json!({
            "createdBy": "user", "id": "t1", "projectId": "p1", "title": "One",
            "providerInstanceId": "codex",
            "modelSelection": { "instanceId": "codex", "model": "m" },
            "branch": null, "pullRequests": [], "pendingBackgroundTasks": [],
            "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": "t1" },
            "status": "idle", "itemCount": 3, "visibleItemCount": 3,
            "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-02T00:00:00.000Z",
            "settledAt": "2026-01-02T00:00:00.000Z",
        });
        assert_eq!(
            Value::Object(compact_thread(object(thread))).to_string(),
            json!({
                "id": "t1", "projectId": "p1", "title": "One",
                "modelSelection": { "instanceId": "codex", "model": "m" },
                "pullRequests": [], "itemCount": 3,
                "createdAt": "2026-01-01T00:00:00.000Z",
                "settledAt": "2026-01-02T00:00:00.000Z",
            })
            .to_string()
        );
    }

    #[test]
    fn a_fork_keeps_the_part_of_its_lineage_that_says_so() {
        let thread = json!({
            "id": "t2", "providerInstanceId": "a", "modelSelection": { "instanceId": "b" },
            "lineage": { "parentThreadId": "t1", "relationshipToParent": "fork", "rootThreadId": "t1", "sideChat": true },
            "itemCount": 0, "visibleItemCount": 5, "createdAt": "x", "updatedAt": "y", "settledAt": null,
        });
        let compact = compact_thread(object(thread.clone()));
        assert_eq!(compact["lineage"], thread["lineage"]);
        assert_eq!(compact["visibleItemCount"], 5);
        assert_eq!(compact["updatedAt"], "y");
        assert_eq!(compact["providerInstanceId"], "a");
        assert!(!compact.contains_key("itemCount") && !compact.contains_key("settledAt"));
    }

    #[test]
    fn repeated_ids_become_positions_in_order_of_first_use() {
        let snapshot = json!({
            "projects": [{ "id": "p1", "workspaceRoot": "/once" }, { "id": "p2" }],
            "threads": [
                { "id": "t1", "projectId": "p2", "title": "p1", "modelSelection": { "instanceId": "codex", "model": "x" } },
                { "id": "t2", "projectId": "p1", "modelSelection": { "instanceId": "codex", "model": "x" },
                  "lineage": { "parentThreadId": "t1" }, "providerInstanceHistory": ["codex"] },
            ],
            "olderSettled": { "counts": [{ "projectId": "p2", "count": 4 }] },
        });
        let options = WireOptions {
            compact: false,
            intern: true,
        };
        let (snapshot, ids) = shorten(object(snapshot), options);
        assert_eq!(ids, ["p1", "p2", "t1", "codex"]);
        assert_eq!(
            Value::Object(snapshot),
            json!({
                "projects": [{ "id": 0, "workspaceRoot": "/once" }, { "id": 1 }],
                "threads": [
                    { "id": 2, "projectId": 1, "title": "p1", "modelSelection": { "instanceId": 3, "model": "x" } },
                    { "id": "t2", "projectId": 0, "modelSelection": { "instanceId": 3, "model": "x" },
                      "lineage": { "parentThreadId": 2 }, "providerInstanceHistory": [3] },
                ],
                "olderSettled": { "counts": [{ "projectId": 1, "count": 4 }] },
            })
        );
    }

    #[test]
    fn empty_lists_are_left_out_only_of_a_compact_snapshot() {
        let empty = object(json!({ "projects": [], "threads": [], "archivedThreads": [] }));
        assert_eq!(shorten(empty.clone(), WireOptions::default()).0, empty);
        let options = WireOptions {
            compact: true,
            intern: true,
        };
        assert!(shorten(empty, options).0.is_empty());
    }
}
