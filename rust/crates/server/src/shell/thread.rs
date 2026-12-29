//! One shell row per thread, worked out from the rows `store` reads.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::background::{Work, blocked_on_thread_wait};
use super::store::ReadError;
use super::{CONTRACT, Object, tools};
use crate::auth::{from_iso, to_iso};
use crate::keybindings::trim;

/// The results of the original's queries, under the original's column names.
#[derive(Default)]
pub struct Rows {
    pub threads: Vec<Object>,
    pub forks: Vec<Object>,
    pub fork_runs: Vec<Object>,
    pub item_counts: Vec<Object>,
    pub provider_threads: Vec<Object>,
    pub pending_items: Vec<Object>,
}

pub(crate) fn document(text: &Value, what: &str) -> Result<Value, ReadError> {
    let text = text
        .as_str()
        .ok_or_else(|| ReadError::Document(format!("{what} is empty")))?;
    serde_json::from_str(text).map_err(|error| ReadError::Document(format!("{what}: {error}")))
}

fn optional_document(text: &Value, what: &str) -> Result<Option<Value>, ReadError> {
    match text {
        Value::Null => Ok(None),
        text => document(text, what).map(Some),
    }
}

/// A stored time in the one form clients are sent.
fn time(value: &Value) -> Value {
    match value.as_str() {
        Some(text) => match from_iso(text) {
            Some(at) => to_iso(at).into(),
            None => value.clone(),
        },
        None => Value::Null,
    }
}

fn millis(value: &Value) -> i64 {
    value.as_str().and_then(from_iso).unwrap_or(i64::MIN)
}

/// Older rows name the provider under `provider`, and options may be a record.
pub fn model_selection(stored: &Value) -> Value {
    let Value::Object(stored) = stored else {
        return Value::Null;
    };
    let present = |key: &str| stored.get(key).filter(|value| !value.is_null());
    let mut selection = Object::new();
    if let Some(instance) = present("instanceId").or(present("provider")) {
        selection.insert("instanceId".into(), instance.clone());
    }
    if let Some(model) = present("model") {
        selection.insert("model".into(), model.clone());
    }
    match present("options") {
        Some(Value::Object(record)) => {
            let options = record.iter().filter_map(|(id, value)| {
                let value = match value {
                    Value::String(text) if !trim(text).is_empty() => json!(trim(text)),
                    Value::Bool(_) => value.clone(),
                    _ => return None,
                };
                (!trim(id).is_empty()).then(|| json!({ "id": trim(id), "value": value }))
            });
            selection.insert("options".into(), options.collect());
        }
        Some(options) => {
            selection.insert("options".into(), options.clone());
        }
        None => {}
    }
    Value::Object(selection)
}

/// Older rows held one pull request; an empty list means it was unlinked.
fn pull_requests(thread: &Value) -> Vec<Value> {
    if let Some(Value::Array(links)) = thread.get("pullRequests") {
        return links.clone();
    }
    let linked = &thread["linkedPullRequest"];
    let Some(url) = linked["url"].as_str() else {
        return Vec::new();
    };
    let host = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .map(|authority| authority.rsplit('@').next().unwrap_or(authority))
        .map(|host| host.split(':').next().unwrap_or(host).to_lowercase())
        .filter(|host| !host.is_empty());
    let repository = linked["repository"].as_str().unwrap_or_default();
    vec![json!({
        "host": host.unwrap_or_else(|| "unknown".into()),
        "repository": trim(repository).to_lowercase(),
        "number": linked["number"],
        "url": url,
        "source": "manual",
        "linkedAt": "1970-01-01T00:00:00.000Z",
        "snapshot": null,
        "stack": null,
    })]
}

/// Tags that do not read as a list of text are dropped, never the thread.
fn tags(thread: &Value) -> Option<Value> {
    let tags = thread["tags"].as_array()?;
    (!tags.is_empty() && tags.iter().all(Value::is_string)).then(|| tags.clone().into())
}

