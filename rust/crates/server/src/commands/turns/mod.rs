//! Runs turns: what a command asks of them, the agent that carries them out,
//! and the work in the outbox that leads from one to the other.
//!
//! A command only writes events and leaves work. The worker takes the work up
//! and hands it to the session of the thread's provider, which writes what the
//! agent does as it happens.

mod checkpoint;
pub(super) mod control;
mod diff;
pub(super) mod dispatch;
mod finish;
mod handoff;
mod ids;
pub(super) mod ledger;
pub(super) mod prepare;
pub(super) mod queue;
mod recovery;
mod search;
mod session;
mod state;
pub(super) mod steer;
mod streaming;
#[cfg(test)]
mod tests;
mod title;
mod tools;
mod worker;

use std::collections::HashMap;

use tokio::sync::{Notify, mpsc};

use super::commit::{self, Effect, Plan};
use super::*;
use ledger::Fact;

/// The driver of the only agents this server runs.
const DRIVER: &str = "acpRegistry";
const STOPPED_BY_USER: &str = "Stopped by user";

/// The sessions that are open, and what the worker waits on.
pub(super) struct Turns {
    sessions: Mutex<HashMap<String, mpsc::UnboundedSender<session::Order>>>,
    /// Woken when there may be work in the outbox.
    pub(super) wake: Notify,
    /// Work from before is not this server's to take up.
    since: String,
}

impl Turns {
    pub(super) fn new() -> Self {
        Self {
            sessions: Mutex::default(),
            wake: Notify::new(),
            since: to_iso(now_millis()),
        }
    }

    fn sessions(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, mpsc::UnboundedSender<session::Order>>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(super) fn run_now(connection: &Connection, id: &str) -> Result<Option<Value>, Refusal> {
    state::find(connection, "runs", &id.into())
}

pub(super) fn is_at_work(connection: &Connection, thread: &str) -> Result<bool, Refusal> {
    Ok(state::runs(connection, thread)?
        .iter()
        .any(state::is_at_work))
}

/// A document with some of its fields replaced.
fn with(document: &Value, fields: Value) -> Value {
    let mut document = document.clone();
    for (name, value) in fields.as_object().into_iter().flatten() {
        document[name] = value.clone();
    }
    document
}

fn without(mut document: Value, field: &str) -> Value {
    if let Some(fields) = document.as_object_mut() {
        fields.shift_remove(field);
    }
    document
}

fn fact(kind: &'static str, thread: &str, about: Value, payload: Value, at: &str) -> Fact {
    Fact {
        kind,
        thread: thread.to_owned(),
        about,
        payload,
        at: at.to_owned(),
    }
}

/// A change to the thread itself, among those to its turns.
fn of_thread(kind: &'static str, thread: &Value, at: &str) -> Fact {
    fact(
        kind,
        thread::text(&thread["id"]),
        Value::Null,
        thread.clone(),
        at,
    )
}

/// What events about a run are filed under.
fn about_run(run: &Value) -> Value {
    json!({
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "providerInstanceId": run["providerInstanceId"],
    })
}

/// The same, for what its provider does on one of its nodes.
fn about_node(run: &Value, node: &Value) -> Value {
    json!({
        "runId": run["id"],
        "nodeId": node,
        "driver": DRIVER,
        "providerInstanceId": run["providerInstanceId"],
    })
}

/// An item that tells of a run itself, and not of something its provider did.
fn signal(run: &Value, name: &str, at: &str, fields: Value) -> Value {
    let item = json!({
        "id": ids::signal_item(thread::text(&run["id"]), name),
        "threadId": run["threadId"],
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "startedAt": at,
        "completedAt": at,
        "updatedAt": at,
    });
    with(&item, fields)
}

fn interrupt_result(run: &Value, message: &str, at: &str) -> Value {
    signal(
        run,
        "interrupt-result",
        at,
        json!({
            "parentItemId": ids::signal_item(thread::text(&run["id"]), "interrupt-request"),
            "status": "interrupted",
            "title": "Interrupted",
            "type": "run_interrupt_result",
            "message": message,
        }),
    )
}

fn effect(command: &str, thread: &str, id: Option<String>, request: Value) -> Effect {
    Effect {
        command: command.to_owned(),
        thread: thread.to_owned(),
        request,
        id,
    }
}

/// Keeps what the folder holds once a run has ended.
fn capture(run: &Value, scope: &Value) -> Effect {
    let id = thread::text(&run["id"]);
    effect(
        &format!("command:effect:checkpoint.capture:{id}"),
        thread::text(&run["threadId"]),
        Some(format!("effect:checkpoint.capture:{id}")),
        json!({ "type": "checkpoint.capture", "runId": id, "scopeId": scope }),
    )
}

impl Commands {
    /// Writes what this server itself has to say about a thread's turns, and
    /// answers what `decide` found.
    pub(super) fn record<T>(
        &self,
        command: Option<&str>,
        decide: impl FnOnce(&Connection, &str) -> Result<(Plan, T), Refusal>,
    ) -> Result<T, String> {
        let told = |refusal| match refusal {
            Refusal::Failed(error) => error.to_string(),
            Refusal::Told { message, .. } | Refusal::Unported(message) => message,
        };
        self.write(|database| {
            commit::whole(database, |connection| {
                let at = to_iso(now_millis());
                let (plan, answer) = decide(connection, &at)?;
                if plan.is_empty() {
                    return Ok((Events::new(), answer));
                }
                let (events, _) = commit::record(connection, command, &at.as_str().into(), plan)?;
                Ok((events, answer))
            })
        })
        .map_err(told)
    }

    /// The same, away from the threads that serve clients.
    async fn record_aside<T: Send + 'static>(
        self: &Arc<Self>,
        decide: impl FnOnce(&Connection, &str) -> Result<(Plan, T), Refusal> + Send + 'static,
    ) -> Result<T, String> {
        let commands = self.clone();
        tokio::task::spawn_blocking(move || commands.record(None, decide))
            .await
            .unwrap_or_else(|panic| Err(panic.to_string()))
    }

    /// Tells every worker that there may be something to do.
    pub(super) fn wake(&self) {
        self.work.notify_one();
        self.turns.wake.notify_one();
    }
}
