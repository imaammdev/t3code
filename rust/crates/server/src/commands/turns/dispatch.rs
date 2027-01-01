//! Sending a message: it starts a turn, or waits behind the one at work.

use super::super::threads::stored;
use super::state::{self, is_at_work};
use super::steer::{self, Way, Words};
use super::*;
use crate::providers::{agent::launch_of, claude};

/// What a message may come with that leads to work this server cannot do.
const UNPORTED: [(&str, &str); 17] = [
    ("notification", "notifying a thread of another"),
    ("guestMessageId", "messages from guests"),
    ("scheduledTaskId", "messages from schedules"),
    ("senderThreadId", "messages from other threads"),
    ("linkedSender", "messages from linked threads"),
    ("idleCompaction", "shortening a conversation"),
    ("freshContext", "starting over in a thread"),
    ("outputSchema", "asking for structured output"),
    ("context", "messages with attached context"),
    ("sourcePlanRef", "carrying out a plan of another thread"),
    ("restartContinuationOfRunId", "continuing after a restart"),
    (
        "usageLimitContinuationOfRunId",
        "continuing after a usage limit",
    ),
    ("manualContinuationOfRunId", "continuing a run"),
    ("steerFollowUpOfRunId", "following up on a steered message"),
    (
        "steerFollowUpAfterRunOrdinal",
        "following up on a steered message",
    ),
    (
        "usageLimitRecoveryRequestId",
        "continuing after a usage limit",
    ),
    ("delegatedCompletion", "reporting a delegated task"),
];

/// How far apart queued runs are placed, so that others fit between.
const QUEUE_STEP: i64 = 2_000_000;

static NUMBERED: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r" thread [0-9]+$").expect("a valid pattern"));

/// Whether someone named the thread before anything was said in it.
fn is_named(thread: &Value, seed: &str) -> bool {
    let title = js_trim(thread::text(&thread["title"]));
    thread["titleRenamed"] == true
        || (thread["forkedFrom"].is_null()
            && thread["lineage"]["sideChat"] != true
            && !title.is_empty()
            && title != "New thread"
            && !NUMBERED.is_match(title)
            && title != js_trim(seed))
}

/// Whether two choices of a model are the same, whatever the order of their
/// options.
pub fn is_same_model(one: &Value, other: &Value) -> bool {
    let options = |choice: &Value| {
        let options = choice["options"].as_array().into_iter().flatten();
        let mut options: Vec<(String, String)> = options
            .map(|option| (option["id"].to_string(), option["value"].to_string()))
            .collect();
        options.sort();
        options
    };
    one["instanceId"] == other["instanceId"]
        && one["model"] == other["model"]
        && options(one) == options(other)
}

/// The change of model a message shows, against the last one shown before it.
pub(super) fn model_switch(
    connection: &Connection,
    thread: &str,
    runs: &[Value],
    model: &Value,
) -> Result<Option<Value>, Refusal> {
    let shown = "AND type = 'user_message'
        AND json_extract(payload_json, '$.messageId') NOT LIKE 'async-answer:%'
        AND NOT (status = 'pending'
            AND json_extract(payload_json, '$.inputIntent') = 'queued_turn')";
    let shown: Vec<Value> = state::of_thread(connection, "turn_items", thread, shown)?
        .iter()
        .map(|item| item["messageId"].clone())
        .collect();
    let candidates = runs.iter().filter(|run| {
        !matches!(thread::text(&run["status"]), "queued" | "rolled_back")
            && shown.contains(&run["userMessageId"])
    });
    let before = candidates.max_by_key(|run| super::control::last_run_key(run));
    let from = before.map(|run| &run["modelSelection"]);
    Ok(from
        .filter(|from| !is_same_model(from, model))
        .map(|from| json!({ "from": from, "to": model })))
}