/// Open statistics only rank search results, so a shape this server cannot
/// read becomes null.
fn opens(thread: &Value) -> Value {
    let opens = &thread["opens"];
    let picks = opens["picks"].as_array();
    let readable = opens["openedAt"].is_number()
        && opens.get("scoredAt").is_none_or(Value::is_number)
        && opens["score"].as_f64().is_some_and(|score| score >= 0.0)
        && picks.is_some_and(|picks| {
            picks.len() <= 3
                && picks.iter().all(|pick| {
                    let query = pick["query"].as_str();
                    query.is_some_and(|query| query.encode_utf16().count() <= 32)
                        && pick["at"].is_number()
                })
        });
    if readable { opens.clone() } else { Value::Null }
}

struct ErrorSummary {
    reset_at: Value,
    message: Value,
    class: Value,
    code: Value,
}

/// The session's own error outranks the run's, whose details then only apply
/// when both say the same.
fn error_summary(failed_item: Option<&Value>, session_error: &Value) -> ErrorSummary {
    let failure = failed_item
        .filter(|item| item["type"] == "error")
        .map_or(&Value::Null, |item| &item["failure"]);
    let current = if !session_error.is_null() && *session_error != failure["message"] {
        &Value::Null
    } else {
        failure
    };
    let reset_at = if current["class"] == "usage_limit" {
        current["resetAt"].clone()
    } else {
        Value::Null
    };
    ErrorSummary {
        reset_at,
        message: if session_error.is_null() {
            failure["message"].clone()
        } else {
            session_error.clone()
        },
        class: current["class"].clone(),
        code: current["code"].clone(),
    }
}

/// A completed scheduled run is quiet unless a tool showed the user something.
fn is_quiet(tools: &Value) -> bool {
    let Some(tools) = tools.as_str() else {
        return false;
    };
    match serde_json::from_str::<Value>(tools) {
        Ok(Value::Array(tools)) => !tools
            .iter()
            .any(|tool| tools::is_reply(tool["toolName"].as_str(), &tool["output"])),
        _ => false,
    }
}

fn asked_at(item: &Value) -> &Value {
    match &item["startedAt"] {
        Value::Null => &item["updatedAt"],
        started => started,
    }
}

/// What the thread asks the user: a stored request, or a secret or link card.
/// A card stands in only for a question, and only when it is the newer one.
fn pending_request(row: &Object) -> Result<Value, ReadError> {
    let request =
        optional_document(&row["pending_request_payload_json"], "a request")?.map(|request| {
            json!({
                "id": request["id"],
                "kind": request["kind"],
                "createdAt": time(&request["createdAt"]),
                "blocking": request["responseCapability"]["type"] != "message",
            })
        });
    if let Some(request) = &request
        && request["kind"] != "user_input"
    {
        return Ok(request.clone());
    }
    let answered_at = &row["latest_user_authored_message_at"];
    let secret = optional_document(&row["pending_secret_request_payload_json"], "a secret card")?;
    let link = optional_document(&row["pending_link_request_payload_json"], "a link card")?
        .filter(|link| answered_at.is_null() || millis(answered_at) <= millis(asked_at(link)));
    let card = match (secret, link) {
        (Some(secret), Some(link)) => {
            if millis(&link["updatedAt"]) > millis(&secret["updatedAt"]) {
                Some(link)
            } else {
                Some(secret)
            }
        }
        (secret, link) => secret.or(link),
    };
    let Some(card) = card.filter(|card| !card["nodeId"].is_null()) else {
        return Ok(request.unwrap_or_default());
    };
    let created_at = asked_at(&card);
    if let Some(request) = request
        && millis(created_at) < millis(&request["createdAt"])
    {
        return Ok(request);
    }
    Ok(json!({
        "id": card["id"],
        "kind": "user_input",
        "createdAt": time(created_at),
        "blocking": true,
        "userOnly": true,
    }))
}

