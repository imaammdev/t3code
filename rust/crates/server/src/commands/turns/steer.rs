//! Sending a message into the turn at work. Claude reads it as it goes on; an
//! agent that takes none meanwhile is stopped and begins again with it.

use super::dispatch::{folder, is_same_model, model_switch, scope_of};
use super::state::{self, is_at_work};
use super::*;

static COMMAND: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^/[0-9A-Za-z_:-]+(?:\s|$)").expect("a valid pattern"));

/// A message that runs a command of the agent, which takes a turn of its own.
pub(super) fn is_slash_command(text: &str) -> bool {
    COMMAND.is_match(js_trim(text))
}

/// What is said to the turn.
pub(super) struct Words<'a> {
    pub message: &'a Value,
    pub text: &'a str,
    pub source: &'a Value,
    pub intent: &'a str,
    pub model: &'a Value,
}

/// How a message reaches its thread.
#[derive(Debug, PartialEq)]
pub(super) enum Way {
    /// It starts a turn, or waits for the one at work.
    Turn,
    /// It waits for the turn at work, or for what stops it.
    Queue,
    /// It goes into this run, whatever that gives up if it is `forced`.
    Into { run: Value, forced: bool },
}

/// Whether someone asked for the end of a run.
pub(super) fn was_stopped(connection: &Connection, run: &Value) -> Result<bool, Refusal> {
    let id = ids::signal_item(thread::text(&run["id"]), "interrupt-request");
    let asked = state::find(connection, "turn_items", &id.into())?;
    Ok(asked.is_some_and(|item| item["status"] != "cancelled"))
}

fn turns_of(connection: &Connection, run: &Value) -> Result<Vec<Value>, Refusal> {
    let thread = thread::text(&run["threadId"]);
    let turns = state::of_thread(connection, "provider_turns", thread, "ORDER BY ordinal")?;
    let of_run = |turn: &Value| turn["runAttemptId"] == run["activeAttemptId"];
    Ok(turns.into_iter().filter(of_run).collect())
}

/// Whether a run is at work with no turn of its provider yet, or any more.
pub(super) fn is_not_ready(connection: &Connection, run: &Value) -> Result<bool, Refusal> {
    Ok(match thread::text(&run["status"]) {
        "preparing" | "starting" => true,
        "running" => !turns_of(connection, run)?
            .iter()
            .any(|turn| turn["status"] == "running"),
        _ => false,
    })
}

/// Which way a message goes, from what it asks for and what is at work.
pub(super) fn way(
    connection: &Connection,
    payload: &Value,
    runs: &[Value],
) -> Result<Way, Refusal> {
    let mode = thread::text(&payload["dispatchMode"]["type"]);
    let asked = payload["deliveryIntent"].as_str();
    let active = runs.iter().rfind(|run| is_at_work(run));
    let (target, forced) = match (asked, active) {
        (None, _) => match mode {
            "steer_active" | "restart_active" => (
                payload["dispatchMode"]["targetRunId"].clone(),
                mode == "restart_active",
            ),
            _ => return Ok(Way::Turn),
        },
        (Some("steer"), Some(active)) => (active["id"].clone(), false),
        (Some("restart"), Some(active)) => (active["id"].clone(), true),
        _ => return Ok(Way::Turn),
    };
    if !forced && is_slash_command(thread::text(&payload["text"])) {
        return Ok(Way::Queue);
    }
    let Some(run) = runs.iter().find(|run| run["id"] == target) else {
        return Ok(Way::Into {
            run: target,
            forced,
        });
    };
    let turns = turns_of(connection, run)?;
    let turn = turns.last().map(|turn| thread::text(&turn["status"]));
    let works = matches!(thread::text(&run["status"]), "running" | "waiting");
    let is_late = run["status"] == "completed"
        || (forced && !is_at_work(run))
        || (works
            && turn.is_some_and(|turn| {
                turn == "completed" || (forced && !matches!(turn, "pending" | "running"))
            }));
    if is_late {
        return Ok(Way::Turn);
    }
    if was_stopped(connection, run)? {
        let source = thread::text(&payload["creationSource"]);
        let from_client = matches!(source, "web" | "mobile");
        if asked == Some("steer") && mode != "steer_active" && from_client {
            return Ok(Way::Queue);
        }
        if forced {
            return Ok(Way::Turn);
        }
    } else if !forced && is_not_ready(connection, run)? {
        return Err(Refusal::unported(
            "holding a message for a turn that only starts",
        ));
    }
    Ok(Way::Into {
        run: run["id"].clone(),
        forced,
    })
}