/// The item that shows a message at the head of its turn.
pub(super) fn shown_message(
    run: &Value,
    message: &Value,
    intent: &str,
    switch: Option<Value>,
    at: &str,
) -> Value {
    let mut item = json!({
        "id": ids::message_item(thread::text(&message["id"])),
        "threadId": run["threadId"],
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": null,
        "startedAt": at,
        "completedAt": at,
        "updatedAt": at,
        "createdBy": message["createdBy"],
        "creationSource": message["creationSource"],
        "type": "user_message",
        "messageId": message["id"],
        "inputIntent": intent,
        "text": message["text"],
        "attachments": message["attachments"],
    });
    if let Some(switch) = switch {
        item["modelSwitch"] = switch;
    }
    item
}

/// The provider's side of the conversation as the run that is about to start
/// finds it.
fn next_provider_thread(
    connection: &Connection,
    thread: &Value,
    attempt: &str,
    (driver, ordinal): (&str, i64),
    at: &str,
) -> Result<Value, Refusal> {
    let known = state::find(
        connection,
        "provider_threads",
        &thread["activeProviderThreadId"],
    )?;
    let instance = &thread["providerInstanceId"];
    let id = thread::text(&thread["id"]);
    let Some(mut known) = known else {
        return Ok(json!({
            "id": ids::pending_provider_thread(driver, attempt),
            "driver": driver,
            "providerInstanceId": instance,
            "providerSessionId": ids::provider_session(thread::text(instance), id),
            "appThreadId": id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": ordinal,
            "lastRunOrdinal": ordinal,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": at,
            "updatedAt": at,
        }));
    };
    if known["providerInstanceId"] != *instance {
        return Err(Refusal::unported(
            "handing a conversation over to another provider",
        ));
    }
    for (name, default) in [
        ("pendingBackgroundTasks", json!([])),
        ("contextUsage", Value::Null),
        ("nativeMetadata", Value::Null),
        ("goal", Value::Null),
    ] {
        if known.get(name).is_none() {
            known[name] = default;
        }
    }
    if known["providerSessionId"].is_null() {
        known["providerSessionId"] = ids::provider_session(thread::text(instance), id).into();
    }
    if known["firstRunOrdinal"].is_null() {
        known["firstRunOrdinal"] = ordinal.into();
    }
    known["lastRunOrdinal"] = ordinal.into();
    known["updatedAt"] = at.into();
    Ok(known)
}

/// The folder a thread's agent works in.
pub(super) fn folder(connection: &Connection, thread: &Value) -> Result<Value, Refusal> {
    if !thread["worktreePath"].is_null() {
        return Ok(thread["worktreePath"].clone());
    }
    let sql = "SELECT workspace_root FROM projection_projects WHERE project_id = ?1";
    let root: String = connection
        .prepare_cached(sql)?
        .query_row([thread::text(&thread["projectId"])], |row| row.get(0))?;
    Ok(root.into())
}

/// What the folder of a run is remembered by.
pub(super) fn scope_of(run: &Value, folder: &Value, at: &str) -> Value {
    json!({
        "id": ids::scope(thread::text(&run["threadId"])),
        "threadId": run["threadId"],
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "parentScopeId": null,
        "providerThreadId": run["providerThreadId"],
        "kind": "root_run",
        "ordinalWithinParent": 0,
        "advancesAppRunCount": true,
        "cwd": folder,
        "createdAt": at,
    })
}

/// A run with what comes with it, before anything of it happened. One whose
/// folder is not known yet has no scope.
fn created(run: &Value, folder: Option<&Value>, message: &Value, at: &str) -> Vec<Fact> {
    let id = thread::text(&run["threadId"]);
    let node = &run["rootNodeId"];
    let scope = folder.map(|folder| scope_of(run, folder, at));
    let (about, provider) = (about_run(run), &run["providerThreadId"]);
    let attempt = json!({
        "id": run["activeAttemptId"],
        "runId": run["id"],
        "attemptOrdinal": 1,
        "rootNodeId": node,
        "providerInstanceId": run["providerInstanceId"],
        "providerThreadId": provider,
        "providerTurnId": null,
        "reason": "initial",
        "status": "pending",
        "startedAt": null,
        "completedAt": null,
    });
    let root = json!({
        "id": node,
        "threadId": id,
        "runId": run["id"],
        "parentNodeId": null,
        "rootNodeId": node,
        "kind": "root_turn",
        "status": "pending",
        "countsForRun": true,
        "providerThreadId": provider,
        "providerTurnId": null,
        "nativeItemRef": null,
        "runtimeRequestId": null,
        "checkpointScopeId": scope.as_ref().map(|scope| &scope["id"]),
        "startedAt": null,
        "completedAt": null,
    });
    [
        ("run.created", run.clone()),
        ("run-attempt.created", attempt),
        ("node.updated", root),
    ]
    .into_iter()
    .chain(scope.map(|scope| ("checkpoint-scope.created", scope)))
    .chain([("message.updated", message.clone())])
    .map(|(kind, payload)| fact(kind, id, about.clone(), payload, at))
    .collect()
}

