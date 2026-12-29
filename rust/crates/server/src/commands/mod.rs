//! Commands a client sends to change a thread. Only `thread.visit`, which
//! records that the user saw a thread, is ported: it writes the event, the
//! receipt and the projection the original writes, with the original's SQL.

mod opens;

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Deserialize;
use serde_json::{Value, json};
use wire_rpc::Failure;

use crate::auth::{EpochMillis, from_iso, now_millis, to_iso};
use crate::contract_data::{check_payload, trimmed};
use crate::shell::{Object, Query, ReadError, run};
use crate::thread::{self, ThreadError};

const VISIT: &str = "thread.visit";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Statements {
    start_log: Query,
    logs: Query,
    drop_log: Query,
    receipt: Query,
    reserve: Query,
    settle: Query,
    append: Query,
    project: Query,
    projected: Query,
}

#[derive(Deserialize)]
struct Data {
    statements: Statements,
}

static SQL: LazyLock<Statements> = LazyLock::new(|| {
    serde_json::from_str::<Data>(contract::COMMANDS_JSON)
        .expect("contract data")
        .statements
});

/// How many runs of the event log the original remembers.
const RETAINED_LOGS: usize = 1000;

/// Why a command was not carried out, as the original names it.
enum Refusal {
    /// This server cannot carry it out, so nothing is recorded.
    Unported(String),
    Failed(ReadError),
    /// An error with a message for the user, and the cause beside it.
    Told {
        message: String,
        cause: Value,
    },
}

impl From<ReadError> for Refusal {
    fn from(error: ReadError) -> Self {
        Self::Failed(error)
    }
}

impl From<rusqlite::Error> for Refusal {
    fn from(error: rusqlite::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl Refusal {
    /// An error the original reports with only a reason for its cause.
    fn refused(command: &str, reason: String) -> Self {
        let message = format!("Failed to dispatch orchestration command {VISIT} ({command}).");
        Self::Told {
            cause: json!({
                "name": "OrchestratorDispatchError",
                "message": message,
                "cause": reason,
            }),
            message: reason,
        }
    }

    fn told(name: &str, message: String) -> Self {
        let cause = json!({ "name": name, "message": message });
        Self::Told { message, cause }
    }

    fn into_failure(self, command: &str) -> Failure {
        let (message, cause) = match self {
            Self::Unported(reason) => return Failure::Die(reason.into()),
            Self::Failed(error) => {
                eprintln!("command {command}: {error}");
                let message =
                    format!("Failed to dispatch orchestration command {VISIT} ({command}).");
                (
                    None,
                    json!({ "name": "OrchestratorDispatchError", "message": message }),
                )
            }
            Self::Told { message, cause } => (Some(message), cause),
        };
        let mut error = json!({
            "_tag": "OrchestrationV2DispatchCommandError",
            "commandId": command,
            "commandType": VISIT,
            "message": "Failed to dispatch orchestration V2 command",
        });
        if let Some(message) = message {
            error["message"] = message.clone().into();
            error["detail"] = message.into();
        }
        error["cause"] = cause;
        Failure::Fail(error)
    }
}

/// The state database, opened to write. Only the server that owns the state
/// directory may, which it shows by the lock it holds.
struct Writer {
    database: Connection,
    _owned: Connection,
}

pub struct Commands {
    state_dir: PathBuf,
    /// Opened by the first command, so a server nobody writes through never
    /// takes the directory from another.
    writer: Mutex<Option<Writer>>,
}

struct Visit<'a> {
    command: &'a str,
    thread: &'a str,
    visited_at: &'a str,
    opened: bool,
    search: &'a str,
}

impl Commands {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            writer: Mutex::new(None),
        }
    }

    /// `orchestration.dispatchCommand`.
    pub fn dispatch(&self, payload: &Value) -> Result<Value, Failure> {
        let kind = payload["type"].as_str().unwrap_or("a command with no type");
        if kind != VISIT {
            return Err(Failure::Die(
                format!("{kind} is not ported to the Rust server yet.").into(),
            ));
        }
        check_payload(VISIT, payload)?;
        let visit = Visit {
            command: trimmed(payload, &["commandId"])?,
            thread: trimmed(payload, &["threadId"])?,
            visited_at: payload["visitedAt"].as_str().unwrap_or_default(),
            opened: payload["opened"] == true,
            search: payload["searchQuery"].as_str().unwrap_or_default(),
        };
        let mut slot = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let writer = match &mut *slot {
            Some(writer) => Ok(writer),
            slot => Writer::open(&self.state_dir).map(|writer| slot.insert(writer)),
        };
        writer
            .and_then(|writer| record(&mut writer.database, &visit, now_millis()))
            .map(|sequence| json!({ "sequence": sequence }))
            .map_err(|refusal| refusal.into_failure(visit.command))
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
}

