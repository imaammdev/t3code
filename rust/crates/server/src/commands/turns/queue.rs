//! Messages that wait for their turn: sent now, put in order, changed, or
//! given to the turn at work.

use super::super::threads::stored;
use super::dispatch::{is_same_model, queued, refuse_unported, refuse_unrunnable, released};
use super::state::{self, is_at_work};
use super::steer::{Words, into_run, was_stopped};
use super::*;

/// Where a queued run is put.
enum Place<'a> {
    First,
    Before(&'a Value),
    Last,
}

fn position(run: &Value) -> i64 {
    let position = run["queuePosition"].as_i64();
    position.or(run["ordinal"].as_i64()).unwrap_or_default()
}

/// Puts a run in its place. Answers the runs whose position this changes.
fn moved(runs: &[Value], moving: &Value, place: Place) -> Vec<Value> {
    let waits = |run: &&Value| {
        run["id"] != moving["id"] && (run["status"] == "queued" || !run["queuePosition"].is_null())
    };
    let mut order: Vec<&Value> = runs.iter().filter(waits).collect();
    order.sort_by_key(|run| (position(run), run["ordinal"].as_i64()));
    let (index, target) = match place {
        Place::First => (0, 0),
        Place::Last => (order.len(), 0),
        Place::Before(next) => {
            let index = order.iter().position(|run| run["id"] == next["id"]);
            (index.unwrap_or(order.len()), position(next) - 1)
        }
    };
    order.insert(index, moving);
    let mut before = 0;
    let mut changed = Vec::new();
    for run in order {
        let wanted = match run["id"] == moving["id"] {
            true => target,
            false => position(run),
        };
        before = wanted.max(before + 1);
        if run["queuePosition"].as_i64() != Some(before) {
            changed.push(with(run, json!({ "queuePosition": before })));
        }
    }
    changed
}

fn updated(run: Value, at: &str) -> Fact {
    let thread = thread::text(&run["threadId"]).to_owned();
    fact("run.updated", &thread, about_run(&run), run, at)
}

/// Whether the server itself sent a message, which then keeps its place.
fn is_automatic(connection: &Connection, run: &Value) -> Result<bool, Refusal> {
    let message = state::find(connection, "messages", &run["userMessageId"])?;
    Ok(message.is_some_and(|message| {
        !message["delegatedCompletion"].is_null() || !message["notification"].is_null()
    }))
}

/// The model a queued message is to run with.
fn model_of(thread: &Value, run: &Value, message: &Value) -> Value {
    match message["followsThreadSelection"] == true {
        true => thread["modelSelection"].clone(),
        false => run["modelSelection"].clone(),
    }
}

fn refuse_closed(call: Call, thread: &Value) -> Result<(), Refusal> {
    match thread["archivedAt"].is_null() && thread["deletedAt"].is_null() {
        true => Ok(()),
        false => Err(call.refused_thread("is not active.")),
    }
}

fn refuse_disabled(
    call: Call,
    settings: &Settings,
    thread: &Value,
    model: &Value,
) -> Result<(), Refusal> {
    let instance = thread::text(&model["instanceId"]);
    match settings.allows(thread::text(&thread["projectId"]), instance) {
        true => refuse_unrunnable(settings, model),
        false => Err(call.refused(format!(
            "Provider instance {instance} is disabled for this project. Choose another provider or enable it before sending this message."
        ))),
    }
}

const UNPREPARED: &str = "Retry worktree setup or choose a workspace before resuming the queue.";

/// `queued-run.start`. The message starts right after.
pub(in crate::commands) fn decide_start(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
) -> Result<Plan, Refusal> {
    let (at, thread) = (to_iso(now), stored(connection, call.thread)?);
    refuse_closed(call, &thread)?;
    let runs = state::runs(connection, call.thread)?;
    let waiting = queued(&runs);
    let chosen = waiting.iter().find(|run| run["id"] == payload["runId"]);
    let no =
        || call.refused("A queued user message can only be sent now while the thread is stopped.");
    let chosen = *chosen.ok_or_else(no)?;
    if runs.iter().any(is_at_work) || is_automatic(connection, chosen)? {
        return Err(no());
    }
    let message = state::get(connection, "messages", &chosen["userMessageId"])?;
    refuse_disabled(
        call,
        &settings(),
        &thread,
        &model_of(&thread, chosen, &message),
    )?;
    if super::prepare::is_pending(&thread, &runs) {
        return Err(call.refused(UNPREPARED));
    }
    let moved = moved(&runs, chosen, Place::First);
    let facts = runs
        .iter()
        .filter(|run| run["status"] == "queued")
        .map(|run| {
            let moved = moved.iter().find(|moved| moved["id"] == run["id"]);
            released(moved.unwrap_or(run), false, &at)
        });
    Ok(Plan {
        facts: facts.collect(),
        ..Plan::default()
    })
}