pub(super) fn start_effect(command: &str, run: &Value, id: Option<String>) -> Effect {
    let run_id = thread::text(&run["id"]);
    let id = id.unwrap_or_else(|| format!("effect:{command}:provider-turn.start:{run_id}"));
    effect(
        command,
        thread::text(&run["threadId"]),
        Some(id),
        json!({ "type": "provider-turn.start", "runId": run_id }),
    )
}

/// Refuses a provider this server has no agent for.
pub(in crate::commands) fn refuse_unrunnable(
    settings: &Settings,
    model: &Value,
) -> Result<(), Refusal> {
    driver_for(settings, model).map(|_| ())
}

/// The driver of the agent that a choice of model is for.
fn driver_for(settings: &Settings, model: &Value) -> Result<&'static str, Refusal> {
    let instance = thread::text(&model["instanceId"]);
    if launch_of(settings, instance).is_some() {
        return Ok(DRIVER);
    }
    match claude::setup_of(settings, instance) {
        Some(_) => Ok(claude::DRIVER),
        None => Err(Refusal::unported(format!(
            "running turns with the provider {instance}"
        ))),
    }
}

/// Refuses what a message may ask for and this server cannot do.
pub(in crate::commands) fn refuse_unported(payload: &Value) -> Result<(), Refusal> {
    for (field, what) in UNPORTED {
        if payload.get(field).is_some_and(|value| !value.is_null()) {
            return Err(Refusal::unported(what));
        }
    }
    if payload["attachments"]
        .as_array()
        .is_some_and(|files| !files.is_empty())
    {
        return Err(Refusal::unported("messages with attachments"));
    }
    let text = js_trim(thread::text(&payload["text"])).to_lowercase();
    let first = text.split_whitespace().next().unwrap_or_default();
    if matches!(text.as_str(), "/compact" | "/logout") || first == "/goal" {
        return Err(Refusal::unported(format!("the command {first}")));
    }
    if text.contains("t3-citation:") || text.contains("t3://citation") {
        return Err(Refusal::unported("messages that quote a selection"));
    }
    Ok(())
}

/// The thread's queued runs, the next one first.
pub fn queued(runs: &[Value]) -> Vec<&Value> {
    let mut queued: Vec<&Value> = runs
        .iter()
        .filter(|run| run["status"] == "queued")
        .collect();
    let place = |run: &Value| run["queuePosition"].as_i64().or(run["ordinal"].as_i64());
    queued.sort_by_key(|run| (place(run), run["ordinal"].as_i64()));
    queued
}

/// Lets runs go on that a stop holds back.
pub fn released(run: &Value, held: bool, at: &str) -> Fact {
    let about = json!({
        "runId": run["id"],
        "providerInstanceId": run["providerInstanceId"],
    });
    let run = with(run, json!({ "queueHeld": held }));
    fact(
        "run.updated",
        thread::text(&run["threadId"]),
        about,
        run.clone(),
        at,
    )
}

/// `message.dispatch`. `held` is whether the thread's folder is being prepared.
pub(in crate::commands) fn decide(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
    held: bool,
) -> Result<Plan, Refusal> {
    let thread = stored(connection, call.thread)?;
    send(connection, call, payload, thread, now, settings, held)
}

