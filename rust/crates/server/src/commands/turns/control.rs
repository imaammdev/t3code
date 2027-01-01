//! Stopping a thread, answering what its agent asks, and its queue.

use super::super::threads::stored;
use super::dispatch::{queued, released};
use super::state;
use super::*;

fn reason(payload: &Value) -> &str {
    payload["reason"].as_str().unwrap_or(STOPPED_BY_USER)
}

fn interrupt_request(run: &Value, turn: Value, payload: &Value, at: &str) -> Fact {
    let item = signal(
        run,
        "interrupt-request",
        at,
        json!({
            "providerTurnId": turn,
            "status": "completed",
            "title": "Interrupt requested",
            "type": "run_interrupt_request",
            "message": reason(payload),
        }),
    );
    let thread = thread::text(&run["threadId"]);
    fact("turn-item.updated", thread, about_run(run), item, at)
}

/// Keeps the messages that wait from starting on their own.
fn hold(plan: &mut Plan, runs: &[Value], at: &str) {
    let waiting = runs
        .iter()
        .filter(|run| run["status"] == "queued" && run["queueHeld"] != true);
    plan.facts
        .extend(waiting.map(|run| released(run, true, at)));
}

fn refuse_others(payload: &Value) -> Result<(), Refusal> {
    match payload.get("stoppedBy").is_some_and(|by| !by.is_null()) {
        true => Err(Refusal::unported("stopping a thread for someone else")),
        false => Ok(()),
    }
}

fn interrupt(
    connection: &Connection,
    call: Call,
    payload: &Value,
    run: &Value,
    holds: bool,
    at: &str,
) -> Result<Plan, Refusal> {
    let mut plan = Plan::default();
    let id = thread::text(&run["id"]);
    let no = || call.refused(format!("Run {id} is not interruptible."));
    let root = state::find(connection, "nodes", &run["rootNodeId"])?.ok_or_else(no)?;
    let provider_thread =
        state::find(connection, "provider_threads", &run["providerThreadId"])?.ok_or_else(no)?;
    if !can_run(&provider_thread["driver"]) {
        return Err(Refusal::unported("interrupting this provider"));
    }
    let turns = "AND status IN ('pending', 'running') ORDER BY ordinal";
    let turns = state::of_thread(connection, "provider_turns", call.thread, turns)?;
    let turn = (turns.iter().rev()).find(|turn| turn["runAttemptId"] == run["activeAttemptId"]);
    let runs = state::runs(connection, call.thread)?;
    if let Some(turn) = turn {
        plan.facts
            .push(interrupt_request(run, turn["id"].clone(), payload, at));
        if holds {
            hold(&mut plan, &runs, at);
        }
        let mut request = json!({
            "type": "provider-turn.interrupt",
            "providerSessionId": provider_thread["providerSessionId"],
            "providerThreadId": provider_thread["id"],
            "providerTurnId": turn["id"],
        });
        if !holds {
            request["keepDelegatedTasks"] = true.into();
        }
        let id = format!(
            "effect:{}:provider-turn.interrupt:{}",
            call.command,
            thread::text(&turn["id"])
        );
        plan.effects
            .push(effect(call.command, call.thread, Some(id), request));
        return Ok(plan);
    }
    if !matches!(
        thread::text(&run["status"]),
        "preparing" | "starting" | "running"
    ) {
        return Err(no());
    }
    let attempt = state::find(connection, "run_attempts", &run["activeAttemptId"])?
        .ok_or_else(|| call.refused(format!("Run {id} has no active attempt to interrupt.")))?;
    let ended = json!({ "status": "interrupted", "completedAt": at });
    plan.facts
        .push(interrupt_request(run, Value::Null, payload, at));
    let result = interrupt_result(run, "Run interrupted before provider start", at);
    let preparation = match run["status"] == "preparing" {
        true => super::prepare::of_run(connection, call.thread, &run["id"])?,
        false => None,
    };
    let preparation = preparation.map(|item| {
        let fields = json!({
            "status": "interrupted",
            "title": "Workspace preparation interrupted",
            "output": payload["reason"].as_str().unwrap_or("Interrupted before provider start"),
            "completedAt": at,
            "updatedAt": at,
        });
        ("turn-item.updated", with(&item, fields))
    });
    let facts = [("turn-item.updated", result)]
        .into_iter()
        .chain(preparation)
        .chain([
            ("run-attempt.updated", with(&attempt, ended.clone())),
            ("node.updated", with(&root, ended.clone())),
            ("run.updated", with(run, ended)),
        ]);
    for (kind, payload) in facts {
        plan.facts
            .push(fact(kind, call.thread, about_run(run), payload, at));
    }
    if holds {
        hold(&mut plan, &runs, at);
    }
    if !root["checkpointScopeId"].is_null() {
        plan.effects.push(capture(run, &root["checkpointScopeId"]));
    }
    plan.cancel = Some(commit::Cancel {
        threads: vec![call.thread.to_owned()],
        kinds: &["provider-turn.start", "provider-turn.restart"],
        reason: format!("Run {id} was interrupted before its provider turn started."),
    });
    Ok(plan)
}

