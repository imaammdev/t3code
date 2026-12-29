//! Deletes a thread, with the side chats and subagents that only it led to.

use super::commit::{Cancel, Draft, Effect, Plan};
use super::threads::{exists, has_cohort, is_used, side_chats, stored};
use super::*;

/// What must not run for a thread that is gone.
const ABANDONED: &[&str] = &[
    "provider-runtime.continue",
    "thread-title.generate",
    "provider-turn.start",
    "provider-turn.restart",
    "provider-thread.rollback",
];

pub(super) fn decide(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let mut plan = Plan::default();
    if payload["onlyIfUnused"] == true && is_used(connection, call.thread)? {
        plan.may_be_empty = true;
        return Ok(plan);
    }
    let thread = stored(connection, call.thread)?;
    let cascade = cascade(connection, call.thread)?;
    push(connection, &mut plan, call.command, thread, now)?;
    for id in &cascade {
        let command = format!("{}:cascade:{id}", call.command);
        push(
            connection,
            &mut plan,
            &command,
            stored(connection, id)?,
            now,
        )?;
    }
    plan.cancel = Some(Cancel {
        threads: std::iter::once(call.thread.to_owned())
            .chain(cascade)
            .collect(),
        kinds: ABANDONED,
        reason: "Thread deleted.",
    });
    Ok(plan)
}

/// The threads that go with one, parents before their children. Found by
/// lineage, because a provider can report a subagent after its thread.
fn cascade(connection: &Connection, thread: &str) -> Result<Vec<String>, Refusal> {
    let nested: Vec<(String, String)> = connection
        .prepare_cached(
            "SELECT thread_id, json_extract(payload_json, '$.lineage.parentThreadId')
             FROM orchestration_v2_projection_threads
             WHERE json_extract(payload_json, '$.lineage.rootThreadId') = (
                 SELECT json_extract(payload_json, '$.lineage.rootThreadId')
                 FROM orchestration_v2_projection_threads WHERE thread_id = ?1)
               AND deleted_at IS NULL
               AND json_extract(payload_json, '$.lineage.parentThreadId') IS NOT NULL
               AND (json_extract(payload_json, '$.lineage.relationshipToParent') = 'subagent'
                 OR json_extract(payload_json, '$.lineage.sideChat') = 1)
             ORDER BY thread_id",
        )?
        .query_map([thread], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut queue = vec![thread.to_owned()];
    for side_chat in side_chats(connection, thread)? {
        queue.push(thread::text(&side_chat["id"]).to_owned());
    }
    let mut at = 0;
    while at < queue.len() {
        for (child, parent) in &nested {
            if *parent == queue[at] && !queue.contains(child) {
                queue.push(child.clone());
            }
        }
        at += 1;
    }
    Ok(queue.split_off(1))
}

/// The files only this thread's messages hold. None when that takes more than
/// its messages to tell.
fn attachments(connection: &Connection, thread: &Value) -> Result<Option<Vec<String>>, Refusal> {
    let id = thread::text(&thread["id"]);
    let is_shown_elsewhere = "threads WHERE deleted_at IS NULL
        AND json_extract(payload_json, '$.forkedFrom.threadId') = ?1";
    let holds_others = "turn_items WHERE thread_id = ?1 AND (
        payload_json LIKE '%attachmentsByQuestionId%' OR payload_json LIKE '%htmlRender%'
        OR payload_json LIKE '%mcpApp%' OR payload_json LIKE '%preview_recording_stop%')";
    if !thread["guestShare"].is_null()
        || exists(connection, is_shown_elsewhere, id)?
        || exists(connection, holds_others, id)?
        || thread["forkedFrom"]["type"] == "run" && thread["lineage"]["sideChat"] != true
    {
        return Ok(None);
    }
    let ids = connection
        .prepare_cached(
            "SELECT DISTINCT json_extract(attachment.value, '$.id')
             FROM orchestration_v2_projection_messages AS message,
               json_each(message.payload_json, '$.attachments') AS attachment
             WHERE message.thread_id = ?1",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(Some(ids))
}

/// Refuses a thread whose unfinished work would have to be cancelled with it.
fn refuse_unfinished(connection: &Connection, id: &str) -> Result<(), Refusal> {
    let unfinished = [
        "runs WHERE thread_id = ?1
            AND status IN ('queued', 'preparing', 'starting', 'running', 'waiting')",
        "runtime_requests WHERE thread_id = ?1 AND status = 'pending'",
        "provider_threads WHERE status = 'active'
            AND json_extract(payload_json, '$.appThreadId') = ?1",
        "provider_sessions AS session
            JOIN orchestration_v2_projection_provider_session_bindings AS binding
              USING (provider_session_id)
            WHERE binding.thread_id = ?1 AND session.status <> 'stopped'",
    ];
    for from in unfinished {
        if exists(connection, from, id)? {
            return Err(Refusal::unported(
                "stopping the unfinished work of the thread it deletes",
            ));
        }
    }
    match has_cohort(connection, id)? {
        true => Err(Refusal::unported("closing the tasks this thread delegated")),
        false => Ok(()),
    }
}

/// Plans the deletion of one thread, and the cleaning up it leaves.
pub(super) fn push(
    connection: &Connection,
    plan: &mut Plan,
    command: &str,
    mut thread: Value,
    now: EpochMillis,
) -> Result<(), Refusal> {
    let id = thread::text(&thread["id"]).to_owned();
    refuse_unfinished(connection, &id)?;
    let attachments = attachments(connection, &thread)?.ok_or_else(|| {
        Refusal::unported("telling which files a thread with forks or rendered output holds")
    })?;
    let now = Value::from(to_iso(now));
    if thread["deletedAt"].is_null() {
        thread["deletedAt"] = now.clone();
    }
    thread["titleRegeneration"] = Value::Null;
    thread["updatedAt"] = now;
    plan.drafts.push(Draft {
        kind: "thread.deleted",
        thread,
        undefined: Vec::new(),
        carries: None,
    });
    let mut requests = vec![
        json!({ "type": "scheduled-tasks.cleanup" }),
        json!({ "type": "terminal.cleanup" }),
        json!({ "type": "preview.cleanup" }),
    ];
    if !attachments.is_empty() {
        requests.push(json!({ "type": "attachment.cleanup", "attachmentIds": attachments }));
    }
    requests.push(json!({ "type": "thread-content.purge" }));
    plan.effects
        .extend(requests.into_iter().map(|request| Effect {
            command: command.to_owned(),
            thread: id.clone(),
            request,
        }));
    Ok(())
}
