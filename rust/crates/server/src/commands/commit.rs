//! Writes what a command decided, whole or not at all.

use std::sync::Arc;

use super::turns::ledger::{self, Fact};
use super::*;
use crate::events::Event;

/// An event about a thread that leaves the thread as `thread`.
pub(super) struct Draft {
    pub kind: &'static str,
    pub thread: Value,
    /// Fields the original sets to `undefined`: the log leaves them out, while
    /// the item its streams send carries them as null.
    pub undefined: Vec<&'static str>,
    /// The event's metadata, where it is not just the thread's provider.
    pub about: Option<Value>,
    /// What the event carries, when that is less than the whole thread.
    pub carries: Option<Value>,
}

/// Work left for a worker. This server's carries out the cleaning up; any other
/// waits for the original, when it next runs on this database.
pub(super) struct Effect {
    /// The command it belongs to, which for a cascade is one of its own.
    pub command: String,
    pub thread: String,
    pub request: Value,
    /// Its id, when that is not made of the command and the kind of work.
    pub id: Option<String>,
}

/// Unfinished work of these threads that must no longer run.
pub(super) struct Cancel {
    pub threads: Vec<String>,
    pub kinds: &'static [&'static str],
    pub reason: String,
}

#[derive(Default)]
pub(super) struct Plan {
    pub drafts: Vec<Draft>,
    /// What happens to the turns of the thread, after what happens to it.
    pub facts: Vec<Fact>,
    pub effects: Vec<Effect>,
    pub cancel: Option<Cancel>,
    /// Whether a command that changes nothing is still accepted.
    pub may_be_empty: bool,
}

pub(super) struct Receipt<'a> {
    pub call: Call<'a>,
    pub aggregate: &'static str,
    pub at: &'a Value,
}

impl Receipt<'_> {
    /// Writes a receipt, or none when the command already has one.
    pub fn write(
        &self,
        connection: &Connection,
        statement: &Query,
        sequence: i64,
        error: Option<&str>,
    ) -> Result<(), rusqlite::Error> {
        let status = if error.is_some() {
            "rejected"
        } else {
            "accepted"
        };
        run(
            connection,
            statement,
            &[
                ("commandId", &self.call.command.into()),
                ("aggregateKind", &self.aggregate.into()),
                ("threadId", &self.call.thread.into()),
                ("commandType", &self.call.kind.into()),
                ("acceptedAt", self.at),
                ("sequence", &sequence.into()),
                ("status", &status.into()),
                ("error", &error.into()),
            ],
        )
        .map(|_| ())
    }
}

/// Why events were not written: another aggregate's command has their id.
pub(super) fn reused(command: &str, by: &str, events: usize) -> Value {
    json!({
        "name": "EventSinkWriteError",
        "message": format!("Failed to write {events} orchestration V2 event(s)."),
        "cause": format!("Command {command} was already used by a {by} command."),
    })
}

/// What a command that was already handled answers.
fn replay(receipt: &Object, call: &Call) -> Result<i64, Refusal> {
    let command = call.command;
    let of = |key: &str| receipt[key].as_str();
    if of("status") == Some("rejected") {
        let detail = of("error").unwrap_or("Previously rejected.");
        return Err(Refusal::told(
            "OrchestratorCommandPreviouslyRejectedError",
            format!("Command {command} was previously rejected: {detail}"),
        ));
    }
    let handled = of("aggregateId").unwrap_or_default();
    if handled != call.thread {
        return Err(Refusal::told(
            "OrchestratorCommandIdConflictError",
            format!(
                "Command {command} was already handled for thread {handled} and cannot be replayed for {}.",
                call.thread
            ),
        ));
    }
    Ok(receipt["resultSequence"].as_i64().unwrap_or(0))
}

/// Runs `write` in one transaction. A refusal the client is told of keeps what
/// was written, which is its receipt; any other leaves nothing.
pub(super) fn whole<T>(
    database: &mut Connection,
    write: impl FnOnce(&Connection) -> Result<T, Refusal>,
) -> Result<T, Refusal> {
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let done = write(&transaction);
    if matches!(done, Ok(_) | Err(Refusal::Told { .. })) {
        transaction.commit()?;
    }
    done
}