/// What sending a message does to a thread, which may be new with it.
pub(in crate::commands) fn send(
    connection: &Connection,
    call: Call,
    payload: &Value,
    mut thread: Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
    held: bool,
) -> Result<Plan, Refusal> {
    let mut plan = Plan::default();
    let at = to_iso(now);
    let length = thread::text(&payload["text"]).encode_utf16().count();
    let most = ledger::DATA.max_input_length;
    if length > most {
        let (most, length) = (grouped(most), grouped(length));
        return Err(call.refused(format!(
            "Message exceeds {most} characters after expanding quotes (it has {length}). Shorten it and try again."
        )));
    }
    if !thread["deletedAt"].is_null() {
        return Err(call.refused_thread("is deleted."));
    }
    if !thread["archivedAt"].is_null() {
        return Err(call.refused_thread("is archived."));
    }
    refuse_unported(payload)?;
    if !thread["forkedFrom"].is_null() || thread["lineage"]["sideChat"] == true {
        return Err(Refusal::unported("going on in a fork or a side chat"));
    }
    let mut change = |thread: &Value, kind| plan.facts.push(of_thread(kind, thread, &at));
    if thread["lastVisitedAt"].is_null() {
        // Just before, so that what follows counts as unread.
        thread["lastVisitedAt"] = to_iso(now - 1).into();
        thread["updatedAt"] = at.as_str().into();
        change(&thread, "thread.metadata-updated");
    }
    if !thread["settledOverride"].is_null() {
        let was = match thread["settledOverride"] == "active" {
            true => thread["unsettledAt"].clone(),
            false => at.as_str().into(),
        };
        let fields = json!({
            "settledOverride": null, "settledAt": null, "unsettledAt": was, "updatedAt": at,
        });
        thread = with(&thread, fields);
        change(&thread, "thread.unsettled");
    }
    if !thread["snoozedUntil"].is_null() {
        let fields = json!({ "snoozedUntil": null, "snoozedAt": null, "updatedAt": at });
        thread = with(&thread, fields);
        change(&thread, "thread.unsnoozed");
    }
    if let Some(seed) = payload["titleSeed"].as_str() {
        let no_messages = state::of_thread(connection, "messages", call.thread, "LIMIT 1")?;
        if no_messages.is_empty() && !is_named(&thread, seed) {
            let fields = json!({
                "title": seed,
                "titleRegeneration": { "requestId": call.command, "startedAt": at },
                "updatedAt": at,
            });
            thread = with(&thread, fields);
            change(&thread, "thread.metadata-updated");
            plan.effects.push(effect(
                call.command,
                call.thread,
                None,
                json!({
                    "type": "thread-title.generate",
                    "kind": { "type": "initial", "messageId": payload["messageId"] },
                }),
            ));
        }
    }
    let runs = state::runs(connection, call.thread)?;
    let active = runs.iter().rev().find(|run| is_at_work(run));
    let mode = thread::text(&payload["dispatchMode"]["type"]);
    let defers = mode == "defer_start";
    if let Way::Into { run, forced } = steer::way(connection, payload, &runs)? {
        let given = payload.get("modelSelection");
        let model = given.filter(|model| !model.is_null());
        let words = Words {
            message: &payload["messageId"],
            text: thread::text(&payload["text"]),
            source: &payload["creationSource"],
            intent: "steer",
            model: model.unwrap_or(&thread["modelSelection"]),
        };
        let at_work = (&thread, &*runs);
        steer::into_run(
            connection, call, &mut plan, at_work, &run, &words, forced, &at,
        )?;
        refuse_unrunnable(&settings(), words.model)?;
        return Ok(plan);
    }
    let missing = match active.is_some() || defers || mode == "restart_active" {
        true => None,
        false => super::prepare::missing(&thread, &runs),
    };
    if held && active.is_none() && missing.is_none() && !defers {
        return Err(call.refused_thread(
            "is still preparing its worktree. Send the message once its worktree is set up.",
        ));
    }
    let ordinal = runs
        .last()
        .and_then(|run| run["ordinal"].as_i64())
        .unwrap_or(0)
        + 1;
    let run_id = ids::run(call.thread, ordinal);
    let (attempt, node) = (ids::attempt(&run_id, 1), ids::root_node(&run_id));
    let message = json!({
        // Whoever a client says it is, it speaks for its user.
        "createdBy": "user",
        "creationSource": payload["creationSource"].as_str().unwrap_or("web"),
        "id": payload["messageId"],
        "threadId": call.thread,
        "runId": run_id,
        "nodeId": node,
        "role": "user",
        "text": payload["text"],
        "attachments": [],
        "streaming": false,
        "createdAt": at,
        "updatedAt": at,
    });
    let run = |model: &Value, provider_thread: &Value| {
        json!({
            "id": run_id,
            "threadId": call.thread,
            "ordinal": ordinal,
            "providerInstanceId": model["instanceId"],
            "modelSelection": model,
            "providerThreadId": provider_thread,
            "userMessageId": payload["messageId"],
            "rootNodeId": node,
            "activeAttemptId": attempt,
            "status": if defers { "preparing" } else { "starting" },
            "queuePosition": null,
            "requestedAt": at,
            "startedAt": null,
            "completedAt": null,
            "checkpointId": null,
            "contextHandoffId": null,
        })
    };
    let waiting = queued(&runs);
    let from_client = matches!(thread::text(&payload["creationSource"]), "web" | "mobile");
    let frees = from_client && !super::prepare::is_pending(&thread, &runs);
    if frees {
        // Someone who sends on wants what was stopped to go on too.
        let held = waiting.iter().filter(|run| run["queueHeld"] == true);
        plan.facts.extend(held.map(|run| released(run, false, &at)));
    }
    let given = payload
        .get("modelSelection")
        .filter(|model| !model.is_null());
    if let Some(before) = active.or(missing) {
        let mut follows = None;
        for run in waiting.iter().rev() {
            let message = state::get(connection, "messages", &run["userMessageId"])?;
            if message["followsThreadSelection"] != true {
                follows = Some(&run["modelSelection"]);
                break;
            }
        }
        let model = given
            .or(follows)
            .unwrap_or(&thread["modelSelection"])
            .clone();
        let driver = driver_for(&settings(), &model)?;
        if model["instanceId"] != thread["providerInstanceId"] {
            return Err(Refusal::unported(
                "handing a conversation over to another provider",
            ));
        }
        let mut provider_thread = thread["activeProviderThreadId"].clone();
        if provider_thread.is_null() {
            let id = ids::queued_provider_thread(driver, &run_id);
            provider_thread = id.as_str().into();
            let place = json!({
                "id": id,
                "driver": driver,
                "providerInstanceId": model["instanceId"],
                "providerSessionId": null,
                "appThreadId": call.thread,
                "ownerNodeId": null,
                "nativeThreadRef": null,
                "nativeConversationHeadRef": null,
                "status": "not_loaded",
                "firstRunOrdinal": null,
                "lastRunOrdinal": null,
                "handoffIds": [],
                "forkedFrom": null,
                "createdAt": at,
                "updatedAt": at,
            });
            let about = json!({ "driver": driver, "providerInstanceId": model["instanceId"] });
            plan.facts.push(fact(
                "provider-thread.updated",
                call.thread,
                about,
                place,
                &at,
            ));
        }
        let mut run = run(&model, &provider_thread);
        run["status"] = "queued".into();
        run["queuePosition"] = (ordinal * QUEUE_STEP).into();
        let inherits = || !frees && waiting.iter().any(|run| run["queueHeld"] == true);
        if missing.is_some() || inherits() {
            run["queueHeld"] = true.into();
        }
        if payload["explicitQueue"] == true {
            run["explicitQueue"] = true.into();
        }
        let mut message = message;
        if given.is_none() {
            message["followsThreadSelection"] = true.into();
        }
        let folder = match missing.is_some() || before["status"] == "preparing" {
            true => None,
            false => Some(folder(connection, &thread)?),
        };
        plan.facts
            .extend(created(&run, folder.as_ref(), &message, &at));
        return Ok(plan);
    }
    let model = given.unwrap_or(&thread["modelSelection"]).clone();
    let driver = driver_for(&settings(), &model)?;
    if !is_same_model(&model, &thread["modelSelection"]) {
        let fields = json!({
            "providerInstanceId": model["instanceId"],
            "modelSelection": model,
            "updatedAt": at,
        });
        thread = with(&thread, fields);
        plan.facts
            .push(of_thread("thread.model-selection-updated", &thread, &at));
    }
    let provider_thread =
        next_provider_thread(connection, &thread, &attempt, (driver, ordinal), &at)?;
    let about = json!({ "driver": driver, "providerInstanceId": model["instanceId"] });
    let mut run = run(&model, &provider_thread["id"]);
    let strategy = &payload["dispatchMode"]["workspaceStrategy"];
    if defers && !strategy.is_null() {
        run["workspacePreparation"] = strategy.clone();
    }
    let folder = match defers {
        true => None,
        false => Some(folder(connection, &thread)?),
    };
    plan.facts.push(fact(
        "provider-thread.updated",
        call.thread,
        about,
        provider_thread,
        &at,
    ));
    plan.facts
        .extend(created(&run, folder.as_ref(), &message, &at));
    let switch = model_switch(connection, call.thread, &runs, &model)?;
    plan.facts.push(fact(
        "turn-item.updated",
        call.thread,
        about_run(&run),
        shown_message(&run, &message, "turn_start", switch, &at),
        &at,
    ));
    if defers {
        let preparation = super::prepare::item(driver, &run, &at);
        let about = about_run(&run);
        plan.facts.push(fact(
            "turn-item.updated",
            call.thread,
            about,
            preparation,
            &at,
        ));
    } else {
        plan.effects.push(start_effect(call.command, &run, None));
    }
    Ok(plan)
}