/// `run.interrupt`.
pub(in crate::commands) fn decide_interrupt(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    refuse_others(payload)?;
    stored(connection, call.thread)?;
    let run_id = thread::text(&payload["runId"]);
    let run = state::find(connection, "runs", &payload["runId"])?
        .filter(|run| run["threadId"] == call.thread)
        .ok_or_else(|| call.refused(format!("Run {run_id} is not interruptible.")))?;
    let holds = payload["holdQueue"] == true;
    let mut plan = interrupt(connection, call, payload, &run, holds, &to_iso(now))?;
    if holds {
        let mut request = json!({ "type": "delegated-tasks.stop" });
        if let Some(reason) = payload["reason"].as_str() {
            request["reason"] = reason.into();
        }
        plan.effects
            .push(effect(call.command, call.thread, None, request));
    }
    Ok(plan)
}

/// The run that ended last, or that is still at work.
pub(super) fn latest_executed(runs: &[Value]) -> Option<&Value> {
    let ran = |run: &&Value| {
        run["status"] != "queued" && !(run["status"] == "cancelled" && run["startedAt"].is_null())
    };
    runs.iter().filter(ran).max_by_key(|run| last_run_key(run))
}

/// Orders runs by when they ran. One that has not ended is the latest.
pub(super) fn last_run_key(run: &Value) -> (bool, Option<&str>, Option<i64>) {
    let ended = run["completedAt"].as_str();
    (ended.is_none(), ended, run["ordinal"].as_i64())
}

/// `thread.stop`.
pub(in crate::commands) fn decide_stop(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    refuse_others(payload)?;
    let (at, thread) = (to_iso(now), stored(connection, call.thread)?);
    let mut plan = Plan::default();
    if !thread["deletedAt"].is_null() {
        return Ok(plan);
    }
    if super::super::threads::has_cohort(connection, call.thread)? {
        return Err(Refusal::unported(
            "stopping the tasks this thread delegated",
        ));
    }
    let runs = state::runs(connection, call.thread)?;
    let target = runs.iter().rev().find(|run| {
        matches!(
            thread::text(&run["status"]),
            "preparing" | "starting" | "running"
        )
    });
    if let Some(run) = target {
        return interrupt(connection, call, payload, run, true, &at);
    }
    if let Some(run) = latest_executed(&runs)
        && !state::is_at_work(run)
        && !run["providerThreadId"].is_null()
    {
        let id = ids::signal_item(thread::text(&run["id"]), "interrupt-request");
        if state::find(connection, "turn_items", &id.into())?.is_none() {
            let mut asked = interrupt_request(run, Value::Null, payload, &at);
            // The run is over, so this is no activity of the thread.
            asked.about["cleanup"] = true.into();
            plan.facts.push(asked);
        }
    }
    hold(&mut plan, &runs, &at);
    Ok(plan)
}

/// `queue.resume`. The message that waited longest starts right after.
pub(in crate::commands) fn decide_resume(
    connection: &Connection,
    call: Call,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let (at, thread) = (to_iso(now), stored(connection, call.thread)?);
    if !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null() {
        return Err(call.refused_thread("is not active."));
    }
    let runs = state::runs(connection, call.thread)?;
    if super::prepare::is_pending(&thread, &runs) {
        return Err(
            call.refused("Retry worktree setup or choose a workspace before resuming the queue.")
        );
    }
    let waiting = runs.iter().filter(|run| run["status"] == "queued");
    let mut plan = Plan {
        facts: waiting.map(|run| released(run, false, &at)).collect(),
        ..Plan::default()
    };
    if plan.facts.is_empty() {
        let (id, none) = (call.thread, json!({}));
        plan.facts
            .push(fact("thread.metadata-updated", id, none, thread, &at));
    }
    Ok(plan)
}