/// Carries out a command about a thread once, and answers the last event it
/// reached.
pub(super) fn thread_command(
    transaction: &Connection,
    call: Call,
    now: EpochMillis,
    decide: impl FnOnce(&Connection, EpochMillis) -> Result<Plan, Refusal>,
) -> Result<(Events, i64), Refusal> {
    let at = Value::from(to_iso(now));
    let bound = [("commandId", &call.command.into())];
    if let [receipt] = run(transaction, &SQL.receipt, &bound)?.as_slice() {
        if receipt["aggregateKind"] != "thread" {
            let events = decide(transaction, now)?.events();
            let why = reused(call.command, "project", events);
            let message = thread::text(&why["cause"]).to_owned();
            let cause = call.failed(why);
            return Err(Refusal::Told { message, cause });
        }
        return replay(receipt, &call).map(|sequence| (Events::new(), sequence));
    }
    let receipt = Receipt {
        call,
        aggregate: "thread",
        at: &at,
    };
    let planned =
        decide(transaction, now).and_then(|plan| match plan.events() == 0 && !plan.may_be_empty {
            true => Err(call.refused("Command produced no domain events.")),
            false => Ok(plan),
        });
    match planned {
        Ok(plan) if plan.events() == 0 => {
            let sequence = thread::latest_sequence(transaction, call.thread)?;
            receipt.write(transaction, &SQL.reserve, sequence, None)?;
            Ok((Events::new(), sequence))
        }
        Ok(plan) => write_plan(transaction, &receipt, plan),
        // A refusal is kept, so the same command is refused again.
        Err(Refusal::Told { message, cause }) => {
            let sequence = thread::latest_sequence(transaction, call.thread)?;
            receipt.write(transaction, &SQL.reserve, sequence, Some(&message))?;
            Err(Refusal::Told { message, cause })
        }
        Err(refusal) => Err(refusal),
    }
}

pub(super) fn event_id() -> Value {
    format!("event:{}", uuid::Uuid::now_v7()).into()
}

pub(super) fn sequence_of(appended: &[Object]) -> Result<i64, ReadError> {
    appended
        .first()
        .and_then(|row| row["sequence"].as_i64())
        .ok_or_else(|| ReadError::Document("the event log gave no sequence".into()))
}

impl Plan {
    fn events(&self) -> usize {
        self.drafts.len() + self.facts.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.events() == 0 && self.effects.is_empty() && self.cancel.is_none()
    }
}

pub(super) fn write_plan(
    connection: &Connection,
    receipt: &Receipt,
    plan: Plan,
) -> Result<(Events, i64), Refusal> {
    receipt.write(connection, &SQL.reserve, 0, None)?;
    let (events, sequence) = record(connection, Some(receipt.call.command), receipt.at, plan)?;
    receipt.write(connection, &SQL.settle, sequence, None)?;
    Ok((events, sequence))
}

/// Writes the events of a plan and what follows from them, for a command or
/// for the server itself.
pub(super) fn record(
    connection: &Connection,
    command: Option<&str>,
    at: &Value,
    mut plan: Plan,
) -> Result<(Events, i64), Refusal> {
    let mut events = Events::new();
    for draft in &plan.drafts {
        events.push(Arc::new(append(connection, command, at, draft)?));
    }
    events.extend(ledger::append(connection, command, &mut plan.facts)?);
    for draft in &plan.drafts {
        project(connection, draft)?;
    }
    for fact in &plan.facts {
        ledger::project(connection, fact)?;
    }
    let sequence = events.last().map_or(0, |event| event.sequence);
    let written = Value::from(to_iso(now_millis()));
    if !events.is_empty() {
        let done = [("sequence", &sequence.into()), ("now", &written)];
        run(connection, &SQL.projected, &done)?;
    }
    if let Some(cancel) = &plan.cancel {
        for thread in &cancel.threads {
            for kind in cancel.kinds {
                let binds = [
                    ("now", &written),
                    ("reason", &cancel.reason.as_str().into()),
                    ("threadId", &thread.as_str().into()),
                    ("effectType", &Value::from(*kind)),
                ];
                run(connection, &SQL.cancel_effects, &binds)?;
            }
        }
    }
    for effect in &plan.effects {
        enqueue(connection, effect, at, &written)?;
    }
    for effect in &plan.effects {
        if effect.request["type"] == "thread-content.purge" {
            let bound = [("threadId", &effect.thread.as_str().into())];
            run(connection, &SQL.mark_cleanup, &bound)?;
        }
    }
    Ok((events, sequence))
}

