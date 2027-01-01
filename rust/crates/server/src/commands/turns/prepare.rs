//! Runs that wait for their folder before they start.

use super::super::threads::stored;
use super::control::latest_executed;
use super::state::{self, is_at_work};
use super::*;
use crate::worktree_setup::DATA;

/// What is said of a run that the last server left.
const RESTARTED: &str =
    "Cancelled because the server restarted before the provider work completed.";

/// The item that shows a folder being prepared.
pub(super) fn item(driver: &str, run: &Value, at: &str) -> Value {
    let id = format!("workspace-preparation:{}", thread::text(&run["id"]));
    json!({
        "id": ids::of_item("turn-item", driver, &id),
        "threadId": run["threadId"],
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "running",
        "title": DATA.preparation,
        "startedAt": at,
        "completedAt": null,
        "updatedAt": at,
        "type": "command_execution",
        "input": DATA.preparation,
    })
}

/// Whether a run ended before it had the worktree it was to work in.
fn is_without_worktree(run: &Value) -> bool {
    matches!(thread::text(&run["status"]), "failed" | "interrupted")
        && run["startedAt"].is_null()
        && run["workspacePreparation"]["type"] == "worktree"
}

/// Whether the thread's messages wait for a worktree that could not be made.
/// They would otherwise run in the project's own folder.
pub(super) fn is_pending(thread: &Value, runs: &[Value]) -> bool {
    thread["worktreePath"].is_null() && runs.iter().any(is_without_worktree)
}

/// The run that failed to get its worktree, when nothing ran after it.
pub(super) fn missing<'a>(thread: &Value, runs: &'a [Value]) -> Option<&'a Value> {
    latest_executed(runs).filter(|run| thread["worktreePath"].is_null() && is_without_worktree(run))
}

pub(super) fn of_run(
    connection: &Connection,
    thread: &str,
    run: &Value,
) -> Result<Option<Value>, Refusal> {
    let shown = "AND type = 'command_execution'";
    let items = state::of_thread(connection, "turn_items", thread, shown)?;
    Ok(items
        .into_iter()
        .find(|item| item["runId"] == *run && item["input"] == DATA.preparation.as_str()))
}

/// A run that is prepared, and what belongs to it.
struct Prepared {
    run: Value,
    attempt: Value,
    node: Value,
    item: Value,
    driver: Value,
}

impl Prepared {
    fn find(
        connection: &Connection,
        call: Call,
        payload: &Value,
        among: &[&str],
    ) -> Result<Option<Self>, Refusal> {
        let run = state::find(connection, "runs", &payload["runId"])?;
        let of_thread = |run: &Value| {
            run["threadId"] == call.thread && among.contains(&thread::text(&run["status"]))
        };
        let Some(run) = run.filter(of_thread) else {
            return Ok(None);
        };
        let attempt = state::find(connection, "run_attempts", &run["activeAttemptId"])?;
        let node = state::find(connection, "nodes", &run["rootNodeId"])?;
        let provider = state::find(connection, "provider_threads", &run["providerThreadId"])?;
        let item = of_run(connection, call.thread, &run["id"])?;
        let (Some(attempt), Some(node), Some(provider), Some(item)) =
            (attempt, node, provider, item)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            run,
            attempt,
            node,
            item,
            driver: provider["driver"].clone(),
        }))
    }
}