/// Gives a message to the turn of a run, which may have to begin again for it.
#[allow(clippy::too_many_arguments)]
pub(super) fn into_run(
    connection: &Connection,
    call: Call,
    plan: &mut Plan,
    (thread, runs): (&Value, &[Value]),
    target: &Value,
    words: &Words,
    forced: bool,
    at: &str,
) -> Result<(), Refusal> {
    let id = thread::text(target);
    let run = (runs.iter().find(|run| run["id"] == *target))
        .ok_or_else(|| call.refused(format!("Target run {id} was not found.")))?;
    if !forced && is_slash_command(words.text) {
        return Err(call.refused(
            "Commands must run as a separate turn. Queue it or wait for the active turn to finish.",
        ));
    }
    if run["status"] != "running" {
        let status = thread::text(&run["status"]);
        return Err(call.refused(format!(
            "Target run {id} is {status} and cannot be steered."
        )));
    }
    if was_stopped(connection, run)? {
        return Err(call.refused(format!(
            "Target run {id} is stopping and cannot be steered."
        )));
    }
    let provider_thread = state::find(connection, "provider_threads", &run["providerThreadId"])?
        .filter(|known| !known["providerSessionId"].is_null())
        .ok_or_else(|| {
            let known = thread::text(&run["providerThreadId"]);
            call.refused(format!(
                "Provider thread {known} has no active provider session for steering."
            ))
        })?;
    if !can_run(&provider_thread["driver"]) {
        return Err(Refusal::unported("steering this provider"));
    }
    if words.model["instanceId"] != run["providerInstanceId"] {
        return Err(Refusal::unported(
            "handing a conversation over to another provider",
        ));
    }
    let turns = turns_of(connection, run)?;
    let turn = turns
        .iter()
        .find(|turn| turn["status"] == "running")
        .ok_or_else(|| {
            call.refused(format!(
                "No running provider turn found for active run {id}."
            ))
        })?;
    let message = |run: &Value| {
        json!({
            // Whoever a client says it is, it speaks for its user.
            "createdBy": "user",
            "creationSource": words.source,
            "id": words.message,
            "threadId": call.thread,
            "runId": id,
            "nodeId": run["rootNodeId"],
            "role": "user",
            "text": words.text,
            "attachments": [],
            "streaming": false,
            "createdAt": at,
            "updatedAt": at,
        })
    };
    if !forced && provider_thread["driver"] == providers::claude::DRIVER {
        let message = message(run);
        let item = super::dispatch::shown_message(run, &message, words.intent, None, at);
        let waits = json!({
            "providerTurnId": turn["id"], "status": "pending", "completedAt": null,
        });
        let about = about_run(run);
        for (kind, payload) in [
            ("message.updated", message),
            ("turn-item.updated", with(&item, waits)),
        ] {
            plan.facts
                .push(fact(kind, call.thread, about.clone(), payload, at));
        }
        let request = json!({
            "type": "provider-turn.steer",
            "providerSessionId": provider_thread["providerSessionId"],
            "providerThreadId": provider_thread["id"],
            "providerTurnId": turn["id"],
            "messageId": words.message,
            "modelSelection": words.model,
            "steerFollowUpAfterRunOrdinal": run["ordinal"],
        });
        let turn = thread::text(&turn["id"]);
        let name = format!("effect:{}:provider-turn.steer:{turn}", call.command);
        plan.effects
            .push(effect(call.command, call.thread, Some(name), request));
        return Ok(());
    }
    let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
    let node = state::get(connection, "nodes", &run["rootNodeId"])?;
    let ordinal = connection
        .prepare_cached(
            "SELECT MAX(attempt_ordinal) FROM orchestration_v2_projection_run_attempts
             WHERE run_id = ?1",
        )?
        .query_row([id], |row| row.get::<_, Option<i64>>(0))?
        .unwrap_or_default()
        + 1;
    let (attempt_id, root) = (ids::attempt(id, ordinal), ids::root_node_again(id, ordinal));
    let again = with(
        run,
        json!({
            "modelSelection": words.model,
            "rootNodeId": root,
            "activeAttemptId": attempt_id,
            "userMessageId": words.message,
            "status": "starting",
        }),
    );
    let (old, new) = (about_run(run), about_run(&again));
    let mut push = |kind, about: &Value, payload| {
        plan.facts
            .push(fact(kind, call.thread, about.clone(), payload, at));
    };
    let ended = |status: &str| json!({ "status": status, "completedAt": at });
    push(
        "run-attempt.updated",
        &old,
        with(&attempt, ended("superseded")),
    );
    push("node.updated", &old, with(&node, ended("interrupted")));
    if !is_same_model(words.model, &run["modelSelection"]) {
        let fields = json!({ "modelSelection": words.model, "updatedAt": at });
        let about = json!({ "providerInstanceId": words.model["instanceId"] });
        push(
            "thread.model-selection-updated",
            &about,
            with(thread, fields),
        );
    }
    let scope = scope_of(&again, &folder(connection, thread)?, at);
    push("run.updated", &new, again.clone());
    push(
        "run-attempt.created",
        &new,
        json!({
            "id": attempt_id,
            "runId": id,
            "attemptOrdinal": ordinal,
            "rootNodeId": root,
            "providerInstanceId": again["providerInstanceId"],
            "providerThreadId": again["providerThreadId"],
            "providerTurnId": null,
            "reason": "steering_restart",
            "status": "pending",
            "startedAt": null,
            "completedAt": null,
        }),
    );
    push(
        "node.updated",
        &new,
        json!({
            "id": root,
            "threadId": call.thread,
            "runId": id,
            "parentNodeId": null,
            "rootNodeId": root,
            "kind": "root_turn",
            "status": "pending",
            "countsForRun": true,
            "providerThreadId": again["providerThreadId"],
            "providerTurnId": null,
            "nativeItemRef": null,
            "runtimeRequestId": null,
            "checkpointScopeId": scope["id"],
            "startedAt": null,
            "completedAt": null,
        }),
    );
    push("checkpoint-scope.created", &new, scope);
    let message = message(&again);
    let switch = model_switch(connection, call.thread, runs, words.model)?;
    let item = super::dispatch::shown_message(&again, &message, words.intent, switch, at);
    push("message.updated", &new, message);
    push("turn-item.updated", &new, item);
    let turn = &turn["id"];
    let request = json!({
        "type": "provider-turn.restart",
        "providerSessionId": provider_thread["providerSessionId"],
        "providerThreadId": provider_thread["id"],
        "providerTurnId": turn,
        "interruptedAttemptId": attempt["id"],
        "runId": id,
    });
    let name = format!(
        "effect:{}:provider-turn.restart:{}",
        call.command,
        thread::text(turn)
    );
    plan.effects
        .push(effect(call.command, call.thread, Some(name), request));
    Ok(())
}
