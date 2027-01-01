//! How a run ends: everything of it that is still open is closed with it.

use super::state::{self, is_at_work};
use super::*;

/// Why a run ended, if not because it was done.
pub struct End {
    pub status: &'static str,
    /// What went wrong, for a run that failed.
    pub failure: Option<Value>,
}

impl End {
    pub fn of(status: &'static str) -> Self {
        Self {
            status,
            failure: None,
        }
    }

    pub fn failed(class: &str, message: &str) -> Self {
        let failure = json!({
            "class": class, "message": message, "code": null, "retryable": null,
        });
        Self {
            status: "failed",
            failure: Some(failure),
        }
    }
}

/// A run while it is at work on this attempt.
pub fn current(
    connection: &Connection,
    run: &str,
    attempt: &Value,
) -> Result<Option<Value>, Refusal> {
    let run = state::find(connection, "runs", &run.into())?;
    Ok(run.filter(|run| is_at_work(run) && run["activeAttemptId"] == *attempt))
}

fn closed(row: &Value, status: &str, at: &str) -> Value {
    let mut row = with(row, json!({ "status": status, "completedAt": at }));
    for (field, value) in [("updatedAt", json!(at)), ("streaming", json!(false))] {
        if row.get(field).is_some() {
            row[field] = value;
        }
    }
    row
}