/// `queued-run.reorder`.
pub(in crate::commands) fn decide_reorder(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let at = to_iso(now);
    stored(connection, call.thread)?;
    let runs = state::runs(connection, call.thread)?;
    let waiting = queued(&runs);
    let (id, before) = (&payload["runId"], &payload["beforeRunId"]);
    let moving = *waiting
        .iter()
        .find(|run| run["id"] == *id)
        .ok_or_else(|| call.refused(format!("Run {} is not queued.", thread::text(id))))?;
    if is_automatic(connection, moving)? {
        return Err(call.refused("Automatic completion deliveries cannot be reordered."));
    }
    let mut ours = Vec::new();
    for run in waiting {
        if !is_automatic(connection, run)? {
            ours.push(run);
        } else if run["id"] == *before {
            return Err(call.refused(
                "Queued messages cannot be reordered ahead of automatic completion delivery.",
            ));
        }
    }
    let was = ours.iter().position(|run| run["id"] == *id);
    ours.retain(|run| run["id"] != *id);
    let index = match before.is_null() {
        true => ours.len(),
        false => {
            let found = ours.iter().position(|run| run["id"] == *before);
            let before = thread::text(before);
            found.ok_or_else(|| call.refused(format!("Queue target {before} is not queued.")))?
        }
    };
    let mut plan = Plan {
        may_be_empty: true,
        ..Plan::default()
    };
    if was == Some(index) {
        return Ok(plan);
    }
    let place = ours
        .get(index)
        .map_or(Place::Last, |next| Place::Before(next));
    let moved = moved(&runs, moving, place);
    plan.facts = moved.into_iter().map(|run| updated(run, &at)).collect();
    Ok(plan)
}

/// `queued-run.edit`.
pub(in crate::commands) fn decide_edit(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
) -> Result<Plan, Refusal> {
    let (at, id) = (to_iso(now), thread::text(&payload["runId"]));
    let text = thread::text(&payload["text"]);
    let thread = stored(connection, call.thread)?;
    if js_trim(text).is_empty() {
        return Err(call.refused(format!(
            "Queued run {id} cannot be edited to an empty message."
        )));
    }
    let run = state::find(connection, "runs", &payload["runId"])?
        .filter(|run| run["threadId"] == call.thread && run["status"] == "queued")
        .ok_or_else(|| call.refused(format!("Run {id} is not queued.")))?;
    let message = state::find(connection, "messages", &run["userMessageId"])?
        .ok_or_else(|| call.refused(format!("Queued run {id} has no user message.")))?;
    if is_automatic(connection, &run)? {
        return Err(call.refused("Automatic completion deliveries cannot be edited."));
    }
    refuse_unported(payload)?;
    let has_files = |of: &Value| of.as_array().is_some_and(|files| !files.is_empty());
    if !message["context"].is_null()
        || has_files(&message["attachments"])
        || !run["outputSchema"].is_null()
        || !run["steerWhenReadyRunId"].is_null()
    {
        return Err(Refusal::unported(
            "changing a message that came with more than text",
        ));
    }
    let given = Some(&payload["modelSelection"]).filter(|model| !model.is_null());
    let mut plan = Plan::default();
    let about = about_run(&run);
    if let Some(model) = given {
        refuse_unrunnable(&settings(), model)?;
        if model["instanceId"] != thread["providerInstanceId"] {
            return Err(Refusal::unported(
                "handing a conversation over to another provider",
            ));
        }
        let fields = json!({ "modelSelection": model, "providerInstanceId": model["instanceId"] });
        plan.facts.push(updated(with(&run, fields), &at));
    }
    let mut changed = with(&message, json!({ "text": text, "updatedAt": at }));
    if given.is_some() {
        changed = without(changed, "followsThreadSelection");
    }
    let mut push = |kind, payload| {
        plan.facts
            .push(fact(kind, call.thread, about.clone(), payload, &at));
    };
    push("message.updated", changed);
    let shown = ids::message_item(thread::text(&message["id"])).into();
    if let Some(item) = state::find(connection, "turn_items", &shown)? {
        let fields = json!({ "text": text, "updatedAt": at });
        push("turn-item.updated", with(&item, fields));
    }
    Ok(plan)
}

