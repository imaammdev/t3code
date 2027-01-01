//! Keeps what a thread's folder holds after each of its turns.

use super::state;
use super::*;
use crate::vcs::checkpoints::{self as snapshots, Snapshot};

/// The checkpoint a snapshot is told as.
fn checkpoint(
    run: &Value,
    scope: &Value,
    ordinal: i64,
    snapshot: &Snapshot,
    at: &Value,
    is_own: bool,
) -> Value {
    let id = thread::text(&scope["id"]);
    json!({
        "id": ids::checkpoint(id, ordinal),
        "threadId": run["threadId"],
        "scopeId": id,
        "runId": if is_own { run["id"].clone() } else { Value::Null },
        "nodeId": run["rootNodeId"],
        "parentCheckpointId": is_own.then(|| ids::checkpoint(id, ordinal - 1)),
        "ordinalWithinScope": ordinal,
        "appRunOrdinal": is_own.then_some(ordinal),
        "ref": snapshots::checkpoint_ref(id, ordinal.unsigned_abs()),
        "status": snapshot.status,
        "files": snapshot.files,
        "capturedAt": at,
    })
}

impl Commands {
    /// Keeps what the folder held before a run, unless that is kept already.
    pub(super) fn keep_start(&self, scope: &Value, ordinal: i64) {
        let (cwd, id) = (thread::text(&scope["cwd"]), thread::text(&scope["id"]));
        let before = (ordinal - 1).max(0).unsigned_abs();
        if !snapshots::is_kept(cwd, id, before) {
            snapshots::keep(cwd, id, before);
        }
    }

    /// `checkpoint.capture`. The thread's next message may then start.
    pub(in crate::commands) fn checkpoint(
        &self,
        thread: &str,
        request: &Value,
    ) -> Result<(), String> {
        let (run_id, scope_id) = (&request["runId"], &request["scopeId"]);
        let told = |refusal| match refusal {
            Refusal::Failed(error) => error.to_string(),
            Refusal::Told { message, .. } | Refusal::Unported(message) => message,
        };
        let found = self
            .read(|connection| {
                let run = state::find(connection, "runs", run_id)?;
                let scope = state::find(connection, "checkpoint_scopes", scope_id)?;
                let also = "AND status = 'ready'";
                let kept = state::of_thread(connection, "checkpoints", thread, also)?;
                Ok(run.zip(scope).map(|(run, scope)| (run, scope, kept)))
            })
            .map_err(told)?;
        let ended = |run: &Value| {
            matches!(
                thread::text(&run["status"]),
                "completed" | "interrupted" | "cancelled" | "failed"
            )
        };
        if let Some((run, scope, kept)) = found
            && ended(&run)
            && run["checkpointId"].is_null()
        {
            let ordinal = run["ordinal"].as_i64().unwrap_or_default();
            let (cwd, id) = (thread::text(&scope["cwd"]), thread::text(&scope["id"]));
            let is_known = |ordinal: i64| {
                let id = ids::checkpoint(id, ordinal);
                kept.iter().any(|checkpoint| checkpoint["id"] == id)
            };
            let mut before = vec![0, (ordinal - 1).max(0)];
            before.dedup();
            let before: Vec<(i64, Snapshot)> = before
                .into_iter()
                .filter(|ordinal| !is_known(*ordinal))
                .map(|ordinal| (ordinal, snapshots::found(cwd, id, ordinal.unsigned_abs())))
                .collect();
            let snapshot = snapshots::keep(cwd, id, ordinal.unsigned_abs());
            let command = format!(
                "command:effect:checkpoint.capture:{}",
                thread::text(&run["id"])
            );
            self.record(Some(&command), |connection, at| {
                let mut plan = Plan::default();
                let now = state::get(connection, "runs", &run["id"])?;
                if now["activeAttemptId"] != run["activeAttemptId"] || !ended(&now) {
                    return Ok((plan, ()));
                }
                let driver = driver_of(connection, &now)?;
                let about = about_node(driver, &now, &now["rootNodeId"]);
                for (ordinal, snapshot) in &before {
                    let at_start = &run["requestedAt"];
                    let kept = checkpoint(&now, &scope, *ordinal, snapshot, at_start, false);
                    let about = without(about.clone(), "runId");
                    plan.facts
                        .push(fact("checkpoint.captured", thread, about, kept, at));
                }
                let kept = checkpoint(&now, &scope, ordinal, &snapshot, &at.into(), true);
                let native = format!("checkpoint:{}", thread::text(&kept["id"]));
                let fields = json!({
                    "id": ids::of_item("turn-item", driver, &native),
                    "status": "completed",
                    "title": null,
                    "type": "checkpoint",
                    "checkpointId": kept["id"],
                    "scopeId": kept["scopeId"],
                    "files": kept["files"],
                });
                let item = with(&signal(&now, "", at, json!({})), fields);
                let after = with(&now, json!({ "checkpointId": kept["id"] }));
                for (kind, about, payload) in [
                    ("checkpoint.captured", about.clone(), kept),
                    ("turn-item.updated", about, item),
                    ("run.updated", about_run(&now), after),
                ] {
                    plan.facts.push(fact(kind, thread, about, payload, at));
                }
                Ok((plan, ()))
            })?;
        }
        self.start_queued(thread, false)
    }

    /// Starts the message that waited longest, if the thread is at rest.
    pub(in crate::commands) fn start_queued(
        &self,
        thread: &str,
        by_user: bool,
    ) -> Result<(), String> {
        self.record(None, |connection, at| {
            Ok((dispatch::start_next(connection, thread, at, by_user)?, ()))
        })
    }
}
