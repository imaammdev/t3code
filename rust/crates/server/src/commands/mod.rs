//! Commands a client sends to change threads and projects.
//!
//! Each is decided from the rows as they are, then written whole or not at all
//! in one transaction: its events, the projection, its receipt and the work it
//! leaves for the outbox, with the original's SQL. The streams hear of it once
//! it is committed.

mod cleanup;
mod commit;
mod delete;
pub mod managed;
mod opens;
mod projects;
mod threads;
mod turns;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Deserialize;
use serde_json::{Value, json};
use wire_rpc::Failure;

use crate::auth::{EpochMillis, now_millis, to_iso};
use crate::contract_data::{check_payload, js_trim};
use crate::events::Events;
use crate::identities::Identities;
use crate::live::Hub;
use crate::ownership::{NotOwned, Ownership};
use crate::settings::{Settings, SettingsStore};
use crate::shell::{Object, Query, ReadError, run};
use crate::thread::{self, ThreadError};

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
    queue_script: Query,
    drop_script: Query,
    enqueue: Query,
    mark_cleanup: Query,
    cancel_effects: Query,
    find_project: Query,
    upsert_project: Query,
    append_project: Query,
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
#[derive(Debug)]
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

/// Which command, for its receipt and for what is said when it is refused.
#[derive(Clone, Copy)]
struct Call<'a> {
    command: &'a str,
    kind: &'a str,
    /// The thread it names, which its receipt is kept under.
    thread: &'a str,
}