/// Ends a run that is at work, from what its rows say is open.
pub fn plan(connection: &Connection, run: &Value, end: &End, at: &str) -> Result<Plan, Refusal> {
    const OPEN: &str = "('pending', 'running', 'waiting')";
    let thread = thread::text(&run["threadId"]);
    let (run_id, root) = (thread::text(&run["id"]), &run["rootNodeId"]);
    // Ids hold no quotes, which are encoded.
    let of_run = format!("AND run_id = '{}'", run_id.replace('\'', "''"));
    let mut facts = Vec::new();
    let mut push = |kind, about, payload| facts.push(fact(kind, thread, about, payload, at));
    let items = state::of_thread(
        connection,
        "turn_items",
        thread,
        &format!("{of_run} ORDER BY ordinal"),
    )?;
    let open = format!("{of_run} AND status IN {OPEN} ORDER BY started_at, rowid");
    let nodes = state::of_thread(connection, "nodes", thread, &open)?;
    let of_node = |node: &Value| {
        let items = items.iter().filter(|item| {
            matches!(
                thread::text(&item["status"]),
                "pending" | "running" | "waiting"
            )
        });
        items
            .filter(|item| item["nodeId"] == node["id"])
            .cloned()
            .collect::<Vec<_>>()
    };
    let pending = "AND status = 'pending' ORDER BY rowid";
    for request in state::of_thread(connection, "runtime_requests", thread, pending)? {
        let Some(node) = nodes.iter().find(|node| node["id"] == request["nodeId"]) else {
            continue;
        };
        let about = about_node(run, &node["id"]);
        let fields = json!({ "status": "cancelled", "resolvedAt": at });
        push(
            "runtime-request.updated",
            about.clone(),
            with(&request, fields),
        );
        push("node.updated", about.clone(), closed(node, "cancelled", at));
        for item in of_node(node) {
            push(
                "turn-item.updated",
                about.clone(),
                closed(&item, "cancelled", at),
            );
        }
    }
    for node in &nodes {
        let is_closed = node["id"] == *root || node["status"] == "waiting";
        if is_closed || node["kind"] == "todo_list" {
            continue;
        }
        let about = about_node(run, &node["id"]);
        push(
            "node.updated",
            about.clone(),
            closed(node, "interrupted", at),
        );
        for item in of_node(node) {
            push(
                "turn-item.updated",
                about.clone(),
                closed(&item, "interrupted", at),
            );
        }
    }
    // A text the agent had begun, whose node was never told of.
    for item in items.iter().filter(|item| {
        item["status"] == "running" && !nodes.iter().any(|node| node["id"] == item["nodeId"])
    }) {
        let about = about_node(run, &item["nodeId"]);
        if let Some(message) = state::find(connection, "messages", &item["messageId"])? {
            let fields = json!({ "streaming": false, "updatedAt": at });
            push("message.updated", about.clone(), with(&message, fields));
        }
        push("turn-item.updated", about, closed(item, "interrupted", at));
    }
    let provider_thread = state::get(connection, "provider_threads", &run["providerThreadId"])?;
    let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
    let turns = "AND status IN ('pending', 'running') ORDER BY ordinal";
    let turns = state::of_thread(connection, "provider_turns", thread, turns)?;
    let turn = turns
        .into_iter()
        .find(|turn| turn["runAttemptId"] == attempt["id"]);
    if let Some(turn) = &turn {
        let fields = json!({
            "status": end.status,
            "completedAt": at,
            "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "unavailable",
            },
        });
        let about = about_node(run, root);
        push("provider-turn.updated", about.clone(), with(turn, fields));
        let fields = json!({ "updatedAt": at });
        push(
            "provider-thread.updated",
            about,
            with(&provider_thread, fields),
        );
    }
    let ended = json!({ "status": end.status, "completedAt": at });
    push(
        "run-attempt.updated",
        about_run(run),
        with(&attempt, ended.clone()),
    );
    if end.status == "interrupted" {
        let asked = items
            .iter()
            .find(|item| item["type"] == "run_interrupt_request");
        let why = asked.and_then(|item| item["message"].as_str());
        let result = interrupt_result(run, why.unwrap_or(STOPPED_BY_USER), at);
        push("turn-item.updated", about_run(run), result);
    }
    if let (Some(failure), Some(turn)) = (&end.failure, &turn) {
        let native = format!("terminal-failure:{}", thread::text(&turn["id"]));
        let item = with(
            &signal(run, "", at, json!({})),
            json!({
                "id": ids::of_item("turn-item", DRIVER, &native),
                "providerTurnId": turn["id"],
                "status": "failed",
                "title": "Provider error",
                "type": "error",
                "failure": failure,
            }),
        );
        push("turn-item.updated", about_run(run), item);
    }
    push("run.updated", about_run(run), with(run, ended.clone()));
    let node = state::get(connection, "nodes", root)?;
    push("node.updated", about_run(run), with(&node, ended));
    let mut idle = with(
        &provider_thread,
        json!({ "status": "idle", "updatedAt": at }),
    );
    if turn.as_ref().is_some_and(|turn| turn["ordinal"] == 1) {
        // Said only of a conversation that is gone on with.
        idle = without(without(idle, "pendingBackgroundTasks"), "goal");
    }
    let about = json!({ "providerInstanceId": run["providerInstanceId"] });
    push("provider-thread.updated", about, idle);
    Ok(Plan {
        facts,
        effects: vec![capture(run, &node["checkpointScopeId"])],
        ..Plan::default()
    })
}

/// A run whose agent could not be made ready for it.
pub fn unopened(
    connection: &Connection,
    run: &Value,
    message: &str,
    at: &str,
) -> Result<Plan, Refusal> {
    let failure = End::failed("provider_error", message).failure;
    let item = signal(
        run,
        "provider-session-open-failure",
        at,
        json!({
            "status": "failed",
            "title": "Provider session failed to open",
            "type": "error",
            "failure": failure,
        }),
    );
    let ended = json!({ "status": "failed", "completedAt": at });
    let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
    let node = state::get(connection, "nodes", &run["rootNodeId"])?;
    let thread = thread::text(&run["threadId"]);
    let facts = [
        ("turn-item.updated", item),
        ("run.updated", with(run, ended.clone())),
        ("run-attempt.updated", with(&attempt, ended.clone())),
        ("node.updated", with(&node, ended)),
    ];
    Ok(Plan {
        facts: facts
            .into_iter()
            .map(|(kind, payload)| fact(kind, thread, about_run(run), payload, at))
            .collect(),
        ..Plan::default()
    })
}