fn written(thread: &Value) -> Result<Value, ReadError> {
    thread::write("thread", thread).map_err(|reason| {
        ReadError::Document(format!("thread {}: {reason}", thread::text(&thread["id"])))
    })
}

impl Draft {
    /// The thread as its row and the log keep it.
    fn stored(&self) -> Result<Value, ReadError> {
        let mut thread = self.thread.clone();
        if let Some(fields) = thread.as_object_mut() {
            for field in &self.undefined {
                fields.shift_remove(*field);
            }
        }
        written(&thread)
    }

    /// The thread as a stream sends it on.
    fn sent(&self) -> Result<Value, ReadError> {
        let mut thread = self.thread.clone();
        for field in &self.undefined {
            thread[*field] = Value::Null;
        }
        written(&thread)
    }
}

pub(super) fn append(
    connection: &Connection,
    command: Option<&str>,
    at: &Value,
    draft: &Draft,
) -> Result<Event, Refusal> {
    let stored = match &draft.carries {
        Some(carried) => carried.clone(),
        None => draft.stored()?,
    };
    let thread = thread::text(&draft.thread["id"]);
    let metadata = match &draft.about {
        Some(about) => about.clone(),
        None => json!({ "providerInstanceId": draft.thread["providerInstanceId"] }),
    };
    let id = event_id();
    let appended = run(
        connection,
        &SQL.append,
        &[
            ("eventId", &id),
            ("threadId", &thread.into()),
            ("eventType", &draft.kind.into()),
            ("occurredAt", at),
            ("commandId", &command.into()),
            ("eventPayload", &stored.to_string().into()),
            ("eventMetadata", &metadata.to_string().into()),
        ],
    )?;
    let sent = match draft.carries {
        Some(_) => stored,
        None => draft.sent()?,
    };
    let sequence = sequence_of(&appended)?;
    let event = Event::thread(sequence, draft.kind, thread, (&id, at), metadata, &sent)?;
    event.ok_or_else(|| ReadError::Document(format!("no event is called {}", draft.kind)).into())
}

pub(super) fn project(connection: &Connection, draft: &Draft) -> Result<(), Refusal> {
    let thread = draft.stored()?;
    let id = &thread["id"];
    let is_settled = draft.kind == "thread.settled"
        && thread["settledOverride"] == "settled"
        && !thread["worktreePath"].is_null()
        && !thread["settledAt"].is_null();
    if is_settled {
        let bound = [("threadId", id), ("settledAt", &thread["settledAt"])];
        run(connection, &SQL.queue_script, &bound)?;
    }
    if draft.kind == "thread.metadata-updated" {
        let bound = [("threadId", id), ("worktreePath", &thread["worktreePath"])];
        run(connection, &SQL.drop_script, &bound)?;
    }
    let column = |key: &'static str| (key, &thread[key]);
    run(
        connection,
        &SQL.project,
        &[
            ("threadId", id),
            ("threadPayload", &thread.to_string().into()),
            column("projectId"),
            column("title"),
            column("providerInstanceId"),
            column("runtimeMode"),
            column("interactionMode"),
            column("activeProviderThreadId"),
            column("createdAt"),
            column("updatedAt"),
            column("archivedAt"),
            column("deletedAt"),
        ],
    )?;
    Ok(())
}

fn enqueue(
    connection: &Connection,
    effect: &Effect,
    at: &Value,
    now: &Value,
) -> Result<(), rusqlite::Error> {
    let kind = &effect.request["type"];
    let id = effect.id.clone().unwrap_or_else(|| {
        let kind = thread::text(kind);
        format!("effect:{}:{kind}", effect.command)
    });
    let binds = [
        ("effectId", &id.into()),
        ("commandId", &effect.command.as_str().into()),
        ("threadId", &effect.thread.as_str().into()),
        ("effectType", kind),
        ("effectPayload", &effect.request.to_string().into()),
        ("occurredAt", at),
        ("now", now),
    ];
    run(connection, &SQL.enqueue, &binds).map(|_| ())
}