impl Call<'_> {
    fn failed_message(&self) -> String {
        let Self { command, kind, .. } = self;
        format!("Failed to dispatch orchestration command {kind} ({command}).")
    }

    fn failed(&self, why: Value) -> Value {
        json!({
            "name": "OrchestratorDispatchError",
            "message": self.failed_message(),
            "cause": why,
        })
    }

    /// An error the original reports with only a reason for its cause.
    fn refused(&self, reason: impl Into<String>) -> Refusal {
        let message = reason.into();
        let cause = self.failed(message.as_str().into());
        Refusal::Told { message, cause }
    }

    /// The same, about the thread the command names.
    fn refused_thread(&self, reason: &str) -> Refusal {
        self.refused(format!("Thread {} {reason}", self.thread))
    }

    fn into_failure(self, refusal: Refusal) -> Failure {
        let (message, cause) = match refusal {
            Refusal::Unported(reason) => return Failure::Die(reason.into()),
            Refusal::Failed(error) => {
                eprintln!("command {}: {error}", self.command);
                let cause = json!({
                    "name": "OrchestratorDispatchError",
                    "message": self.failed_message(),
                });
                (None, cause)
            }
            Refusal::Told { message, cause } => (Some(message), cause),
        };
        let mut error = json!({
            "_tag": "OrchestrationV2DispatchCommandError",
            "commandId": self.command,
            "commandType": self.kind,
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

impl Refusal {
    fn told(name: &str, message: String) -> Self {
        let cause = json!({ "name": name, "message": message });
        Self::Told { message, cause }
    }

    fn unported(what: impl Into<String>) -> Self {
        Self::Unported(format!(
            "The Rust server cannot do this yet: {}.",
            what.into()
        ))
    }

    fn of_thread(thread: &str, error: ThreadError) -> Self {
        match error {
            ThreadError::Read(error) => error.into(),
            ThreadError::NotFound => {
                let error = thread::not_found(thread);
                Self::Told {
                    message: thread::text(&error["cause"]["message"]).to_owned(),
                    cause: error,
                }
            }
        }
    }
}

/// The state database, opened to write. Only the server that owns the state
/// directory may, which it shows by the lock it holds.
struct Writer {
    database: Connection,
}

pub struct Commands {
    state_dir: PathBuf,
    owner: Arc<Ownership>,
    settings: Arc<SettingsStore>,
    hub: Arc<Hub>,
    identities: Arc<Identities>,
    scratch: managed::ScratchRoot,
    projects: projects::Projects,
    writer: Mutex<Option<Writer>>,
    /// Woken after a command, which may have left work to carry out.
    work: tokio::sync::Notify,
    turns: turns::Turns,
}

/// Reads a command as its contract declares it, with what surrounds its texts
/// trimmed. One this server does not know is refused by name.
fn read_command(payload: &Value) -> Result<Value, Failure> {
    let kind = payload["type"].as_str().unwrap_or("a command with no type");
    let root = format!("command:{kind}");
    if !thread::is_record(&root) {
        let reason = format!("{kind} is not ported to the Rust server yet.");
        return Err(Failure::Die(reason.into()));
    }
    check_payload(kind, payload)?;
    thread::read_record(&root, payload).map_err(|reason| Failure::Die(misfit(&reason).into()))
}

/// Says what does not fit in the original's words: the problem, then where.
fn misfit(reason: &str) -> String {
    let mut path = String::new();
    let mut rest = reason;
    while let Some((name, after)) = rest.strip_prefix("in ").and_then(|at| at.split_once(": ")) {
        path.push_str(&format!("[{name:?}]"));
        rest = after;
    }
    let problem = match rest {
        "a blank string" => "Expected a non-blank string",
        problem => problem,
    };
    match path.is_empty() {
        true => problem.to_owned(),
        false => format!("{problem}\n  at {path}"),
    }
}

/// Whether a command's message signs a provider account out, which takes the
/// permission to manage providers. With attachments it is an ordinary message.
pub fn signs_out(payload: &Value) -> bool {
    let is_bare = |attachments: &Value| attachments.as_array().is_some_and(Vec::is_empty);
    let text = match payload["type"].as_str() {
        Some("message.dispatch" | "queued-run.edit") if is_bare(&payload["attachments"]) => {
            &payload["text"]
        }
        Some("delegated_task.request") => &payload["task"],
        _ => return false,
    };
    js_trim(thread::text(text)).to_lowercase() == "/logout"
}

impl Commands {
    pub fn new(
        state_dir: &Path,
        owner: Arc<Ownership>,
        settings: Arc<SettingsStore>,
        hub: Arc<Hub>,
        identities: Arc<Identities>,
    ) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            owner,
            settings,
            hub,
            identities,
            projects: projects::Projects::default(),
            scratch: managed::ScratchRoot::of(state_dir),
            writer: Mutex::new(None),
            work: tokio::sync::Notify::new(),
            turns: turns::Turns::new(),
        }
    }

    /// Takes the state directory and starts this run's event log, so that the
    /// cursors handed out from now on belong to it. Without it the server
    /// still reads, and each command tries again.
    pub fn open(&self) -> Result<(), String> {
        self.write(|_| Ok((Events::new(), ())))
            .map_err(|refusal| match refusal {
                Refusal::Failed(error) => error.to_string(),
                Refusal::Told { message, .. } | Refusal::Unported(message) => message,
            })
    }

    /// Runs `write` alone, then tells the streams of the events it committed.
    fn write<T>(
        &self,
        write: impl FnOnce(&mut Connection) -> Result<(Events, T), Refusal>,
    ) -> Result<T, Refusal> {
        let mut slot = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let writer = match &mut *slot {
            Some(writer) => writer,
            slot => slot.insert(Writer::open(&self.state_dir, &self.owner)?),
        };
        let (events, answer) = write(&mut writer.database)?;
        // Still holding the writer, so that commits are told in order.
        if !events.is_empty() {
            self.hub.publish(&events);
            self.wake();
        }
        Ok(answer)
    }

    /// Reads with the writer, so that nothing changes meanwhile.
    fn read<T>(&self, read: impl FnOnce(&Connection) -> Result<T, Refusal>) -> Result<T, Refusal> {
        self.write(|database| Ok((Events::new(), read(database)?)))
    }

    fn settings(&self) -> Settings {
        self.settings.get_or_careful()
    }

    /// `orchestration.dispatchCommand`.
    pub fn dispatch(&self, payload: &Value) -> Result<Value, Failure> {
        if thread::text(&payload["type"]).starts_with("project.") {
            return Err(Failure::Die(
                format!("Expected a thread command, got {}", payload["type"]).into(),
            ));
        }
        let payload = read_command(payload)?;
        let call = Call {
            command: thread::text(&payload["commandId"]),
            kind: thread::text(&payload["type"]),
            thread: thread::text(&payload["threadId"]),
        };
        self.write(|database| {
            commit::whole(database, |connection| {
                commit::thread_command(connection, call, now_millis(), |connection, now| {
                    threads::decide(connection, call, &payload, now, || self.settings())
                })
            })
        })
        .map(|sequence| {
            if call.kind == "queue.resume"
                && let Err(reason) = self.start_queued(call.thread, true)
            {
                eprintln!("starting the next message: {reason}");
            }
            json!({ "sequence": sequence })
        })
        .map_err(|refusal| call.into_failure(refusal))
    }

    /// `projects.mutate`.
    pub fn mutate_project(self: &Arc<Self>, payload: &Value) -> Result<Value, Failure> {
        let payload = read_command(payload)?;
        projects::mutate(self, &payload)
    }
}

impl From<NotOwned> for Refusal {
    fn from(error: NotOwned) -> Self {
        let message = error.to_string();
        match error {
            NotOwned::AnotherServer => Self::told("ServerAlreadyRunningError", message),
            NotOwned::Database(error) => error.into(),
        }
    }
}

impl Writer {
    fn open(state_dir: &Path, owner: &Ownership) -> Result<Self, Refusal> {
        owner.take()?;
        let path = state_dir.join("statev2.sqlite");
        let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        database.busy_timeout(Duration::from_secs(5))?;
        database.pragma_update(None, "foreign_keys", true)?;
        database.pragma_update(None, "synchronous", "NORMAL")?;
        start_log(&mut database, now_millis())?;
        cleanup::requeue(&database, now_millis())?;
        Ok(Self { database })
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

#[cfg(test)]
mod tests;