/// Every provider instance that worked in the thread itself, oldest first.
fn instance_history(id: &Value, provider_threads: &[Value]) -> Vec<Value> {
    let mut own: Vec<&Value> = provider_threads
        .iter()
        .filter(|thread| thread["appThreadId"] == *id && thread["ownerNodeId"].is_null())
        .collect();
    own.sort_by_cached_key(|thread| {
        let id = thread["id"].as_str().unwrap_or_default().to_owned();
        (millis(&thread["createdAt"]), id.to_lowercase(), id)
    });
    let mut history: Vec<Value> = Vec::new();
    for thread in own {
        if !history.contains(&thread["providerInstanceId"]) {
            history.push(thread["providerInstanceId"].clone());
        }
    }
    history
}

/// What a fork shows from its source: a marker, and the items it inherited.
struct ForkCount {
    source: String,
    count: i64,
}

fn fork_counts(rows: &Rows) -> Result<HashMap<&str, ForkCount>, ReadError> {
    let mut by_source: HashMap<&str, Vec<&Object>> = HashMap::new();
    for run in &rows.fork_runs {
        let source = run["thread_id"].as_str().unwrap_or_default();
        by_source.entry(source).or_default().push(run);
    }
    let mut counts = HashMap::new();
    for fork in &rows.forks {
        let source = fork["source_thread_id"].as_str().unwrap_or_default();
        let mut count = 1;
        if let Some(limit) = fork["source_ordinal"].as_i64() {
            count += fork["runless_item_count"].as_i64().unwrap_or(0);
            let created_at = millis(&fork["created_at"]);
            let inherited: Option<HashSet<String>> =
                match optional_document(&fork["fork_run_ids_json"], "a fork's runs")? {
                    None => None,
                    Some(ids) => {
                        Some(serde_json::from_value(ids).map_err(|error| {
                            ReadError::Document(format!("a fork's runs: {error}"))
                        })?)
                    }
                };
            for run in by_source.get(source).into_iter().flatten() {
                let is_inherited = match &inherited {
                    Some(ids) => run["run_id"].as_str().is_some_and(|id| ids.contains(id)),
                    None => {
                        run["rolled_back_at"].is_null()
                            || millis(&run["rolled_back_at"]) >= created_at
                    }
                };
                if run["ordinal"].as_i64().unwrap_or(0) <= limit && is_inherited {
                    count += run["item_count"].as_i64().unwrap_or(0);
                }
            }
        }
        counts.insert(
            fork["thread_id"].as_str().unwrap_or_default(),
            ForkCount {
                source: source.to_owned(),
                count,
            },
        );
    }
    Ok(counts)
}

fn grouped<'a>(
    rows: &'a [Object],
    read: impl Fn(&'a Object) -> Result<Value, ReadError>,
) -> Result<HashMap<&'a str, Vec<Value>>, ReadError> {
    let mut groups: HashMap<&str, Vec<Value>> = HashMap::new();
    for row in rows {
        let id = row["thread_id"].as_str().unwrap_or_default();
        groups.entry(id).or_default().push(read(row)?);
    }
    Ok(groups)
}