/// A number as the original writes it in a sentence.
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Whether a run failed for its provider rather than for what it was asked.
fn is_provider_failure(connection: &Connection, run: &Value) -> Result<bool, Refusal> {
    let thread = thread::text(&run["threadId"]);
    let errors = "AND type = 'error' AND status = 'failed' ORDER BY ordinal";
    let errors = state::of_thread(connection, "turn_items", thread, errors)?;
    let of_run = |item: &&Value| item["runId"] == run["id"] && item["nodeId"] == run["rootNodeId"];
    let class = errors
        .iter()
        .rfind(of_run)
        .map(|item| &item["failure"]["class"]);
    Ok(class.is_some_and(|class| !class.is_null() && class != "validation_error"))
}

/// Gives a run that waited the folder its thread has by now.
fn settled_in(
    connection: &Connection,
    thread: &Value,
    run: &Value,
    at: &str,
) -> Result<Vec<Fact>, Refusal> {
    let node = state::get(connection, "nodes", &run["rootNodeId"])?;
    let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
    let known = state::find(connection, "checkpoint_scopes", &node["checkpointScopeId"])?;
    let folder = folder(connection, thread)?;
    let provider = &run["providerThreadId"];
    let is_settled = known.as_ref().is_some_and(|scope| scope["cwd"] == folder)
        && attempt["providerThreadId"] == *provider
        && attempt["providerInstanceId"] == run["providerInstanceId"];
    if is_settled {
        return Ok(Vec::new());
    }
    let scope = known
        .filter(|scope| scope["cwd"] == folder)
        .unwrap_or_else(|| scope_of(run, &folder, at));
    let node = with(
        &node,
        json!({ "providerThreadId": provider, "checkpointScopeId": scope["id"] }),
    );
    let attempt = with(
        &attempt,
        json!({
            "providerInstanceId": run["providerInstanceId"],
            "providerThreadId": provider,
        }),
    );
    let scope = with(&scope, json!({ "providerThreadId": provider }));
    let id = thread::text(&run["threadId"]);
    Ok([
        ("checkpoint-scope.created", scope),
        ("node.updated", node),
        ("run-attempt.updated", attempt),
    ]
    .into_iter()
    .map(|(kind, payload)| fact(kind, id, about_run(run), payload, at))
    .collect())
}