impl Writer {
    fn open(state_dir: &Path) -> Result<Self, Refusal> {
        let owned = Connection::open(state_dir.join("server-owner.sqlite"))?;
        // The original's own wait, for a launcher that looks at the lock.
        owned.busy_timeout(Duration::from_millis(250))?;
        owned
            .execute_batch("BEGIN EXCLUSIVE")
            .map_err(|error| match is_busy(&error) {
                true => Refusal::told(
                    "ServerAlreadyRunningError",
                    "Another T3 Code server is using this data directory, so this one cannot save changes."
                        .into(),
                ),
                false => error.into(),
            })?;
        let path = state_dir.join("statev2.sqlite");
        let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        database.busy_timeout(Duration::from_secs(5))?;
        database.pragma_update(None, "foreign_keys", true)?;
        database.pragma_update(None, "synchronous", "NORMAL")?;
        start_log(&mut database, now_millis())?;
        Ok(Self {
            database,
            _owned: owned,
        })
    }
}

/// Starts a run of the event log before this server's first event, so that a
/// cursor from an earlier run is good only up to here.
fn start_log(database: &mut Connection, now: EpochMillis) -> Result<(), rusqlite::Error> {
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    run(
        &transaction,
        &SQL.start_log,
        &[("now", &to_iso(now).into())],
    )?;
    let logs = run(&transaction, &SQL.logs, &[])?;
    if logs.len() > RETAINED_LOGS {
        let name = format!("event-log-run:{}", thread::text(&logs[0]["id"]));
        run(
            &transaction,
            &SQL.drop_log,
            &[("oldestLogName", &name.into())],
        )?;
    }
    transaction.commit()
}

/// Writes a receipt, or none when the command already has one.
fn write_receipt(
    connection: &Connection,
    statement: &Query,
    visit: &Visit,
    at: &Value,
    sequence: i64,
    error: Option<&str>,
) -> Result<Vec<Object>, rusqlite::Error> {
    let status = if error.is_some() {
        "rejected"
    } else {
        "accepted"
    };
    run(
        connection,
        statement,
        &[
            ("commandId", &visit.command.into()),
            ("threadId", &visit.thread.into()),
            ("acceptedAt", at),
            ("sequence", &sequence.into()),
            ("status", &status.into()),
            ("error", &error.into()),
        ],
    )
}

/// What a command that was already handled answers.
fn replay(receipt: &Object, visit: &Visit) -> Result<i64, Refusal> {
    let command = visit.command;
    let of = |key: &str| receipt[key].as_str();
    if of("aggregateKind") != Some("thread") {
        return Err(Refusal::refused(
            command,
            "Conflicting receipt is not a thread command receipt.".into(),
        ));
    }
    if of("status") == Some("rejected") {
        let detail = of("error").unwrap_or("Previously rejected.");
        return Err(Refusal::told(
            "OrchestratorCommandPreviouslyRejectedError",
            format!("Command {command} was previously rejected: {detail}"),
        ));
    }
    let handled = of("aggregateId").unwrap_or_default();
    if handled != visit.thread {
        return Err(Refusal::told(
            "OrchestratorCommandIdConflictError",
            format!(
                "Command {command} was already handled for thread {handled} and cannot be replayed for {}.",
                visit.thread
            ),
        ));
    }
    Ok(receipt["resultSequence"].as_i64().unwrap_or(0))
}