pub fn shells(rows: Rows) -> Result<Vec<Object>, ReadError> {
    let forks = fork_counts(&rows)?;
    let item_counts: HashMap<&str, i64> = rows
        .item_counts
        .iter()
        .filter_map(|row| Some((row["thread_id"].as_str()?, row["item_count"].as_i64()?)))
        .collect();
    let provider_threads = grouped(&rows.provider_threads, |row| {
        document(&row["payload_json"], "a provider thread")
    })?;
    let items = grouped(&rows.pending_items, |row| {
        let mut item = document(&row["payload_json"], "a turn item")?;
        if row["owning_provider_instance_id"].is_string() {
            item["owningProviderInstanceId"] = row["owning_provider_instance_id"].clone();
        }
        if row["owed_delivery"] == 1 {
            item["owedDelivery"] = true.into();
        }
        Ok(item)
    })?;
    let mut shells = Vec::with_capacity(rows.threads.len());
    for row in &rows.threads {
        let id = row["thread_id"].as_str().unwrap_or_default();
        let item_count = item_counts.get(id).copied().unwrap_or(0);
        let mut visible = item_count;
        if row["inherits_history"] == 1 {
            let mut seen = HashSet::new();
            let mut at = id;
            while let Some(fork) = forks.get(at) {
                if !seen.insert(at) {
                    break;
                }
                visible += fork.count;
                at = &fork.source;
            }
        }
        shells.push(shell(
            row,
            (item_count, visible),
            provider_threads.get(id).map_or(&[], Vec::as_slice),
            items.get(id).map_or(&[], Vec::as_slice),
        )?);
    }
    Ok(shells)
}

/// Fields a shell copies from its thread only when the thread has them.
const OPTIONAL_FIELDS: [&str; 11] = [
    "linkedPullRequest",
    "branchPullRequest",
    "issues",
    "activeOrderKey",
    "historyOrigin",
    "linkOrigin",
    "delegatedFrom",
    "workflowRun",
    "handoff",
    "movedFrom",
    "toolOverrides",
];

/// Times a shell copies from its thread, null when the thread has none.
const TIME_FIELDS: [&str; 11] = [
    "createdAt",
    "archivedAt",
    "settledAt",
    "unsettledAt",
    "snoozedUntil",
    "snoozedAt",
    "pinnedAt",
    "autoSettleDisabledAt",
    "lastResultAt",
    "lastVisitedAt",
    "deletedAt",
];

/// Everything else a shell copies, null when the thread has none.
const PLAIN_FIELDS: [&str; 18] = [
    "createdBy",
    "creationSource",
    "id",
    "projectId",
    "title",
    "providerInstanceId",
    "runtimeMode",
    "interactionMode",
    "branch",
    "worktreePath",
    "lineage",
    "forkedFrom",
    "activeProviderThreadId",
    "settledOverride",
    "pinOrderKey",
    "titleRegeneration",
    "lastTitleRegeneration",
    "limitRecovery",
];