/// `queued-run.cancel`.
pub(in crate::commands) fn decide_cancel(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let at = to_iso(now);
    stored(connection, call.thread)?;
    let id = thread::text(&payload["runId"]);
    let runs = state::runs(connection, call.thread)?;
    let run = queued(&runs)
        .into_iter()
        .find(|run| run["id"] == id)
        .ok_or_else(|| call.refused(format!("Run {id} is not queued.")))?;
    let ended = json!({ "status": "cancelled", "completedAt": at });
    let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
    let node = state::get(connection, "nodes", &run["rootNodeId"])?;
    let mut run_after = with(run, ended.clone());
    run_after["queuePosition"] = Value::Null;
    let facts = [
        ("run.updated", run_after),
        ("run-attempt.updated", with(&attempt, ended.clone())),
        ("node.updated", with(&node, ended)),
    ];
    Ok(Plan {
        facts: facts
            .into_iter()
            .map(|(kind, payload)| fact(kind, call.thread, about_run(run), payload, &at))
            .collect(),
        ..Plan::default()
    })
}

/// `thread.user-input.dismiss`. The questions of the agents this server runs
/// hold up their turn, so none can be put aside.
pub(in crate::commands) fn decide_dismiss(
    connection: &Connection,
    call: Call,
    payload: &Value,
) -> Result<Plan, Refusal> {
    stored(connection, call.thread)?;
    let request = state::of_thread(connection, "runtime_requests", call.thread, "")?
        .into_iter()
        .find(|request| request["id"] == payload["requestId"] && request["status"] == "pending")
        .ok_or_else(|| call.refused("This question has already been answered."))?;
    match request["kind"] == "user_input" && request["responseCapability"]["type"] == "message" {
        true => Err(Refusal::unported("putting a question aside")),
        false => Err(call.refused("This question needs an answer. Answer it or stop the turn.")),
    }
}

/// `provider-session.detach`.
pub(in crate::commands) fn decide_detach(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    stored(connection, call.thread)?;
    let id = thread::text(&payload["providerSessionId"]);
    let bound = state::of_thread(connection, "provider_sessions", call.thread, state::BOUND)?;
    let session = bound
        .iter()
        .find(|session| session["id"] == id)
        .ok_or_else(|| {
            let thread = call.thread;
            call.refused(format!(
                "Provider session {id} does not belong to thread {thread}."
            ))
        })?;
    if !can_run(&session["driver"]) {
        return Err(Refusal::unported("ending this provider's session"));
    }
    let mut plan = Plan::default();
    let reason = payload["reason"].as_str();
    push_detached(
        &mut plan,
        call.command,
        call.thread,
        session,
        reason,
        &to_iso(now),
    );
    Ok(plan)
}

/// The answer as the thread shows it, if it is one.
fn shown_answer(question: &Value, answer: &Value) -> Option<String> {
    let options = question["options"].as_array().into_iter().flatten();
    let options: Vec<&Value> = options.collect();
    let label = |entry: &str| {
        let found = options.iter().find(|option| option["value"] == entry);
        let label = found.and_then(|option| option["label"].as_str());
        label.unwrap_or(entry).to_owned()
    };
    let is_text = |text: &str| !text.is_empty() && js_trim(text) == text;
    let text = match answer {
        Value::String(text) => {
            let is_option = options.iter().any(|option| option["value"] == *answer);
            (is_option || is_text(text)).then(|| label(text))?
        }
        Value::Array(entries) if !entries.is_empty() => {
            let entries: Option<Vec<&str>> = entries.iter().map(Value::as_str).collect();
            let entries = entries?;
            if !entries.iter().all(|entry| is_text(entry)) {
                return None;
            }
            let labels: Vec<String> = entries.into_iter().map(label).collect();
            labels.join(", ")
        }
        _ => return None,
    };
    Some(js_trim(&text).to_owned())
}