/// The thread with the visit on it, or None when the visit changes nothing.
fn plan(
    connection: &Connection,
    visit: &Visit,
    now: EpochMillis,
) -> Result<Option<(Value, bool)>, Refusal> {
    let refused = |reason: String| Refusal::refused(visit.command, reason);
    let mut thread = match thread::stored_thread(connection, visit.thread) {
        Ok(thread) => thread,
        Err(ThreadError::Read(error)) => return Err(error.into()),
        Err(ThreadError::NotFound) => {
            let error = thread::not_found(visit.thread);
            return Err(Refusal::Told {
                message: thread::text(&error["cause"]["message"]).to_owned(),
                cause: error,
            });
        }
    };
    if !thread["deletedAt"].is_null() {
        return Err(refused(format!("Thread {} is deleted.", visit.thread)));
    }
    let Some(visited) = from_iso(visit.visited_at) else {
        // JavaScript reads more forms of a time than this server does.
        if visit.visited_at.contains(|c: char| c.is_ascii_digit()) {
            return Err(Refusal::Unported(format!(
                "The Rust server cannot read the visit time {}.",
                visit.visited_at
            )));
        }
        return Err(refused(format!(
            "Thread {} visit time {} is not a valid timestamp.",
            visit.thread, visit.visited_at
        )));
    };
    let last = thread["lastVisitedAt"].as_str().and_then(from_iso);
    let moves = last.is_none_or(|last| visited > last);
    if moves {
        thread["lastVisitedAt"] = to_iso(visited).into();
    }
    if visit.opened {
        // Timed by this server's clock, so that devices with skewed ones agree.
        let pick = opens::picked_query(visit.search).ok_or_else(|| {
            Refusal::Unported("The Rust server cannot normalize this search text yet.".into())
        })?;
        thread["opens"] = opens::record(&thread["opens"], now, &pick);
    }
    Ok((moves || visit.opened).then_some((thread, visit.opened)))
}

/// Records a visit whole or not at all, and answers the event it reached.
fn record(database: &mut Connection, visit: &Visit, now: EpochMillis) -> Result<i64, Refusal> {
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = Value::from(to_iso(now));
    let command = Value::from(visit.command);
    if let [receipt] = run(&transaction, &SQL.receipt, &[("commandId", &command)])?.as_slice() {
        return replay(receipt, visit);
    }
    let sequence = match plan(&transaction, visit, now) {
        Ok(Some((thread, opened))) => {
            write_receipt(&transaction, &SQL.reserve, visit, &at, 0, None)?;
            let sequence = write_visit(&transaction, visit, &thread, opened, &at)?;
            write_receipt(&transaction, &SQL.settle, visit, &at, sequence, None)?;
            sequence
        }
        Ok(None) => {
            let sequence = thread::latest_sequence(&transaction, visit.thread)?;
            write_receipt(&transaction, &SQL.reserve, visit, &at, sequence, None)?;
            sequence
        }
        // A refusal is kept, so the same command is refused again.
        Err(Refusal::Told { message, cause }) => {
            let sequence = thread::latest_sequence(&transaction, visit.thread)?;
            write_receipt(
                &transaction,
                &SQL.reserve,
                visit,
                &at,
                sequence,
                Some(&message),
            )?;
            transaction.commit()?;
            return Err(Refusal::Told { message, cause });
        }
        Err(refusal) => return Err(refusal),
    };
    transaction.commit()?;
    Ok(sequence)
}

/// Appends the event, then the thread as it now stands.
fn write_visit(
    connection: &Connection,
    visit: &Visit,
    thread: &Value,
    opened: bool,
    at: &Value,
) -> Result<i64, Refusal> {
    let thread = thread::write("thread", thread)
        .map_err(|reason| ReadError::Document(format!("thread {}: {reason}", visit.thread)))?;
    let mut event = json!({ "lastVisitedAt": thread["lastVisitedAt"] });
    if opened {
        event["opens"] = thread["opens"].clone();
    }
    let metadata = json!({ "providerInstanceId": thread["providerInstanceId"] });
    let id = format!("event:{}", uuid::Uuid::now_v7());
    let appended = run(
        connection,
        &SQL.append,
        &[
            ("eventId", &id.into()),
            ("threadId", &visit.thread.into()),
            ("occurredAt", at),
            ("commandId", &visit.command.into()),
            ("eventPayload", &event.to_string().into()),
            ("eventMetadata", &metadata.to_string().into()),
        ],
    )?;
    let sequence = appended
        .first()
        .and_then(|row| row["sequence"].as_i64())
        .ok_or_else(|| ReadError::Document("the event log gave no sequence".into()))?;
    let column = |key: &'static str| (key, &thread[key]);
    run(
        connection,
        &SQL.project,
        &[
            ("threadId", &visit.thread.into()),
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
    let now = to_iso(now_millis()).into();
    let done = [("sequence", &sequence.into()), ("now", &now)];
    run(connection, &SQL.projected, &done)?;
    Ok(sequence)
}

#[cfg(test)]
mod tests;