fn shell(
    row: &Object,
    (item_count, visible_item_count): (i64, i64),
    provider_threads: &[Value],
    items: &[Value],
) -> Result<Object, ReadError> {
    let thread = document(&row["payload_json"], "a thread")?;
    let session_error = &row["last_error"];

    // A run that hit a usage limit holds the queue, so it is the one to show.
    let failed_item = optional_document(&row["terminal_failure_payload_json"], "a failure")?;
    let blocking = row["blocking_failure_payload_json"]
        .as_str()
        .filter(|_| !row["blocking_run_id"].is_null())
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(|item| error_summary(Some(item), session_error).class == "usage_limit");
    let is_blocked = blocking.is_some();
    let run = |key: &str| {
        let prefix = if is_blocked { "blocking" } else { "latest" };
        &row[&format!("{prefix}_run_{key}")]
    };
    let error = error_summary(blocking.as_ref().or(failed_item.as_ref()), session_error);
    let status = if is_blocked {
        "failed"
    } else {
        match row["latest_run_status"].as_str() {
            None => "idle",
            Some(
                status @ ("preparing" | "queued" | "starting" | "running" | "waiting" | "completed"
                | "interrupted" | "failed" | "cancelled" | "rolled_back"),
            ) => status,
            Some(_) => "failed",
        }
    };

    let pull_requests = pull_requests(&thread);
    let active_provider_thread = thread["activeProviderThreadId"].as_str();
    let work = Work {
        latest_run_status: Some(status).filter(|status| *status != "idle"),
        provider_threads,
        items,
        active_provider_thread_id: active_provider_thread,
        has_active_run: !row["active_run_id"].is_null(),
        pull_requests: &pull_requests,
    };
    let pending_tasks = work.pending_tasks();
    let running_subagents = work.running_subagents();
    let running_run = row["active_run_id"]
        .as_str()
        .filter(|_| row["active_run_status"] == "running");

    let run_activity = row["activity_run_status"]
        .as_str()
        .filter(|status| matches!(*status, "preparing" | "starting" | "running" | "waiting"));
    // A provider's own subagent works without runs; its live turn stands in.
    let runless_activity = match row["runless_work_status"].as_str() {
        _ if run_activity.is_some() => None,
        Some("pending") => Some("starting"),
        Some(status @ ("running" | "waiting")) => Some(status),
        _ => None,
    };
    let activity_started_at = if runless_activity.is_some() {
        &row["runless_work_started_at"]
    } else {
        &row["activity_run_started_at"]
    };

    let mut fields = Object::new();
    let mut set = |key: &str, value: Value| {
        fields.insert(key.to_owned(), value);
    };
    for key in PLAIN_FIELDS {
        set(key, thread[key].clone());
    }
    for key in TIME_FIELDS {
        set(key, time(&thread[key]));
    }
    for key in OPTIONAL_FIELDS {
        if let Some(value) = thread.get(key) {
            set(key, value.clone());
        }
    }
    set("modelSelection", model_selection(&thread["modelSelection"]));
    set("pullRequests", pull_requests.into());
    if !thread["activeOrderKey"].is_null() {
        set("activeOrderAt", time(&thread["activeOrderAt"]));
    }
    set("latestRunId", run("id").clone());
    set("latestRunRequestedAt", time(run("requested_at")));
    set("latestRunStartedAt", time(run("started_at")));
    set("latestRunCompletedAt", time(run("completed_at")));
    set(
        "latestRunStopRequested",
        (*run("stop_requested") == 1).into(),
    );
    set(
        "latestRunBackgroundWake",
        (*run("background_wake") == 1).into(),
    );
    set(
        "latestRunQuiet",
        (!is_blocked && is_quiet(&row["latest_run_quiet_tools_json"])).into(),
    );
    set(
        "latestRunPermissionDenied",
        (!is_blocked && row["latest_run_permission_denied"] == 1).into(),
    );
    set("activeRunId", row["active_run_id"].clone());
    set(
        "blockedOnThreadWait",
        blocked_on_thread_wait(running_run, items).into(),
    );
    if row["handoff_blocked"] == 1 {
        set("handoffBlocked", true.into());
    }
    set(
        "activityRunStatus",
        run_activity.or(runless_activity).into(),
    );
    set("activityRunStartedAt", time(activity_started_at));
    set("status", status.into());
    set("lastError", error.message);
    set("lastErrorClass", error.class);
    set("lastErrorCode", error.code);
    set("usageLimitResetAt", error.reset_at);
    set("pendingRuntimeRequest", pending_request(row)?);
    let guest_messages = thread["guestShare"]["messages"].as_array();
    let waiting_guests = guest_messages
        .into_iter()
        .flatten()
        .filter(|message| message["status"] == "pending")
        .count();
    set("pendingGuestMessageCount", waiting_guests.into());
    // The original always sends null here too.
    set("latestVisibleMessage", Value::Null);
    set("latestUserMessageAt", time(&row["latest_user_message_at"]));
    set(
        "latestUserAuthoredMessageAt",
        time(&row["latest_user_authored_message_at"]),
    );
    set(
        "hasActionableProposedPlan",
        (row["has_actionable_proposed_plan"] == 1).into(),
    );
    if running_subagents > 0 || pending_tasks.iter().any(|task| task["kind"] == "subagent") {
        set("runningSubagentCount", running_subagents.into());
    }
    set("pendingBackgroundTasks", pending_tasks.into());
    set(
        "providerInstanceHistory",
        instance_history(&thread["id"], provider_threads).into(),
    );
    let goal = provider_threads
        .iter()
        .find(|thread| {
            active_provider_thread.is_some() && thread["id"].as_str() == active_provider_thread
        })
        .map_or(Value::Null, |thread| thread["goal"].clone());
    set("goal", goal);
    set("itemCount", item_count.into());
    set("visibleItemCount", visible_item_count.into());
    // The column can be ahead of the document.
    let updated_at = match from_iso(row["updated_at"].as_str().unwrap_or_default()) {
        Some(at) => to_iso(at).into(),
        None => time(&thread["updatedAt"]),
    };
    set("updatedAt", updated_at);
    if let Some(group) = thread.get("group").filter(|group| !group.is_null()) {
        set("group", group.clone());
    }
    if let Some(tags) = tags(&thread) {
        set("tags", tags);
    }
    set("opens", opens(&thread));

    Ok(CONTRACT
        .thread_fields
        .keys()
        .filter_map(|key| Some((key.clone(), fields.remove(key)?)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_error_hides_a_different_failures_details() {
        let limit = json!({ "type": "error", "failure": {
            "class": "usage_limit", "message": "Limit", "code": "c", "resetAt": "soon",
        } });
        let own = error_summary(Some(&limit), &Value::Null);
        assert_eq!(
            [own.message, own.class, own.code, own.reset_at],
            ["Limit", "usage_limit", "c", "soon"]
        );
        let same = error_summary(Some(&limit), &json!("Limit"));
        assert_eq!(same.class, "usage_limit");
        let other = error_summary(Some(&limit), &json!("Gone"));
        assert_eq!(other.message, "Gone");
        assert!(other.class.is_null() && other.code.is_null() && other.reset_at.is_null());
    }

    #[test]
    fn older_stored_shapes_read_as_the_current_ones() {
        assert_eq!(
            model_selection(
                &json!({ "provider": "codex", "model": "m", "options": { "effort": " high ", "fast": true, "n": 1 } })
            ),
            json!({ "instanceId": "codex", "model": "m", "options": [
                { "id": "effort", "value": "high" }, { "id": "fast", "value": true },
            ] })
        );
        let linked = json!({ "linkedPullRequest": {
            "repository": "T3/Code", "number": 4, "url": "https://GitHub.com/T3/Code/pull/4",
        } });
        let links = pull_requests(&linked);
        assert_eq!(links[0]["host"], "github.com");
        assert_eq!(links[0]["repository"], "t3/code");
        assert!(
            pull_requests(
                &json!({ "pullRequests": [], "linkedPullRequest": linked["linkedPullRequest"] })
            )
            .is_empty()
        );
        assert_eq!(tags(&json!({ "tags": ["a", 1] })), None);
        assert!(opens(&json!({ "opens": { "openedAt": 1 } })).is_null());
    }

    #[test]
    fn a_card_replaces_only_an_older_question() {
        let at = |minute: u8| format!("2026-01-01T00:0{minute}:00.000Z");
        let row = |kind: &str, asked: u8, card: u8, answered: Option<u8>| -> Object {
            let request = json!({ "id": "q", "kind": kind, "createdAt": at(asked), "responseCapability": { "type": "live" } });
            let link = json!({ "id": "card", "nodeId": "n", "startedAt": at(card), "updatedAt": at(card) });
            let Value::Object(row) = json!({
                "pending_request_payload_json": request.to_string(),
                "pending_secret_request_payload_json": null,
                "pending_link_request_payload_json": link.to_string(),
                "latest_user_authored_message_at": answered.map(at),
            }) else {
                unreachable!()
            };
            row
        };
        let id = |row: Object| pending_request(&row).unwrap()["id"].clone();
        assert_eq!(id(row("user_input", 1, 2, None)), "card");
        assert_eq!(id(row("user_input", 3, 2, None)), "q");
        assert_eq!(id(row("command", 1, 2, None)), "q");
        assert_eq!(id(row("user_input", 1, 2, Some(3))), "q");
    }
}