/// `runtime-request.respond`.
pub(in crate::commands) fn decide_respond(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let at = to_iso(now);
    let id = thread::text(&payload["requestId"]);
    let given = |field: &str| payload.get(field).filter(|value| !value.is_null());
    let thread = stored(connection, call.thread)?;
    let request = state::of_thread(connection, "runtime_requests", call.thread, "")?
        .into_iter()
        .find(|request| request["id"] == id)
        .ok_or_else(|| call.refused(format!("Runtime request {id} was not found.")))?;
    if request["status"] != "pending" {
        let status = thread::text(&request["status"]);
        return Err(call.refused(format!("Runtime request {id} is {status}.")));
    }
    let capability = &request["responseCapability"];
    match thread::text(&capability["type"]) {
        "not_resumable" => return Err(call.refused(thread::text(&capability["reason"]))),
        "live" => {}
        _ => {
            return Err(Refusal::unported(
                "answering a question that waits for a message",
            ));
        }
    }
    let decision = payload["decision"].as_str();
    let feedback = given("feedback").filter(|said| {
        capability["supportsFeedback"] == true
            && decision == Some("decline")
            && !js_trim(thread::text(said)).is_empty()
    });
    if given("feedback").is_some() && feedback.is_none() {
        return Err(call.refused(
            "Feedback requires a live approval that supports it and a decline decision.",
        ));
    }
    for (field, what) in [
        ("modelSelection", "answering with another model"),
        ("attachmentsByQuestionId", "answers with attachments"),
        ("answeredBy", "answering for someone else"),
    ] {
        let is_empty = |value: &Value| value.as_object().is_some_and(serde_json::Map::is_empty);
        if given(field).is_some_and(|value| !is_empty(value)) {
            return Err(Refusal::unported(what));
        }
    }
    let session_id = &capability["providerSessionId"];
    let session = state::find(connection, "provider_sessions", session_id)?.ok_or_else(|| {
        let session = thread::text(session_id);
        call.refused(format!("Provider session {session} was not found."))
    })?;
    if !can_run(&session["driver"]) {
        return Err(Refusal::unported("answering this provider"));
    }
    let node = state::find(connection, "nodes", &request["nodeId"])?;
    let items = state::of_thread(
        connection,
        "turn_items",
        call.thread,
        "AND type IN ('approval_request', 'user_input_request')",
    )?;
    let item = items.iter().find(|item| item["requestId"] == id);
    let mut answers = given("answers").cloned();
    if request["kind"] == "user_input"
        && let Some(answers) = answers.as_mut().and_then(Value::as_object_mut)
    {
        for answer in answers.values_mut() {
            if answer.get("answers").is_some() {
                *answer = answer["answers"].take();
            }
        }
    }
    let questions = item.map_or(&Value::Null, |item| &item["questions"]);
    let questions = || questions.as_array().into_iter().flatten();
    if let (Some(answers), Some(_)) = (&answers, questions().next()) {
        let names = answers
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, _)| name);
        let is_known = |name: &&String| !questions().any(|question| question["id"] == **name);
        if let Some(unknown) = names.into_iter().find(is_known) {
            return Err(call.refused(format!(
                "No question has the id \"{unknown}\". Key each answer by a question id."
            )));
        }
    }
    let status = match decision {
        Some("decline" | "cancel") => "cancelled",
        _ => "completed",
    };
    let run = node
        .as_ref()
        .map_or(Value::Null, |node| node["runId"].clone());
    let about = json!({ "runId": run, "nodeId": request["nodeId"] });
    let of_provider = with(
        &about,
        json!({
            "driver": session["driver"], "providerInstanceId": session["providerInstanceId"],
        }),
    );
    let mut plan = Plan::default();
    let mut push = |kind, about: &Value, payload| {
        plan.facts
            .push(fact(kind, call.thread, about.clone(), payload, &at));
    };
    let replies: Vec<String> = questions()
        .filter(|_| status == "completed")
        .filter_map(|question| {
            let answer = answers.as_ref()?.get(thread::text(&question["id"]))?;
            let shown = shown_answer(question, answer)?;
            Some(format!("{}\n{shown}", thread::text(&question["question"])))
        })
        .collect();
    if !replies.is_empty() || feedback.is_some() {
        // Whoever a client says it is, it speaks for its user.
        let by = "user";
        let source = given("creationSource").cloned().unwrap_or("web".into());
        let (message, source, text) = match feedback {
            Some(said) => (
                format!("approval-feedback:{id}"),
                "server".into(),
                thread::text(said).to_owned(),
            ),
            None => (format!("async-answer:{id}"), source, replies.join("\n\n")),
        };
        push(
            "message.updated",
            &about,
            json!({
                "createdBy": by,
                "creationSource": source,
                "id": message,
                "threadId": call.thread,
                "runId": run,
                "nodeId": request["nodeId"],
                "role": "user",
                "text": text,
                "attachments": [],
                "streaming": false,
                "createdAt": at,
                "updatedAt": at,
            }),
        );
        push(
            "turn-item.updated",
            &about,
            json!({
                "id": ids::message_item(&message),
                "threadId": call.thread,
                "runId": run,
                "nodeId": request["nodeId"],
                "providerThreadId": item.map(|item| &item["providerThreadId"]),
                "providerTurnId": request["providerTurnId"],
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": 0,
                "status": "completed",
                "title": null,
                "startedAt": at,
                "completedAt": at,
                "updatedAt": at,
                "createdBy": by,
                "creationSource": source,
                "type": "user_message",
                "messageId": message,
                "inputIntent": "steer",
                "text": text,
                "attachments": [],
            }),
        );
    }
    let mut resolved = with(&request, json!({ "status": "resolved", "resolvedAt": at }));
    let mut asked = json!({
        "type": "runtime-request.respond",
        "providerSessionId": session_id,
        "requestId": id,
    });
    for (field, value) in [
        ("decision", given("decision")),
        ("answers", answers.as_ref()),
        ("feedback", feedback),
    ] {
        if let Some(value) = value {
            resolved[field] = value.clone();
            asked[field] = value.clone();
        }
    }
    push("runtime-request.updated", &of_provider, resolved);
    let ended = json!({ "status": status, "completedAt": at });
    if let Some(node) = &node {
        push("node.updated", &of_provider, with(node, ended.clone()));
    }
    if let Some(item) = item {
        let mut item = with(&with(item, ended), json!({ "updatedAt": at }));
        if let (Some(answers), true) = (&answers, item["type"] == "user_input_request") {
            let texts = questions().map(|question| {
                (
                    thread::text(&question["id"]).to_owned(),
                    question["question"].clone(),
                )
            });
            item["questionAnswer"] = json!({
                "requestId": id,
                "answers": answers,
                "attachmentsByQuestionId": {},
                "questionTextById": texts.collect::<Object>(),
            });
        }
        push("turn-item.updated", &of_provider, item);
    }
    if request["kind"] == "user_input" && status == "completed" && !thread["snoozedUntil"].is_null()
    {
        let fields = json!({ "snoozedUntil": null, "snoozedAt": null, "updatedAt": at });
        let thread = with(&thread, fields);
        plan.facts.push(of_thread("thread.unsnoozed", &thread, &at));
    }
    let effect_id = format!("effect:{}:runtime-request.respond:{id}", call.command);
    plan.effects
        .push(effect(call.command, call.thread, Some(effect_id), asked));
    Ok(plan)
}

