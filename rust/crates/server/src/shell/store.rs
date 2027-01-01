//! Reads the shell's rows from the original server's database.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params_from_iter};
use serde::Deserialize;
use serde_json::{Value, json};

use super::changes::Changed;
use super::thread::Rows;
use super::{CONTRACT, Cursor, Object, Trims, thread, trim};
use crate::auth::now_millis;
use crate::events::pruned_through;
use crate::identities::Identities;

#[derive(Debug)]
pub enum ReadError {
    Database(rusqlite::Error),
    /// A stored document this server cannot read, and why.
    Document(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "the state database could not be read: {error}"),
            Self::Document(reason) => write!(f, "a stored row could not be read: {reason}"),
        }
    }
}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct Query {
    pub sql: String,
    pub params: Vec<Param>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Param {
    /// Filled in by name when the query runs.
    Bind(String),
    /// A constant the original always binds here.
    Value(Value),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Queries {
    threads: Query,
    family_threads: Query,
    archived_threads: Query,
    forks: Query,
    fork_runs: Query,
    item_counts: Query,
    provider_threads: Query,
    pending_items: Query,
    pending_items_with_running: Query,
    index: Query,
    projects: Query,
    /// Pages and counts of settled threads, by how the query is narrowed.
    #[serde(flatten)]
    older: HashMap<String, Query>,
}

/// Which threads to read.
#[derive(Clone, Copy)]
enum Which<'a> {
    Active,
    /// Active ones among these ids.
    Among(&'a Value),
    /// Active ones that share a root with this one.
    FamilyOf(&'a str),
    Archived,
}

static QUERIES: LazyLock<Queries> =
    LazyLock::new(|| serde_json::from_str(contract::SHELL_QUERIES_JSON).expect("contract data"));

/// Narrows the original's thread query to some threads, as its own option does.
static THREADS_BY_ID: LazyLock<String> = LazyLock::new(|| {
    let order = "ORDER BY t.updated_at ASC, t.thread_id ASC";
    let at = QUERIES.threads.sql.rfind(order).expect("the query's order");
    let mut sql = QUERIES.threads.sql.clone();
    sql.insert_str(
        at,
        "AND t.thread_id IN (SELECT value FROM json_each(?))\n            ",
    );
    sql
});

fn bound(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::String(text) => SqlValue::Text(text.clone()),
        Value::Bool(flag) => SqlValue::Integer((*flag).into()),
        Value::Number(number) => match number.as_i64() {
            Some(whole) => SqlValue::Integer(whole),
            None => SqlValue::Real(number.as_f64().unwrap_or(f64::NAN)),
        },
        other => SqlValue::Text(other.to_string()),
    }
}

pub(crate) fn rows(
    connection: &Connection,
    sql: &str,
    params: &[&Value],
) -> Result<Vec<Object>, rusqlite::Error> {
    let mut statement = connection.prepare_cached(sql)?;
    let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let mut found = statement.query(params_from_iter(params.iter().map(|value| bound(value))))?;
    let mut rows = Vec::new();
    while let Some(row) = found.next()? {
        let mut object = Object::new();
        for (index, column) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Integer(number) => number.into(),
                ValueRef::Real(number) => number.into(),
                ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
                ValueRef::Null | ValueRef::Blob(_) => Value::Null,
            };
            object.insert(column.clone(), value);
        }
        rows.push(object);
    }
    Ok(rows)
}

pub(crate) fn run(
    connection: &Connection,
    query: &Query,
    binds: &[(&str, &Value)],
) -> Result<Vec<Object>, rusqlite::Error> {
    let params: Vec<&Value> = query
        .params
        .iter()
        .map(|param| match param {
            Param::Value(value) => value,
            Param::Bind(name) => {
                binds
                    .iter()
                    .find(|(bound, _)| bound == name)
                    .unwrap_or_else(|| panic!("nothing is bound to {name}"))
                    .1
            }
        })
        .collect();
    rows(connection, &query.sql, &params)
}

/// Opens a database this server only reads. SQLite cannot open one in WAL mode
/// read-only once its last user closed it, because reading needs a shared
/// memory file created beside it. So it may create that, but not write rows.
pub fn open_to_read(path: &Path) -> Result<Connection, rusqlite::Error> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.pragma_update(None, "query_only", true)?;
    Ok(connection)
}

