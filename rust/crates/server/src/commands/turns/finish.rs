//! How a run ends: everything of it that is still open is closed with it.

use super::state::{self, is_at_work};
use super::*;

/// Why a run ended, if not because it was done.
#[derive(Clone)]
pub struct End {
    pub status: &'static str,
    /// What went wrong, for a run that failed.
    pub failure: Option<Value>,
    /// What its agent still has to say of its turn.
    pub turn: Value,
    /// What its agent has to say of what went wrong besides.
    pub item: Value,
}

impl End {
    pub fn of(status: &'static str) -> Self {
        Self {
            status,
            failure: None,
            turn: Value::Null,
            item: Value::Null,
        }
    }

    pub fn failed(class: &str, message: &str) -> Self {
        let failure = json!({
            "class": class, "message": message, "code": null, "retryable": null,
        });
        Self {
            status: "failed",
            failure: Some(failure),
            turn: Value::Null,
            item: Value::Null,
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

/// Ends the turn of an attempt that another one took the place of.
pub fn superseded(
    connection: &Connection,
    run: &str,
    attempt: &Value,
    end: &End,
    at: &str,
) -> Result<Plan, Refusal> {
    let run = state::find(connection, "runs", &run.into())?;
    let attempt = state::find(connection, "run_attempts", attempt)?;
    let (Some(run), Some(attempt)) = (run, attempt) else {
        return Ok(Plan::default());
    };
    if attempt["status"] != "superseded" {
        return Ok(Plan::default());
    }
    let run = with(
        &run,
        json!({ "activeAttemptId": attempt["id"], "rootNodeId": attempt["rootNodeId"] }),
    );
    let driver = driver_of(connection, &run)?;
    let (facts, _) = open_work(connection, driver, &run, end, at)?;
    Ok(Plan {
        facts,
        ..Plan::default()
    })
}

/// Ends what the attempt of a run left open, and the provider's turn with it.
fn open_work(
    connection: &Connection,
    driver: &str,
    run: &Value,
    end: &End,
    at: &str,
) -> Result<(Vec<Fact>, Option<Value>), Refusal> {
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
        let about = about_node(driver, run, &node["id"]);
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
        let is_closed = node["kind"] == "root_turn" || node["status"] == "waiting";
        if is_closed || node["kind"] == "todo_list" {
            continue;
        }
        let about = about_node(driver, run, &node["id"]);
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
        let about = about_node(driver, run, &item["nodeId"]);
        if let Some(message) = state::find(connection, "messages", &item["messageId"])? {
            let fields = json!({ "streaming": false, "updatedAt": at });
            push("message.updated", about.clone(), with(&message, fields));
        }
        push("turn-item.updated", about, closed(item, "interrupted", at));
    }
    let turns = "AND status IN ('pending', 'running') ORDER BY ordinal";
    let turns = state::of_thread(connection, "provider_turns", thread, turns)?;
    let turn = turns
        .into_iter()
        .find(|turn| turn["runAttemptId"] == run["activeAttemptId"]);
    if let Some(turn) = &turn {
        let fields = json!({
            "status": end.status,
            "completedAt": at,
            "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "unavailable",
            },
        });
        let about = about_node(driver, run, root);
        // How full the conversation is was told as it happened.
        let turn = without(with(&with(turn, fields), end.turn.clone()), "tokenUsage");
        push("provider-turn.updated", about, turn);
    }
    Ok((facts, turn))
}

/// Ends a run that is at work, from what its rows say is open.
pub fn plan(connection: &Connection, run: &Value, end: &End, at: &str) -> Result<Plan, Refusal> {
    let driver = driver_of(connection, run)?;
    let (mut facts, turn) = open_work(connection, driver, run, end, at)?;
    let (thread, root) = (thread::text(&run["threadId"]), &run["rootNodeId"]);
    let mut push = |kind, about, payload| facts.push(fact(kind, thread, about, payload, at));
    let provider_thread = state::get(connection, "provider_threads", &run["providerThreadId"])?;
    let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
    if turn.is_some() {
        let mut fields = json!({ "updatedAt": at });
        if driver != DRIVER && end.status != "completed" {
            fields["status"] = "idle".into();
        }
        push(
            "provider-thread.updated",
            about_node(driver, run, root),
            with(&provider_thread, fields),
        );
    }
    let turn_id = match &turn {
        Some(turn) => Some(turn["id"].clone()),
        // Its agent could not begin, so the turn that failed is one in name only.
        None if driver != DRIVER => {
            let attempt = thread::text(&run["activeAttemptId"]);
            Some(ids::provider_turn(driver, &format!("failed:{attempt}")).into())
        }
        None => None,
    };
    let failure = end
        .failure
        .as_ref()
        .zip(turn_id.as_ref())
        .map(|(failure, turn)| {
            let native = format!("terminal-failure:{}", thread::text(turn));
            let item = with(
                &signal(run, "", at, json!({})),
                json!({
                    "id": ids::of_item("turn-item", driver, &native),
                    "providerTurnId": turn,
                    "status": "failed",
                    "title": "Provider error",
                    "type": "error",
                    "failure": failure,
                }),
            );
            with(&item, end.item.clone())
        });
    // The agent's own last word, or what is said once the attempt ended.
    let (first, last) = match driver == DRIVER || turn.is_none() {
        true => (None, failure),
        false => (failure, None),
    };
    if let Some(item) = first {
        let about = about_node(driver, run, &run["rootNodeId"]);
        push("turn-item.updated", about, item);
    }
    let ended = json!({ "status": end.status, "completedAt": at });
    push(
        "run-attempt.updated",
        about_run(run),
        with(&attempt, ended.clone()),
    );
    if end.status == "interrupted" {
        let asked = ids::signal_item(thread::text(&run["id"]), "interrupt-request");
        let asked = state::find(connection, "turn_items", &asked.into())?;
        let why = asked.as_ref().and_then(|item| item["message"].as_str());
        let result = interrupt_result(run, why.unwrap_or(STOPPED_BY_USER), at);
        push("turn-item.updated", about_run(run), result);
    }
    if let Some(item) = last {
        push("turn-item.updated", about_run(run), item);
    }
    push("run.updated", about_run(run), with(run, ended.clone()));
    let node = state::get(connection, "nodes", root)?;
    push("node.updated", about_run(run), with(&node, ended));
    let mut idle = with(
        &provider_thread,
        json!({ "status": "idle", "updatedAt": at }),
    );
    if driver == DRIVER && turn.as_ref().is_some_and(|turn| turn["ordinal"] == 1) {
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
    let mut failure = End::failed("provider_error", message).failure;
    let missing = &ledger::DATA.missing_folder;
    if let Some(failure) = failure.as_mut()
        && message.starts_with(&missing.message)
    {
        failure["code"] = missing.code.as_str().into();
    }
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