/// `prepared-run.progress`, `.release` and `.fail`.
pub(in crate::commands) fn decide(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
) -> Result<Plan, Refusal> {
    let thread = stored(connection, call.thread)?;
    let prepared = Prepared::find(connection, call, payload, &["preparing"])?;
    let Some(Prepared {
        run,
        attempt,
        node,
        item,
        driver,
    }) = prepared
    else {
        let id = thread::text(&payload["runId"]);
        return Err(call.refused(format!("Run {id} is not awaiting workspace preparation.")));
    };
    let at = to_iso(now);
    let mut plan = Plan::default();
    let mut push = |kind, payload| {
        plan.facts
            .push(fact(kind, call.thread, about_run(&run), payload, &at));
    };
    match call.kind {
        "prepared-run.progress" => {
            let title = match payload["phase"] == "worktree" {
                true => "Preparing worktree",
                false => "Starting setup script",
            };
            let fields = json!({ "title": title, "updatedAt": at });
            push("turn-item.updated", with(&item, fields));
        }
        "prepared-run.release" => {
            super::dispatch::refuse_unrunnable(&settings(), &run["modelSelection"])?;
            let folder = super::dispatch::folder(connection, &thread)?;
            let scope = super::dispatch::scope_of(&run, &folder, &at);
            let node = with(&node, json!({ "checkpointScopeId": scope["id"] }));
            push("checkpoint-scope.created", scope);
            push("node.updated", node);
            let ready = json!({
                "status": "completed",
                "title": "Workspace ready",
                "output": "Workspace preparation completed.",
                "exitCode": 0,
                "completedAt": at,
                "updatedAt": at,
            });
            push("turn-item.updated", with(&item, ready));
            push("run.updated", with(&run, json!({ "status": "starting" })));
            let start = super::dispatch::start_effect(call.command, &run, None);
            plan.effects.push(start);
        }
        _ => {
            let ended = json!({ "status": "failed", "completedAt": at });
            push("run-attempt.updated", with(&attempt, ended.clone()));
            push("node.updated", with(&node, ended.clone()));
            let title = "Workspace preparation failed";
            let failed = json!({
                "status": "failed",
                "title": title,
                "output": payload["failure"]["message"],
                "exitCode": 1,
                "completedAt": at,
                "updatedAt": at,
            });
            push("turn-item.updated", with(&item, failed));
            let id = format!("workspace-preparation-failure:{}", thread::text(&run["id"]));
            let failure = json!({
                "class": payload["failure"]["class"],
                "message": payload["failure"]["message"],
                "code": DATA.failure_code,
                "retryable": payload["failure"]["retryable"],
            });
            let error = json!({
                "id": ids::of_item("turn-item", thread::text(&driver), &id),
                "threadId": call.thread,
                "runId": run["id"],
                "nodeId": node["id"],
                "providerThreadId": run["providerThreadId"],
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": 0,
                "status": "failed",
                "title": title,
                "startedAt": at,
                "completedAt": at,
                "updatedAt": at,
                "type": "error",
                "failure": failure,
            });
            push("turn-item.updated", error);
            push("run.updated", with(&run, ended));
        }
    }
    Ok(plan)
}

/// `prepared-run.retry`: the same run waits for its folder once more.
pub(in crate::commands) fn decide_retry(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let id = thread::text(&payload["runId"]);
    let no = || call.refused(format!("Run {id} has no workspace preparation to retry."));
    let thread = stored(connection, call.thread)?;
    let Prepared {
        run,
        attempt,
        node,
        item,
        ..
    } = Prepared::find(connection, call, payload, &["failed", "interrupted"])?.ok_or_else(no)?;
    let signs = "AND type IN ('error', 'run_interrupt_request', 'run_interrupt_result')
        ORDER BY ordinal";
    let signs = state::of_thread(connection, "turn_items", call.thread, signs)?;
    let of_run = signs.iter().filter(|sign| sign["runId"] == run["id"]);
    let is_failure = |sign: &Value| {
        sign["type"] == "error"
            && sign["status"] == "failed"
            && sign["failure"]["code"] == DATA.failure_code.as_str()
    };
    let interrupted = run["status"] == "interrupted";
    let may = match interrupted {
        true => {
            run["workspacePreparation"]["type"] == "worktree"
                && run["startedAt"].is_null()
                && item["status"] == "interrupted"
        }
        false => of_run.clone().any(is_failure),
    };
    let is_closed = !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null();
    if run.get("workspacePreparation").is_none() || !may || is_closed {
        return Err(no());
    }
    let runs = state::runs(connection, call.thread)?;
    if runs.iter().any(is_at_work) {
        return Err(call.refused("Another run is active on this thread."));
    }
    let at = to_iso(now);
    let mut plan = Plan::default();
    let mut push = |kind, payload| {
        plan.facts
            .push(fact(kind, call.thread, about_run(&run), payload, &at));
    };
    // The run starts over, so what stopped it must no longer apply to it.
    for sign in of_run.filter(|sign| is_failure(sign) || (interrupted && sign["type"] != "error")) {
        let fields = json!({ "status": "cancelled", "updatedAt": at });
        push("turn-item.updated", with(sign, fields));
    }
    let item = without(without(item, "output"), "exitCode");
    let again = json!({
        "status": "running",
        "title": DATA.preparation,
        "completedAt": null,
        "updatedAt": at,
    });
    push("turn-item.updated", with(&item, again));
    let pending = json!({ "status": "pending", "completedAt": null });
    push("run-attempt.updated", with(&attempt, pending.clone()));
    push("node.updated", with(&node, pending));
    let preparing = json!({ "status": "preparing", "completedAt": null });
    push("run.updated", with(&run, preparing));
    if latest_executed(&runs).is_some_and(|last| last["id"] == run["id"]) {
        let held = |run: &&Value| run["status"] == "queued" && run["queueHeld"] == true;
        let freed = runs.iter().filter(held);
        plan.facts
            .extend(freed.map(|run| super::dispatch::released(run, false, &at)));
    }
    Ok(plan)
}