pub struct ShellStore {
    path: PathBuf,
    /// Opened on first use and kept, so a server started before its database
    /// exists still finds it. Never writes.
    connection: Mutex<Option<Connection>>,
    pub identities: Arc<Identities>,
}

/// Projects, and the folders whose repository git has told.
#[derive(Default)]
pub(crate) struct Projects {
    pub rows: Vec<Value>,
    pub resolved: Vec<String>,
}

impl ShellStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("statev2.sqlite"),
            connection: Mutex::new(None),
            identities: Arc::default(),
        }
    }

    /// Runs `read` in one transaction, so everything it reads agrees.
    pub(crate) fn read<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        let mut slot = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let connection = match &mut *slot {
            Some(connection) => connection,
            slot => {
                let connection = open_to_read(&self.path)?;
                connection.busy_timeout(std::time::Duration::from_secs(5))?;
                slot.insert(connection)
            }
        };
        let transaction = connection.transaction()?;
        read(&transaction)
    }

    /// The project as clients read it, with the repository known so far.
    pub(crate) fn project(&self, row: &Object) -> Result<Value, ReadError> {
        let mut shell = project_shell(row)?;
        let root = row["workspaceRoot"].as_str().unwrap_or_default();
        shell["repositoryIdentity"] = self.identities.available(root).identity;
        Ok(shell)
    }

    fn projects(&self, rows: &[Object]) -> Result<Projects, ReadError> {
        let mut projects = Projects::default();
        for row in rows {
            let mut shell = project_shell(row)?;
            let root = row["workspaceRoot"].as_str().unwrap_or_default();
            let known = self.identities.available(root);
            shell["repositoryIdentity"] = known.identity;
            if known.resolved {
                projects.resolved.push(root.to_owned());
            }
            projects.rows.push(shell);
        }
        Ok(projects)
    }

    /// Every active project by its row, without its repository.
    pub(crate) fn project_rows(&self) -> Result<Vec<Value>, ReadError> {
        let rows = self.read(|connection| Ok(run(connection, &QUERIES.projects, &[])?))?;
        rows.iter().map(project_shell).collect()
    }

    /// Every active project, as a snapshot without threads.
    pub(super) fn only_projects(&self, sequence: i64) -> Result<(Object, Vec<String>), ReadError> {
        let rows = self.read(|connection| Ok(run(connection, &QUERIES.projects, &[])?))?;
        let projects = self.projects(&rows)?;
        Ok((snapshot_of(sequence, projects.rows), projects.resolved))
    }

    /// The projects in folders whose repository was just told.
    pub(super) fn projects_of(
        &self,
        identities: &HashMap<String, Value>,
    ) -> Result<Object, ReadError> {
        let (rows, sequence) = self.read(|connection| {
            let rows = run(connection, &QUERIES.projects, &[])?;
            Ok((rows, latest_sequence(connection)?))
        })?;
        let mut projects = Vec::new();
        for row in &rows {
            let root = row["workspaceRoot"].as_str().unwrap_or_default();
            if let Some(identity) = identities.get(root) {
                let mut shell = project_shell(row)?;
                shell["repositoryIdentity"] = identity.clone();
                projects.push(shell);
            }
        }
        Ok(snapshot_of(sequence, projects))
    }

    /// What decides whether a client at `cursor` can go on from there.
    pub(super) fn resume_facts(&self, cursor: &Cursor) -> Result<ResumeFacts, ReadError> {
        self.read(|connection| {
            Ok(ResumeFacts {
                head: latest_sequence(connection)?,
                holds_cursor: holds_cursor(connection, cursor)?,
                pruned_through: pruned_through(connection)?,
            })
        })
    }

    /// The size of the events a replay would read.
    pub(super) fn replay_bytes(&self, after: i64, through: i64) -> Result<i64, ReadError> {
        self.read(|connection| {
            let range = [
                ("afterSequence", &after.into()),
                ("throughSequence", &through.into()),
            ];
            let stats = run(connection, crate::thread::query("shellReplayStats"), &range)?;
            Ok(stats[0]["rawPayloadBytes"].as_i64().unwrap_or(0))
        })
    }

    pub(super) fn replay_rows(&self, after: i64, through: i64) -> Result<Vec<Object>, ReadError> {
        self.read(|connection| {
            let query = crate::thread::query("shellReplayEvents");
            let mut all = Vec::new();
            let mut after = after;
            // The query reads a page at a time.
            loop {
                let range = [
                    ("afterSequence", &after.into()),
                    ("throughSequence", &through.into()),
                ];
                let page = run(connection, query, &range)?;
                let Some(last) = page.last() else {
                    return Ok(all);
                };
                after = last["sequence"].as_i64().unwrap_or(through);
                all.extend(page);
            }
        })
    }

    pub(super) fn active_subagents(&self) -> Result<HashSet<String>, ReadError> {
        self.read(|connection| {
            Ok(run(connection, &QUERIES.index, &[])?
                .iter()
                .filter(|row| row["relationship_to_parent"] == "subagent")
                .filter_map(|row| row["thread_id"].as_str().map(str::to_owned))
                .collect())
        })
    }

    pub(super) fn newest_log(&self) -> Result<Option<String>, ReadError> {
        self.read(|connection| Ok(newest_log(connection)?))
    }

    /// The rows of what changed, as they are now.
    pub(super) fn current(&self, changed: &[Changed]) -> Result<Current, ReadError> {
        let ids = |project: bool| -> Vec<&str> {
            let changed = changed.iter().filter(|change| change.project == project);
            changed.map(|change| change.id.as_str()).collect()
        };
        let (threads, projects) = (ids(false), ids(true));
        let (rows, archived, projects) = self.read(|connection| {
            let rows = match threads.is_empty() {
                true => Rows::default(),
                false => read_threads(connection, Which::Among(&json!(threads)))?,
            };
            let archived = match rows.threads.len() == threads.len() {
                true => Vec::new(),
                false => archived_among(connection, &json!(threads))?,
            };
            let projects = match projects.is_empty() {
                true => Vec::new(),
                false => run(connection, &QUERIES.projects, &[])?
                    .into_iter()
                    .filter(|row| projects.iter().any(|id| row["projectId"] == *id))
                    .collect(),
            };
            Ok((rows, archived, projects))
        })?;
        let of = |id: &Value| id.as_str().unwrap_or_default().to_owned();
        Ok(Current {
            threads: thread::shells(rows)?
                .into_iter()
                .map(|shell| (of(&shell["id"]), shell))
                .collect(),
            archived: archived.into_iter().collect(),
            projects: projects
                .iter()
                .map(|row| self.project(row).map(|shell| (of(&shell["id"]), shell)))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Every active thread and project, less what `trims` leaves out.
    pub fn snapshot(&self, trims: Trims) -> Result<Object, ReadError> {
        Ok(self.snapshot_and_resolved(trims)?.0)
    }

    /// The same, with the folders whose repository git has told.
    pub(super) fn snapshot_and_resolved(
        &self,
        trims: Trims,
    ) -> Result<(Object, Vec<String>), ReadError> {
        let (selection, rows, projects, sequence, log) = self.read(|connection| {
            let selection = if trims.idle_subagents || trims.older_settled {
                let index = run(connection, &QUERIES.index, &[])?;
                Some(trim::select(&index, trims))
            } else {
                None
            };
            let ids = selection.as_ref().map(|selection| json!(selection.ids));
            Ok((
                selection,
                read_threads(connection, ids.as_ref().map_or(Which::Active, Which::Among))?,
                run(connection, &QUERIES.projects, &[])?,
                latest_sequence(connection)?,
                newest_log(connection)?,
            ))
        })?;
        let mut threads = thread::shells(rows)?;
        let older_settled = selection
            .map(|selection| selection.trim(&mut threads, trims, sequence, now_millis()))
            .unwrap_or_default();
        let projects = self.projects(&projects)?;

        let mut snapshot = Object::new();
        snapshot.insert("schemaVersion".into(), CONTRACT.schema_version.clone());
        snapshot.insert("snapshotSequence".into(), sequence.into());
        snapshot.insert(
            "threads".into(),
            threads.into_iter().map(Value::Object).collect(),
        );
        snapshot.insert("archivedThreads".into(), json!([]));
        if let Some(log) = log {
            snapshot.insert("eventLogId".into(), log.into());
        }
        snapshot.insert("projects".into(), projects.rows.into());
        if let Some(older_settled) = older_settled {
            snapshot.insert("olderSettled".into(), older_settled);
        }
        Ok((snapshot, projects.resolved))
    }

    /// The active threads that share a root with one of them.
    pub fn family(&self, member: &str) -> Result<Object, ReadError> {
        let (rows, sequence) = self.read(|connection| {
            let rows = read_threads(connection, Which::FamilyOf(member))?;
            Ok((rows, latest_sequence(connection)?))
        })?;
        Ok(listing(sequence, thread::shells(rows)?))
    }

    /// Threads with a run under way. Archiving one does not stop its run.
    pub fn working(&self) -> Result<Vec<Object>, ReadError> {
        let (active, archived) = self.read(|connection| {
            Ok((
                read_threads(connection, Which::Active)?,
                read_threads(connection, Which::Archived)?,
            ))
        })?;
        let mut threads = thread::shells(active)?;
        threads.extend(thread::shells(archived)?);
        threads.retain(|thread| {
            (thread.get("activityRunStatus")).is_some_and(|status| !status.is_null())
        });
        Ok(threads)
    }

    /// Every archived thread, with the projects.
    pub fn archive(&self) -> Result<Object, ReadError> {
        let (rows, projects, sequence) = self.read(|connection| {
            Ok((
                read_threads(connection, Which::Archived)?,
                run(connection, &QUERIES.projects, &[])?,
                latest_sequence(connection)?,
            ))
        })?;
        let mut archive = Object::new();
        archive.insert("schemaVersion".into(), CONTRACT.schema_version.clone());
        archive.insert("snapshotSequence".into(), sequence.into());
        archive.insert("projects".into(), self.projects(&projects)?.rows.into());
        let threads = thread::shells(rows)?;
        archive.insert(
            "threads".into(),
            threads.into_iter().map(Value::Object).collect(),
        );
        Ok(archive)
    }

    /// Settled threads the shell left out, or only how many each project has.
    pub fn older_settled(&self, payload: &Value) -> Result<Object, ReadError> {
        let before = &payload["before"];
        let counting = payload["limit"] == 0;
        let projects = payload["projectIds"].as_array();
        let name = format!(
            "older{}{}{}",
            if counting { "Counts" } else { "Threads" },
            if before["threadId"].is_null() {
                "Below"
            } else {
                "After"
            },
            if projects.is_some() { "InProjects" } else { "" },
        );
        let query = &QUERIES.older[&name];
        let mut params = Vec::new();
        for param in &query.params {
            match param {
                Param::Value(value) => params.push(value),
                Param::Bind(name) => match name.as_str() {
                    "projectId" => params.extend(projects.into_iter().flatten()),
                    "settledBefore" => params.push(&before["settledAt"]),
                    "threadAfter" => params.push(&before["threadId"]),
                    "limit" => params.push(&payload["limit"]),
                    name => panic!("nothing is bound to {name}"),
                },
            }
        }
        let sql = match projects {
            Some(projects) => with_placeholders(&query.sql, projects.len()),
            None => query.sql.clone(),
        };
        let (found, threads, sequence) = self.read(|connection| {
            let found = rows(connection, &sql, &params)?;
            let threads = match counting || found.is_empty() {
                true => Rows::default(),
                false => {
                    let ids = found.iter().map(|row| row["thread_id"].clone()).collect();
                    read_threads(connection, Which::Among(&ids))?
                }
            };
            Ok((found, threads, latest_sequence(connection)?))
        })?;
        let mut threads = thread::shells(threads)?;
        threads.sort_by_key(|thread| {
            found
                .iter()
                .position(|row| row["thread_id"] == thread["id"])
        });
        let counts: Vec<Value> = found
            .iter()
            .filter(|_| counting)
            .map(|row| json!({ "projectId": row["project_id"], "count": row["count"] }))
            .collect();
        let mut page = listing(sequence, threads);
        page.insert("counts".into(), counts.into());
        Ok(page)
    }
}

/// What a resuming client's cursor is checked against.
pub(super) struct ResumeFacts {
    pub head: i64,
    pub holds_cursor: bool,
    pub pruned_through: i64,
}

/// Rows read again after a change. A thread in neither list is gone.
pub(super) struct Current {
    pub threads: HashMap<String, Object>,
    pub archived: HashSet<String>,
    pub projects: HashMap<String, Value>,
}

fn archived_among(connection: &Connection, ids: &Value) -> Result<Vec<String>, rusqlite::Error> {
    connection
        .prepare_cached(
            "SELECT thread_id FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND archived_at IS NOT NULL
               AND thread_id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([ids.to_string()], |row| row.get(0))?
        .collect()
}

fn listing(sequence: i64, threads: Vec<Object>) -> Object {
    let mut listing = Object::new();
    listing.insert("snapshotSequence".into(), sequence.into());
    listing.insert(
        "threads".into(),
        threads.into_iter().map(Value::Object).collect(),
    );
    listing
}

/// Widens a query exported with one id in its list to take `count` of them.
pub(crate) fn with_placeholders(sql: &str, count: usize) -> String {
    let places = vec!["?"; count].join(",");
    sql.replacen("IN (?)", &format!("IN ({places})"), 1)
}

pub(crate) fn text_list(rows: &[Object], column: &str) -> Value {
    json!(
        rows.iter()
            .filter_map(|row| row[column].as_str())
            .collect::<Vec<_>>()
    )
    .to_string()
    .into()
}

/// The shell row of one thread, archived or not.
pub(crate) fn thread_shell(connection: &Connection, id: &str) -> Result<Option<Object>, ReadError> {
    for which in [Which::Among(&json!([id])), Which::Archived] {
        let shells = thread::shells(read_threads(connection, which)?)?;
        let found = shells.into_iter().find(|shell| shell["id"] == id);
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

fn read_threads(connection: &Connection, which: Which) -> Result<Rows, ReadError> {
    let threads = match which {
        Which::Active => run(connection, &QUERIES.threads, &[])?,
        Which::Archived => run(connection, &QUERIES.archived_threads, &[])?,
        Which::FamilyOf(member) => {
            let member = Value::from(member);
            run(
                connection,
                &QUERIES.family_threads,
                &[("memberId", &member)],
            )?
        }
        Which::Among(ids) => {
            let ids = Value::from(ids.to_string());
            let constants = QUERIES.threads.params.iter().map(|param| match param {
                Param::Value(value) => value,
                Param::Bind(name) => panic!("nothing is bound to {name}"),
            });
            let params: Vec<&Value> = constants.chain([&ids]).collect();
            rows(connection, &THREADS_BY_ID, &params)?
        }
    };
    if threads.is_empty() {
        return Ok(Rows::default());
    }
    let ids = text_list(&threads, "thread_id");
    let where_threads: (&str, &Value) = ("threadIds", &ids);

    let inheriting: Vec<Object> = threads
        .iter()
        .filter(|row| row["inherits_history"] == 1)
        .cloned()
        .collect();
    let forks = if inheriting.is_empty() {
        Vec::new()
    } else {
        let forks = text_list(&inheriting, "thread_id");
        run(connection, &QUERIES.forks, &[("forkIds", &forks)])?
    };
    // Siblings share one range read, through the last run any of them inherits.
    let mut limits = Object::new();
    for fork in &forks {
        if let (Some(source), Some(ordinal)) = (
            fork["source_thread_id"].as_str(),
            fork["source_ordinal"].as_i64(),
        ) {
            let known = limits.get(source).and_then(Value::as_i64).unwrap_or(0);
            limits.insert(source.to_owned(), known.max(ordinal).into());
        }
    }
    let fork_runs = if forks.is_empty() {
        Vec::new()
    } else {
        let limits = Value::from(Value::Object(limits).to_string());
        run(connection, &QUERIES.fork_runs, &[("sourceLimits", &limits)])?
    };

    let running: Vec<Object> = threads
        .iter()
        .filter(|row| row["active_run_status"] == "running")
        .cloned()
        .collect();
    let pending_items = if running.is_empty() {
        run(connection, &QUERIES.pending_items, &[where_threads])?
    } else {
        let runs = text_list(&running, "active_run_id");
        run(
            connection,
            &QUERIES.pending_items_with_running,
            &[where_threads, ("activeRunIds", &runs)],
        )?
    };
    Ok(Rows {
        item_counts: run(connection, &QUERIES.item_counts, &[where_threads])?,
        provider_threads: run(connection, &QUERIES.provider_threads, &[where_threads])?,
        threads,
        forks,
        fork_runs,
        pending_items,
    })
}

fn snapshot_of(sequence: i64, projects: Vec<Value>) -> Object {
    let mut snapshot = Object::new();
    snapshot.insert("schemaVersion".into(), CONTRACT.schema_version.clone());
    snapshot.insert("snapshotSequence".into(), sequence.into());
    snapshot.insert("projects".into(), projects.into());
    snapshot.insert("threads".into(), json!([]));
    snapshot.insert("archivedThreads".into(), json!([]));
    snapshot
}

/// The newest event a shell can show.
pub(crate) fn latest_sequence(connection: &Connection) -> Result<i64, rusqlite::Error> {
    connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
           INDEXED BY idx_orchestration_events_application_high_water
         WHERE aggregate_kind = 'project'
           OR (application_event_version = 2 AND aggregate_kind = 'thread')",
        [],
        |row| row.get(0),
    )
}

const LOG_PREFIX: &str = "event-log-run:";

pub(crate) fn newest_log(connection: &Connection) -> Result<Option<String>, rusqlite::Error> {
    connection
        .query_row(
            "SELECT substr(projection_name, length(?1) + 1)
             FROM orchestration_v2_projection_metadata
             WHERE substr(projection_name, 1, length(?1)) = ?1
             ORDER BY rowid DESC LIMIT 1",
            [LOG_PREFIX],
            |row| row.get(0),
        )
        .optional()
}

/// Whether the log holds what the cursor's reader saw. A database restored
/// from a backup does not hold a cursor taken after it. The run a cursor names
/// ends where the next run began.
pub(crate) fn holds_cursor(
    connection: &Connection,
    cursor: &Cursor,
) -> Result<bool, rusqlite::Error> {
    let Some(id) = &cursor.event_log_id else {
        return Ok(true);
    };
    let run: Option<Option<i64>> = connection
        .query_row(
            "SELECT (
               SELECT next.last_sequence FROM orchestration_v2_projection_metadata next
               WHERE next.rowid > run.rowid
                 AND substr(next.projection_name, 1, length(?1)) = ?1
               ORDER BY next.rowid LIMIT 1
             )
             FROM orchestration_v2_projection_metadata run WHERE run.projection_name = ?1 || ?2",
            [LOG_PREFIX, id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match run {
        None => false,
        Some(None) => true,
        Some(Some(end)) => cursor.sequence <= end,
    })
}

pub(crate) fn project_shell(row: &Object) -> Result<Value, ReadError> {
    let parsed = |column: &str| match &row[column] {
        Value::String(text) => serde_json::from_str::<Value>(text).map_err(|error| {
            ReadError::Document(format!("{column} of project {}: {error}", row["projectId"]))
        }),
        _ => Ok(Value::Null),
    };
    let mut shell = Object::new();
    for field in CONTRACT.project_fields.keys() {
        let value = match field.as_str() {
            "id" => row["projectId"].clone(),
            // Git tells this, not the row.
            "repositoryIdentity" => Value::Null,
            "hasCustomTitle" | "autoPull" => (row[field] == 1).into(),
            "defaultModelSelection" => thread::model_selection(&parsed(field)?),
            "projectIcon" => project_icon(parsed(field)?),
            "scripts" | "trackedFolders" => parsed(field)?,
            _ => row[field].clone(),
        };
        shell.insert(field.clone(), value);
    }
    Ok(shell.into())
}

/// Monograms were once stored as a named icon with a text beside it.
fn project_icon(icon: Value) -> Value {
    if icon["kind"] != "lucide" {
        return icon;
    }
    match icon.get("monogramText").or_else(|| icon.get("monogram")) {
        Some(text) => json!({ "kind": "monogram", "text": text, "color": icon["color"] }),
        None => icon,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_exported_query_names_what_it_binds() {
        let query = |query: &Query| (query.sql.matches('?').count(), query.params.len());
        for one in [
            &QUERIES.threads,
            &QUERIES.forks,
            &QUERIES.fork_runs,
            &QUERIES.item_counts,
            &QUERIES.provider_threads,
            &QUERIES.pending_items,
            &QUERIES.pending_items_with_running,
            &QUERIES.index,
            &QUERIES.projects,
        ] {
            let (marks, params) = query(one);
            assert_eq!(marks, params, "{}", one.sql);
        }
        assert!(THREADS_BY_ID.contains("t.archived_at IS NULL"));
    }

    #[test]
    fn an_old_monogram_icon_reads_as_a_monogram() {
        let old = json!({ "kind": "lucide", "name": "box", "color": "red", "monogram": "T3" });
        assert_eq!(
            project_icon(old),
            json!({ "kind": "monogram", "text": "T3", "color": "red" })
        );
        let named = json!({ "kind": "lucide", "name": "box", "color": "red" });
        assert_eq!(project_icon(named.clone()), named);
    }
}