/// Starts the run that waited longest, when nothing of its thread is at work.
pub fn start_next(
    connection: &Connection,
    id: &str,
    at: &str,
    by_user: bool,
) -> Result<Plan, Refusal> {
    let mut plan = Plan::default();
    let Ok(mut thread) = thread::stored_thread(connection, id) else {
        return Ok(plan);
    };
    let runs = state::runs(connection, id)?;
    let is_closed = !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null();
    if is_closed || runs.iter().any(is_at_work) {
        return Ok(plan);
    }
    let waiting = queued(&runs);
    let Some(next) = waiting.iter().find(|run| run["queueHeld"] != true) else {
        return Ok(plan);
    };
    if !by_user && super::prepare::missing(&thread, &runs).is_some() {
        // It would start in the project's own folder.
        plan.facts = waiting.iter().map(|run| released(run, true, at)).collect();
        return Ok(plan);
    }
    let executed = |run: &&Value| {
        !matches!(
            thread::text(&run["status"]),
            "queued" | "rolled_back" | "cancelled"
        )
    };
    if !by_user
        && let Some(last) = runs.iter().rfind(executed)
        && last["status"] == "failed"
        && last["providerInstanceId"] == next["providerInstanceId"]
        && is_provider_failure(connection, last)?
    {
        // What failed this turn would fail the next ones.
        let held = waiting.iter().filter(|run| run["queueHeld"] != true);
        plan.facts = held.map(|run| released(run, true, at)).collect();
        return Ok(plan);
    }
    let message = state::get(connection, "messages", &next["userMessageId"])?;
    let model = match message["followsThreadSelection"] == true {
        true => thread["modelSelection"].clone(),
        false => next["modelSelection"].clone(),
    };
    if !is_same_model(&model, &thread["modelSelection"]) {
        let fields = json!({
            "providerInstanceId": model["instanceId"],
            "modelSelection": model,
            "updatedAt": at,
        });
        thread = with(&thread, fields);
        plan.facts
            .push(of_thread("thread.model-selection-updated", &thread, at));
    }
    // It comes after the runs that started while it waited.
    let said = state::of_thread(connection, "turn_items", id, "AND type = 'user_message'")?;
    let has_started = |run: &Value| said.iter().any(|item| item["runId"] == run["id"]);
    let mut ordinal = next["ordinal"].as_i64().unwrap_or_default();
    let last = runs.iter().filter_map(|run| run["ordinal"].as_i64()).max();
    if runs.iter().any(|run| {
        run["status"] != "queued" && run["ordinal"].as_i64() > Some(ordinal) && has_started(run)
    }) {
        ordinal = last.unwrap_or(ordinal) + 1;
    }
    let attempt = thread::text(&next["activeAttemptId"]);
    let driver = driver_of(connection, next)?;
    let mut provider_thread =
        next_provider_thread(connection, &thread, attempt, (driver, ordinal), at)?;
    if provider_thread["status"] != "error" {
        provider_thread["status"] = "not_loaded".into();
    }
    let run = with(
        next,
        json!({
            "ordinal": ordinal,
            "providerInstanceId": model["instanceId"],
            "modelSelection": model,
            "providerThreadId": provider_thread["id"],
            "status": "starting",
            "queuePosition": null,
            "startedAt": null,
        }),
    );
    let switch = model_switch(connection, id, &runs, &model)?;
    plan.facts
        .extend(settled_in(connection, &thread, &run, at)?);
    plan.facts.push(fact(
        "provider-thread.updated",
        id,
        json!({ "providerInstanceId": model["instanceId"] }),
        provider_thread,
        at,
    ));
    let shown = shown_message(&run, &message, "queued_turn", switch, at);
    plan.facts
        .push(fact("turn-item.updated", id, about_run(&run), shown, at));
    plan.facts
        .push(fact("run.updated", id, about_run(&run), run.clone(), at));
    let run_id = thread::text(&run["id"]);
    let command = format!("command:system:start-queued:{run_id}");
    let unique = commit::event_id();
    let id = format!(
        "effect:{command}:provider-turn.start:{run_id}:{}",
        thread::text(&unique)
    );
    plan.effects.push(start_effect(&command, &run, Some(id)));
    Ok(plan)
}