/// Ends the sessions a change to a thread leaves no use for.
pub(in crate::commands) fn detach(
    connection: &Connection,
    plan: &mut Plan,
    command: &str,
    thread: &str,
    reason: &str,
    at: &str,
) -> Result<(), Refusal> {
    for session in state::live_sessions(connection, thread)? {
        if !can_run(&session["driver"]) {
            return Err(Refusal::unported("ending this provider's session"));
        }
        push_detached(plan, command, thread, &session, Some(reason), at);
    }
    Ok(())
}

fn push_detached(
    plan: &mut Plan,
    command: &str,
    thread: &str,
    session: &Value,
    reason: Option<&str>,
    at: &str,
) {
    let about = json!({
        "driver": session["driver"],
        "providerInstanceId": session["providerInstanceId"],
    });
    let mut gone = json!({ "providerSessionId": session["id"], "detachedAt": at });
    let mut request = json!({
        "type": "provider-session.detach",
        "providerSessionId": session["id"],
    });
    if let Some(reason) = reason {
        gone["reason"] = reason.into();
        request["detail"] = reason.into();
    }
    if matches!(reason, Some("Thread archived." | "Thread deleted.")) {
        request["revokeMcpCredential"] = true.into();
    }
    plan.facts
        .push(fact("provider-session.detached", thread, about, gone, at));
    let id = thread::text(&session["id"]);
    let id = format!("effect:{command}:provider-session.detach:{id}");
    plan.effects
        .push(effect(command, thread, Some(id), request));
}