/// `queued-message.promote-to-steer`.
pub(in crate::commands) fn decide_promote(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
) -> Result<Plan, Refusal> {
    if payload["unattended"] == true {
        return Err(Refusal::unported("messages from schedules"));
    }
    let (at, thread) = (to_iso(now), stored(connection, call.thread)?);
    refuse_closed(call, &thread)?;
    let runs = state::runs(connection, call.thread)?;
    let id = thread::text(&payload["queuedRunId"]);
    let run = (queued(&runs).into_iter())
        .find(|run| run["id"] == id)
        .ok_or_else(|| call.refused(format!("Queued run {id} is not queued.")))?;
    let node = state::find(connection, "nodes", &run["rootNodeId"])?;
    let attempt = state::find(connection, "run_attempts", &run["activeAttemptId"])?;
    let message = state::find(connection, "messages", &run["userMessageId"])?;
    let (Some(node), Some(attempt), Some(message)) = (node, attempt, message) else {
        return Err(call.refused(format!(
            "Queued run {id} is missing message or execution state."
        )));
    };
    if is_automatic(connection, run)? {
        return Err(call.refused("Automatic completion deliveries cannot be promoted to Steer."));
    }
    refuse_unported(&without(
        without(message.clone(), "senderThreadId"),
        "idleCompaction",
    ))?;
    let model = model_of(&thread, run, &message);
    let target = runs.iter().find(|run| run["id"] == payload["targetRunId"]);
    let is_live = |run: &Value| is_at_work(run) && run["status"] != "waiting";
    let is_held = run["queueHeld"] == true;
    let starts = is_held && target.is_some_and(|target| !is_live(target));
    let text = thread::text(&message["text"]);
    if !starts && !run["freshContext"].is_null() {
        return Err(
            call.refused("A message that starts a fresh session can't steer the current turn.")
        );
    }
    if starts || super::steer::is_slash_command(text) {
        let is_first = queued(&runs).first().is_some_and(|first| first["id"] == id);
        if !starts && is_first && !is_held {
            return Err(
                call.refused("Commands can't be sent into a running turn; it will run next.")
            );
        }
        let mut freed = run.clone();
        if is_held {
            refuse_disabled(call, &settings(), &thread, &model)?;
            if super::prepare::is_pending(&thread, &runs) {
                return Err(call.refused(UNPREPARED));
            }
            freed["queueHeld"] = false.into();
        }
        let mut moved = moved(&runs, &freed, Place::First);
        if is_held && !moved.iter().any(|run| run["id"] == id) {
            moved.insert(0, freed);
        }
        return Ok(Plan {
            facts: moved.into_iter().map(|run| updated(run, &at)).collect(),
            may_be_empty: true,
            ..Plan::default()
        });
    }
    if let Some(target) = target
        && super::steer::is_not_ready(connection, target)?
        && !was_stopped(connection, target)?
    {
        return Err(Refusal::unported(
            "holding a message for a turn that only starts",
        ));
    }
    let ended = json!({ "status": "cancelled", "completedAt": at });
    let facts = [
        ("run.updated", run),
        ("run-attempt.updated", &attempt),
        ("node.updated", &node),
    ];
    let mut plan = Plan {
        facts: facts
            .into_iter()
            .map(|(kind, row)| {
                let row = with(row, ended.clone());
                fact(kind, call.thread, about_run(run), row, &at)
            })
            .collect(),
        ..Plan::default()
    };
    if !is_same_model(&model, &thread["modelSelection"]) {
        refuse_unrunnable(&settings(), &model)?;
    }
    let words = Words {
        message: &message["id"],
        text,
        source: &message["creationSource"],
        intent: "promoted_queued_to_steer",
        model: &model,
    };
    into_run(
        connection,
        call,
        &mut plan,
        (&thread, &runs),
        &payload["targetRunId"],
        &words,
        false,
        &at,
    )?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, ordinal: i64, status: &str, position: Option<i64>) -> Value {
        json!({ "id": id, "ordinal": ordinal, "status": status, "queuePosition": position })
    }

    fn order(runs: &[Value], changed: &[Value]) -> Vec<(String, i64)> {
        let mut runs: Vec<Value> = runs
            .iter()
            .filter(|run| run["status"] == "queued")
            .map(|run| {
                let now = changed.iter().find(|changed| changed["id"] == run["id"]);
                now.unwrap_or(run).clone()
            })
            .collect();
        runs.sort_by_key(position);
        let text = |run: &Value| thread::text(&run["id"]).to_owned();
        runs.iter().map(|run| (text(run), position(run))).collect()
    }

    #[test]
    fn a_moved_run_takes_the_place_before_the_next() {
        let runs = [
            run("a", 1, "running", None),
            run("b", 2, "queued", Some(4_000_000)),
            run("c", 3, "queued", Some(6_000_000)),
            run("steered", 4, "cancelled", Some(5_000_000)),
        ];
        let changed = moved(&runs, &runs[2], Place::Before(&runs[1]));
        assert_eq!(changed.len(), 1);
        assert_eq!(
            order(&runs, &changed),
            [("c".to_owned(), 3_999_999), ("b".to_owned(), 4_000_000)]
        );
        let changed = moved(&runs, &runs[1], Place::Last);
        assert_eq!(
            order(&runs, &changed),
            [("c".to_owned(), 6_000_000), ("b".to_owned(), 6_000_001)]
        );
        let changed = moved(&runs, &runs[2], Place::First);
        assert_eq!(order(&runs, &changed)[0], ("c".to_owned(), 1));
    }
}