/// What becomes of a run whose folder was being prepared when the server ended.
/// A message for a folder that exists waits to be sent again. One whose worktree
/// is missing can be prepared again.
pub(super) fn abandoned(
    connection: &Connection,
    run: &Value,
    at: &str,
) -> Result<Vec<Fact>, Refusal> {
    let id = thread::text(&run["threadId"]);
    let thread = stored(connection, id)?;
    let strategy = &run["workspacePreparation"];
    let about = about_run(run);
    let mut facts = Vec::new();
    let item = of_run(connection, id, &run["id"])?;
    let runs = state::runs(connection, id)?;
    let waiting = super::dispatch::queued(&runs);
    if !matches!(
        thread::text(&strategy["type"]),
        "root" | "existing_worktree"
    ) {
        let can_retry = strategy["type"] == "worktree" && thread["worktreePath"].is_null();
        let status = if can_retry {
            "interrupted"
        } else {
            "cancelled"
        };
        facts.extend(
            (waiting.iter())
                .filter(|run| run["queueHeld"] != true)
                .map(|run| super::dispatch::released(run, true, at)),
        );
        let mut push = |kind, payload| facts.push(fact(kind, id, about.clone(), payload, at));
        let ended = json!({ "status": status, "completedAt": at });
        let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
        let node = state::get(connection, "nodes", &run["rootNodeId"])?;
        push("run.updated", with(run, ended.clone()));
        push("run-attempt.updated", with(&attempt, ended.clone()));
        push("node.updated", with(&node, ended.clone()));
        if let Some(item) = item {
            let mut item = with(&with(&item, ended), json!({ "updatedAt": at }));
            if can_retry {
                let fields = json!({
                    "title": "Workspace preparation interrupted", "output": RESTARTED,
                });
                item = with(&item, fields);
            }
            push("turn-item.updated", item);
        }
        let fields = match can_retry {
            true => json!({
                "status": "interrupted", "title": "Interrupted",
                "type": "run_interrupt_result",
                "message": "The server restarted during worktree setup.",
            }),
            false => json!({
                "status": "completed", "title": "Server restarted", "type": "system_notice",
                "message": RESTARTED,
            }),
        };
        let name = if can_retry {
            "interrupt-result"
        } else {
            "server-recovery"
        };
        push("turn-item.updated", signal(run, name, at, fields));
        return Ok(facts);
    }
    let bound = match strategy["type"] == "existing_worktree" {
        true => strategy["worktreePath"].clone(),
        false => Value::Null,
    };
    if !strategy.is_null() && thread["worktreePath"] != bound {
        let fields = json!({
            "worktreePath": bound, "branch": strategy["branch"], "updatedAt": at,
        });
        let thread = with(&thread, fields);
        facts.push(of_thread("thread.metadata-updated", &thread, at));
    }
    let mut push = |kind, payload| facts.push(fact(kind, id, about.clone(), payload, at));
    let shown = ids::message_item(thread::text(&run["userMessageId"])).into();
    if let Some(shown) = state::find(connection, "turn_items", &shown)? {
        let waits = json!({
            "inputIntent": "queued_turn", "status": "pending",
            "startedAt": null, "completedAt": null, "updatedAt": at,
        });
        push("turn-item.updated", with(&shown, waits));
    }
    for (index, run) in [run].into_iter().chain(waiting).enumerate() {
        let waits = json!({ "status": "queued", "queueHeld": true, "queuePosition": index + 1 });
        push("run.updated", with(run, waits));
    }
    if let Some(item) = item {
        let ended = json!({ "status": "cancelled", "completedAt": at, "updatedAt": at });
        push("turn-item.updated", with(&item, ended));
    }
    Ok(facts)
}

/// Tells in the chat why its worktree kept the branch it was made with.
pub(in crate::commands) fn branch_kept(thread: &str, run: &str, branch: &str, at: &str) -> Fact {
    let item = json!({
        "id": ids::signal_item(run, "branch-rename"),
        "threadId": thread,
        "runId": run,
        "nodeId": null,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": "Branch not renamed",
        "startedAt": at,
        "completedAt": at,
        "updatedAt": at,
        "type": "system_notice",
        "message": format!(
            "Could not rename the worktree branch, so it stays {branch}. The Rust server cannot write branch names yet."
        ),
    });
    fact(
        "turn-item.updated",
        thread,
        json!({ "runId": run }),
        item,
        at,
    )
}
