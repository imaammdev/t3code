//! Reads a thread from the original server's database, with the original's own
//! SQL. Ported from the parts of its `ProjectionStore.ts` that open a thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::codec;
use super::paging::{Cursor, Group, Mode, Plan, Row, Subagents, plan_groups};
use super::rules::RULES;
use super::visibility::{self, Visibility};
use crate::auth::from_iso;
use crate::shell::{Object, Param, Query, ReadError, rows};
use crate::vcs::compare_names;

static QUERIES: LazyLock<HashMap<String, Query>> =
    LazyLock::new(|| serde_json::from_str(contract::THREAD_QUERIES_JSON).expect("contract data"));

pub fn query(name: &str) -> &'static Query {
    &QUERIES[name]
}

/// Why a thread could not be read.
#[derive(Debug)]
pub enum ThreadError {
    NotFound,
    Read(ReadError),
}

impl From<rusqlite::Error> for ThreadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Read(error.into())
    }
}

impl From<ReadError> for ThreadError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

/// Runs exported queries with what has been bound so far.
#[derive(Clone)]
pub struct Reader<'a> {
    connection: &'a Connection,
    binds: HashMap<&'static str, Value>,
}

impl<'a> Reader<'a> {
    pub fn new(connection: &'a Connection, thread: &str) -> Self {
        Self {
            connection,
            binds: HashMap::from([("threadId", thread.into())]),
        }
    }

    pub fn bind(&mut self, name: &'static str, value: impl Into<Value>) -> &mut Self {
        self.binds.insert(name, value.into());
        self
    }

    /// Binds a list the way the original's queries take one, as JSON text.
    pub fn bind_list<'b>(
        &mut self,
        name: &'static str,
        ids: impl IntoIterator<Item = &'b str>,
    ) -> &mut Self {
        let ids: Vec<&str> = ids.into_iter().collect();
        self.bind(name, json!(ids).to_string())
    }

    pub fn rows(&self, name: &str) -> Result<Vec<Object>, rusqlite::Error> {
        let query = &QUERIES[name];
        let params: Vec<&Value> = query
            .params
            .iter()
            .map(|param| match param {
                Param::Value(value) => value,
                Param::Bind(bound) => self
                    .binds
                    .get(bound.as_str())
                    .unwrap_or_else(|| panic!("{name}: nothing is bound to {bound}")),
            })
            .collect();
        rows(self.connection, &query.sql, &params)
    }

    pub fn row(&self, name: &str) -> Result<Object, rusqlite::Error> {
        Ok(self.rows(name)?.into_iter().next().unwrap_or_default())
    }

    /// The stored records a query finds, as a client reads them.
    pub fn records(&self, name: &str, root: &str) -> Result<Vec<Value>, ReadError> {
        self.rows(name)?
            .iter()
            .map(|row| decoded(root, &row["payload_json"]))
            .collect()
    }

    pub fn snapshot_sequence(&self) -> Result<i64, rusqlite::Error> {
        let row = self.row("snapshotSequence")?;
        Ok(row["snapshot_sequence"].as_i64().unwrap_or(0))
    }
}

pub fn decoded(root: &str, payload: &Value) -> Result<Value, ReadError> {
    let stored = crate::shell::document(payload, root)?;
    codec::read(root, &stored)
        .map_err(|reason| ReadError::Document(format!("{root} {}: {reason}", stored["id"])))
}

/// How much of a thread to read.
#[derive(Clone, Debug, Default)]
pub struct Window {
    pub row_limit: i64,
    pub user_turn_limit: Option<i64>,
    pub defer: Option<Mode>,
    pub prune_messages: bool,
    /// Set when the thread is read as the source of a fork.
    pub required_run: Option<String>,
    pub fork_runs: Vec<String>,
    pub suppress_local: bool,
    pub anchor_item: Option<String>,
}

/// One row of the timeline. The item is a place in `Projection::items`, shared
/// with `turn_items`, so an item is shortened once wherever it is shown.
#[derive(Clone, Debug)]
pub struct Shown {
    pub visibility: &'static str,
    pub source_thread: String,
    pub source_item: String,
    pub item: usize,
    pub position: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Projection {
    pub thread: Value,
    /// Every record list but `turnItems`, by its name.
    pub records: HashMap<String, Vec<Value>>,
    pub items: Vec<Value>,
    pub turn_items: Vec<usize>,
    pub visible: Vec<Shown>,
}

pub fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

impl Projection {
    pub fn id(&self) -> &str {
        text(&self.thread["id"])
    }

    pub fn list(&self, name: &str) -> &[Value] {
        self.records.get(name).map_or(&[], Vec::as_slice)
    }

    pub fn row(&self, shown: &Shown) -> Row {
        let item = &self.items[shown.item];
        Row::of(
            shown.position,
            shown.visibility,
            &shown.source_thread,
            &shown.source_item,
            item,
        )
    }

    pub fn own_items(&self) -> impl Iterator<Item = &Value> {
        self.turn_items.iter().map(|at| &self.items[*at])
    }

    pub fn local_rows(&self) -> Vec<Shown> {
        let visible = Visibility::new(
            self.list("runs").iter(),
            self.list("attempts"),
            self.own_items(),
        );
        self.turn_items
            .iter()
            .filter(|at| visible.shows(&self.items[**at]))
            .enumerate()
            .map(|(position, at)| self.shown("local", *at, position as i64))
            .collect()
    }

    fn shown(&self, visibility: &'static str, at: usize, position: i64) -> Shown {
        let item = &self.items[at];
        Shown {
            visibility,
            source_thread: text(&item["threadId"]).to_owned(),
            source_item: text(&item["id"]).to_owned(),
            item: at,
            position,
        }
    }

    fn with_local_rows(mut self) -> Self {
        self.visible = self.local_rows();
        self
    }
}

/// The run a fork continues from. A side chat shows only its own rows.
pub fn inherited_fork(thread: &Value) -> Option<(&str, &str)> {
    let fork = &thread["forkedFrom"];
    (fork["type"] == "run" && thread["lineage"]["sideChat"] != true)
        .then(|| (text(&fork["threadId"]), text(&fork["runId"])))
}

/// The window's query, ready to run, and what the rows that stand for a fold say.
struct WindowPlan<'a> {
    reader: Reader<'a>,
    /// Which shape of the window query applies.
    shape: String,
    folds: HashMap<String, Value>,
}

fn plan_window<'a>(
    connection: &'a Connection,
    thread: &str,
    window: &Window,
) -> Result<WindowPlan<'a>, rusqlite::Error> {
    let page = &RULES.policies.page;
    let max_turn_items = page.max_turn_items.unwrap_or(page.max_items) as i64;
    let mut reader = Reader::new(connection, thread);
    let deferred = window.defer.is_some();
    let anchor = json!(window.anchor_item);
    let tail_rows = window.row_limit.max(RULES.turn_snapshot_row_limit);
    reader
        .bind("defersWork", i64::from(deferred))
        .bind("anchorItemId", anchor)
        .bind("requiredRunId", json!(window.required_run))
        .bind_list("forkRunIds", window.fork_runs.iter().map(String::as_str))
        .bind("rowLimit", window.row_limit)
        .bind("tailRows", tail_rows)
        .bind("lastTailRow", tail_rows - 1)
        .bind("userTurnLimit", json!(window.user_turn_limit))
        .bind(
            "userTurnLimitAndSpare",
            window.user_turn_limit.unwrap_or(0) + 2,
        )
        // Without folding, the sizes of runs decide nothing.
        .bind(
            "runSizesLimit",
            if deferred { max_turn_items + 1 } else { 0 },
        );
    let boundary = reader.row("anchors")?;
    let count = |key: &str| boundary[key].as_i64().unwrap_or(0);
    let can_fold = count("can_fold") == 1;
    let bounded_runs = can_fold && count("run_count") <= max_turn_items;
    reader
        .bind("boundaryOrdinal", boundary["ordinal"].clone())
        .bind("latestTurnOrdinal", boundary["latest"].clone())
        .bind(
            "seeksNonfolding",
            i64::from(can_fold && count("run_count") > 1),
        );
    let turns = window.defer == Some(Mode::Turn);
    let by = if bounded_runs { "Probe" } else { "Seek" };
    let tail = match count("item_count") > max_turn_items {
        true => {
            let kind = if turns { "Turns" } else { "Work" };
            reader.row(&format!("tail{kind}{by}"))?
        }
        false => Object::new(),
    };
    let long_turn = tail.get("long_turn").is_some_and(|long| *long == 1);
    let tail_start = tail.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
    reader
        .bind("longTurn", i64::from(long_turn))
        .bind("workStart", count("ordinal").max(tail_start));

    let plans_turns = turns && can_fold && !long_turn && window.row_limit != 0;
    let mut folds = HashMap::new();
    let mut omitted = Vec::new();
    let mut needs_work_fold = can_fold;
    if plans_turns {
        let candidates = reader.rows(&format!("foldCandidates{by}"))?;
        let completed: Vec<&str> = candidates
            .iter()
            .filter(|row| row["completed"] == 1)
            .map(|row| text(&row["run_id"]))
            .collect();
        needs_work_fold = completed.len() != candidates.len();
        if !completed.is_empty() {
            reader.bind_list("completedRunIds", completed);
            plan_turn_folds(&reader, thread, window, &mut folds, &mut omitted)?;
        }
    }
    let shape = match (needs_work_fold, plans_turns) {
        (false, _) => "",
        (true, true) => "Superseded",
        (true, false) => "Folding",
    };
    let omitting = if omitted.is_empty() { "" } else { "Omitting" };
    reader.bind_list("omittedItemIds", omitted.iter().map(String::as_str));
    Ok(WindowPlan {
        reader,
        shape: format!("{shape}{omitting}"),
        folds,
    })
}

fn fold_row(thread: &str, position: usize, row: &Object) -> Row {
    let some = |key: &str| row[key].as_str().map(str::to_owned);
    let set = |key: &str| row[key] == 1;
    let kind = text(&row["type"]).to_owned();
    Row {
        position: position as i64,
        visibility: "local".into(),
        source_thread: thread.to_owned(),
        source_item: text(&row["turn_item_id"]).to_owned(),
        unread: matches!(kind.as_str(), "dynamic_tool" | "command_execution"),
        kind,
        input_intent: some("input_intent"),
        run: some("run_id"),
        status: text(&row["status"]).to_owned(),
        has_parent: !row["parent_item_id"].is_null(),
        ordinal: row["ordinal"].as_i64(),
        run_status: Some("completed".into()),
        attempt: some("attempt_id"),
        attempt_status: some("attempt_status"),
        text: some("assistant_text").unwrap_or_default(),
        phase: some("assistant_phase")
            .filter(|phase| ["commentary", "partial_answer", "final_answer"].contains(&&**phase)),
        asynchronous: row["assistant_delivery"] == "async",
        streaming: set("assistant_streaming"),
        has_attachments: set("assistant_has_attachments"),
        question_answered: set("has_question_answer"),
        persistent_output: set("persistent_output"),
        workflow_subagent: set("is_workflow_subagent"),
        ..Row::default()
    }
}

/// Reads what folding asks of the tools at `unread`, all of the reader's thread.
pub fn read_details(
    reader: &Reader,
    rows: &mut [Row],
    unread: HashSet<usize>,
) -> Result<(), rusqlite::Error> {
    let ids = unread.iter().map(|at| rows[*at].source_item.as_str());
    let mut asked = reader.clone();
    asked.bind_list("unreadItemIds", ids);
    let details: HashMap<String, Object> = asked
        .rows("workDetails")?
        .into_iter()
        .map(|row| (text(&row["turn_item_id"]).to_owned(), row))
        .collect();
    for at in unread {
        let row = &mut rows[at];
        row.unread = false;
        if let Some(details) = details.get(&row.source_item) {
            row.tool = details["tool_name"].as_str().map(str::to_owned);
            row.prepares_workspace = details["is_workspace_preparation"] == 1;
        }
    }
    Ok(())
}

/// Finds the folds of whole completed turns, whose replies decide what stays.
fn plan_turn_folds(
    reader: &Reader,
    thread: &str,
    window: &Window,
    folds: &mut HashMap<String, Value>,
    omitted: &mut Vec<String>,
) -> Result<(), rusqlite::Error> {
    let latest = reader.row("latestStartedRun")?;
    let latest = latest.get("run_id").and_then(Value::as_str);
    let cutoff = match &window.anchor_item {
        Some(_) => reader
            .row("itemOrdinal")?
            .get("ordinal")
            .and_then(Value::as_i64),
        None => None,
    };
    let mut runs: Vec<Vec<Row>> = Vec::new();
    let mut known: HashMap<String, usize> = HashMap::new();
    for row in reader.rows("foldRows")? {
        let run = *known
            .entry(text(&row["run_id"]).to_owned())
            .or_insert_with(|| {
                runs.push(Vec::new());
                runs.len() - 1
            });
        let position = runs[run].len();
        runs[run].push(fold_row(thread, position, &row));
    }
    let nothing = HashSet::new();
    for run in &mut runs {
        // A tool's name sits in its payload, beside all it printed. The rules
        // ask for few of them, so plan without, and read those asked for.
        let groups = loop {
            let unread = RefCell::new(HashSet::new());
            let groups = plan_groups(
                run,
                &Plan {
                    mode: Mode::Turn,
                    inline_limit: RULES.inline_work_item_limit,
                    latest_started_run: latest,
                    subagents: Subagents::Normal,
                    only: None,
                    unfolded: &nothing,
                    unread: Some(&unread),
                },
            );
            let unread = unread.into_inner();
            if unread.is_empty() {
                break groups;
            }
            read_details(reader, run, unread)?;
        };
        for group in groups {
            let anchor = group.rows[0];
            let kept: Vec<usize> = group
                .rows
                .into_iter()
                .filter(|at| cutoff.is_none_or(|cutoff| run[*at].ordinal <= Some(cutoff)))
                .collect();
            if kept.len() <= RULES.inline_work_item_limit || kept[0] != anchor {
                continue;
            }
            omitted.extend(kept[1..].iter().map(|at| run[*at].source_item.clone()));
            let is = |at: &usize, kinds: &[&str]| kinds.contains(&run[*at].kind.as_str());
            let group = Group {
                deferred_turn: kept
                    .iter()
                    .any(|at| is(at, &["assistant_message", "subagent", "checkpoint"])),
                deferred_subagents: kept[1..].iter().any(|at| is(at, &["subagent"])),
                rows: kept,
            };
            folds.insert(
                run[anchor].source_item.clone(),
                group.deferred_work(run, |_| true),
            );
        }
    }
    Ok(())
}

/// Which records a read wants besides the items.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
    Everything,
    /// What decides which of a fork's source rows show.
    Timeline,
}

fn read_thread(stored: &Object) -> Result<Value, ReadError> {
    let mut thread = decoded("thread", &stored["payload_json"])?;
    if let Some(at) = stored["updated_at"].as_str().and_then(from_iso) {
        thread["updatedAt"] = crate::auth::to_iso(at).into();
    }
    Ok(thread)
}

/// A thread's own record, whether or not it is deleted.
pub fn stored_thread(connection: &Connection, thread: &str) -> Result<Value, ThreadError> {
    let row = Reader::new(connection, thread).row("thread")?;
    match row.is_empty() {
        true => Err(ThreadError::NotFound),
        false => Ok(read_thread(&row)?),
    }
}

/// The last event of a thread, or 0 when it has none.
pub fn latest_sequence(connection: &Connection, thread: &str) -> Result<i64, ReadError> {
    let row = Reader::new(connection, thread).row("latestSequence")?;
    Ok(row.values().next().and_then(Value::as_i64).unwrap_or(0))
}

/// The query for every record in one of a projection's lists.
fn whole_query(name: &str) -> String {
    match name {
        "attempts" => "allRunAttempts".into(),
        name => format!("all{}{}", name[..1].to_uppercase(), &name[1..]),
    }
}

/// Whole lists of a thread's records, by name, or one subagent of them.
pub fn records<'a>(
    connection: &Connection,
    thread: &str,
    names: impl Iterator<Item = &'a str>,
    subagent: Option<&str>,
) -> Result<Projection, ThreadError> {
    let mut reader = Reader::new(connection, thread);
    let stored = reader.rows("thread")?;
    let mut projection = Projection {
        thread: read_thread(stored.first().ok_or(ThreadError::NotFound)?)?,
        ..Projection::default()
    };
    if !projection.thread["deletedAt"].is_null() {
        return Err(ThreadError::NotFound);
    }
    reader.bind_list("subagentIds", subagent);
    for name in names {
        let query = match (name, subagent) {
            ("subagents", Some(_)) => "subagentById".into(),
            (name, _) => whole_query(name),
        };
        projection.keep(name, reader.records(&query, name)?);
    }
    Ok(projection)
}

/// A thread's own records.
fn read_own(
    connection: &Connection,
    thread: &str,
    window: Option<&Window>,
    wanted: Wanted,
) -> Result<Projection, ThreadError> {
    let mut reader = Reader::new(connection, thread);
    let stored = reader.rows("thread")?;
    let stored = stored.first().ok_or(ThreadError::NotFound)?;
    let Some(window) = window else {
        let mut projection = Projection {
            thread: read_thread(stored)?,
            ..Projection::default()
        };
        for name in &RULES.records {
            projection.keep(name, reader.records(&whole_query(name), name)?);
        }
        projection.settle_records();
        return Ok(projection);
    };

    let plan = plan_window(connection, thread, window)?;
    let mut items = Vec::new();
    for row in plan.reader.rows(&format!("window{}", plan.shape))? {
        let mut item = decoded("turnItems", &row["payload_json"])?;
        let fold = match plan.folds.get(text(&item["id"])) {
            Some(fold) => Some(fold.clone()),
            None => row_fold(thread, &row),
        };
        if let Some(fold) = fold {
            item["deferredWork"] = fold;
        }
        items.push(item);
    }
    let named = |field: &str| -> Vec<String> {
        let mut seen = HashSet::new();
        items
            .iter()
            .filter_map(|item| item[field].as_str())
            .filter(|id| seen.insert(*id))
            .map(str::to_owned)
            .collect()
    };
    for (bind, field) in [
        ("runIds", "runId"),
        ("itemNodeIds", "nodeId"),
        ("providerThreadIds", "providerThreadId"),
        ("providerTurnIds", "providerTurnId"),
        ("messageIds", "messageId"),
        ("planIds", "planId"),
        ("checkpointIds", "checkpointId"),
        ("handoffIds", "contextHandoffId"),
    ] {
        reader.bind_list(bind, named(field).iter().map(String::as_str));
    }
    reader.bind("requiredRunId", json!(window.required_run));
    let everything = wanted == Wanted::Everything;
    if everything {
        let nodes = reader.rows("windowNodeIds")?;
        reader.bind_list("nodeIds", nodes.iter().map(|row| text(&row["node_id"])));
    }
    let todo = reader.row("latestTodoList")?;
    for (bind, column) in [
        ("todoPlanId", "plan_id"),
        ("todoLastPlanId", "last_plan_id"),
        ("todoRunId", "run_id"),
        ("todoProviderThreadId", "provider_thread_id"),
    ] {
        reader.bind(bind, todo.get(column).cloned().unwrap_or_default());
    }
    let of_source = window.required_run.as_ref().map_or("", |_| "OfSource");
    let with_todo = if todo.is_empty() { "" } else { "WithTodo" };
    let mut projection = Projection {
        thread: read_thread(stored)?,
        ..Projection::default()
    };
    for name in &RULES.records {
        if name == "turnItems" || !(everything || name == "runs" || name == "attempts") {
            continue;
        }
        let query = match name.as_str() {
            "runs" => format!("windowedRuns{of_source}{with_todo}"),
            "attempts" => "windowedRunAttempts".into(),
            "messages" if window.prune_messages => continue,
            "contextTransfers" if !named("contextHandoffId").is_empty() => {
                "windowedContextTransfersShown".into()
            }
            name => format!("windowed{}{}", name[..1].to_uppercase(), &name[1..]),
        };
        let found = reader.records(&query, name)?;
        projection.keep(name, found);
    }
    if everything && window.prune_messages {
        let messages = needed_messages(&mut reader, &projection, &named("messageId"))?;
        projection.keep("messages", messages);
    }
    projection.keep("turnItems", items);
    if everything {
        projection.settle_records();
    }
    Ok(projection)
}

/// What the row standing for folded work says, when the query folded it.
fn row_fold(thread: &str, row: &Object) -> Option<Value> {
    let last = row["work_last_id"].as_str()?;
    let ordinal = row["work_last_ordinal"].as_i64()?;
    let count = row["work_item_count"].as_i64()?;
    let cursor = Cursor {
        source_thread: thread.to_owned(),
        source_item: last.to_owned(),
        position: ordinal,
        inclusive: true,
        ..Cursor::default()
    };
    Some(json!({ "cursor": cursor.encode(), "itemCount": count, "lastOrdinal": ordinal }))
}

pub fn is_live_run(run: &Value) -> bool {
    ["queued", "preparing", "starting", "running", "waiting"]
        .iter()
        .any(|status| run["status"] == *status)
}

/// The run with the highest number.
pub fn latest_run(runs: &[Value]) -> Option<&Value> {
    runs.iter().reduce(
        |latest, run| match run["ordinal"].as_i64() > latest["ordinal"].as_i64() {
            true => run,
            false => latest,
        },
    )
}

/// The messages a client needs beside the rows it is sent: those the rows and
/// runs name, the newest prompt, and the last reply of each run still at work.
fn needed_messages(
    reader: &mut Reader,
    projection: &Projection,
    shown: &[String],
) -> Result<Vec<Value>, ReadError> {
    let mut wanted: HashSet<&str> = shown.iter().map(String::as_str).collect();
    let runs = projection.list("runs");
    let mut open = Vec::new();
    let mut answered: HashSet<&str> = HashSet::new();
    for run in runs {
        wanted.insert(text(&run["userMessageId"]));
        wanted.extend(run["delegatedCompletion"]["delivery"]["messageId"].as_str());
        if is_live_run(run) {
            open.push(text(&run["id"]));
            answered.insert(text(&run["id"]));
        }
    }
    answered.extend(latest_run(runs).map(|run| text(&run["id"])));
    let tasks = projection
        .list("providerThreads")
        .iter()
        .flat_map(|thread| {
            thread["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
        });
    let others: HashSet<&str> = tasks
        .chain(projection.list("checkpoints"))
        .filter_map(|record| record["runId"].as_str())
        .collect();
    answered.extend(&others);
    let loaded: HashSet<&str> = runs.iter().map(|run| text(&run["id"])).collect();
    wanted.extend(
        projection
            .list("contextHandoffs")
            .iter()
            .filter_map(|handoff| handoff["summaryMessageId"].as_str()),
    );
    reader
        .bind_list("wantedMessageIds", wanted)
        .bind_list("otherRunIds", others.difference(&loaded).copied())
        .bind_list("openRunIds", open)
        .bind_list("answeredRunIds", answered);
    let query = match is_native_subagent(&projection.thread) {
        true => "messageBranchesNative",
        false => "messageBranches",
    };
    reader.records(query, "messages")
}

pub fn is_native_subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] == "provider"
}

impl Projection {
    fn keep(&mut self, name: &str, found: Vec<Value>) {
        if name == "turnItems" {
            self.turn_items = (0..found.len()).collect();
            self.items = found;
        } else {
            self.records.insert(name.to_owned(), found);
        }
    }

    fn settle_records(&mut self) {
        let rebuilt = self.missing_step_nodes();
        self.records
            .entry("nodes".into())
            .or_default()
            .extend(rebuilt);
        let mut ordinals: HashMap<&str, i64> = HashMap::new();
        for item in self.turn_items.iter().map(|at| &self.items[*at]) {
            if let (true, Some(message), Some(ordinal)) = (
                item["type"] == "user_message" || item["type"] == "assistant_message",
                item["messageId"].as_str(),
                item["ordinal"].as_i64(),
            ) {
                let first = ordinals.entry(message).or_insert(ordinal);
                *first = ordinal.min(*first);
            }
        }
        let mut messages = self.records.remove("messages").unwrap_or_default();
        let place = |message: &Value| {
            let ordinal = ordinals.get(text(&message["id"])).copied();
            (
                ordinal.unwrap_or(i64::MAX),
                message["createdAt"].as_str().and_then(from_iso),
            )
        };
        messages.sort_by(|a, b| {
            place(a)
                .cmp(&place(b))
                .then_with(|| compare_names(text(&a["id"]), text(&b["id"])))
        });
        self.records.insert("messages".into(), messages);
    }

    /// Retention deletes the nodes of finished steps, which say no more than
    /// their items do. Clients still follow a step's node to its attempt.
    fn missing_step_nodes(&self) -> Vec<Value> {
        let mut known: HashSet<&str> = self
            .list("nodes")
            .iter()
            .map(|node| text(&node["id"]))
            .collect();
        let mut latest: HashMap<&str, &Value> = HashMap::new();
        for attempt in self.list("attempts") {
            let other = latest.entry(text(&attempt["runId"])).or_insert(attempt);
            if other["attemptOrdinal"].as_i64() < attempt["attemptOrdinal"].as_i64() {
                *other = attempt;
            }
        }
        let mut rebuilt = Vec::new();
        for item in self.own_items() {
            let kind = text(&item["type"]);
            let (Some(node), Some(run)) = (item["nodeId"].as_str(), item["runId"].as_str()) else {
                continue;
            };
            let active = ["pending", "starting", "running", "waiting"]
                .iter()
                .any(|status| item["status"] == *status);
            let step = RULES.step_node_item_types.iter().any(|step| step == kind);
            let Some(attempt) = latest.get(run).filter(|_| step && !active) else {
                continue;
            };
            if !known.insert(node) {
                continue;
            }
            let root = &attempt["rootNodeId"];
            rebuilt.push(json!({
                "id": node,
                "threadId": item["threadId"],
                "runId": run,
                "parentNodeId": root,
                "rootNodeId": root,
                "kind": match kind {
                    "assistant_message" | "reasoning" => kind,
                    _ => "tool_call",
                },
                "status": item["status"],
                "countsForRun": false,
                "providerThreadId": item["providerThreadId"],
                "providerTurnId": item["providerTurnId"],
                "nativeItemRef": item["nativeItemRef"],
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": item["startedAt"],
                "completedAt": item["completedAt"],
            }));
        }
        rebuilt
    }
}

fn fork_marker(thread: &Value, source_thread: &str, source_run: &str) -> Value {
    let id = text(&thread["id"]);
    let created = &thread["createdAt"];
    json!({
        "id": format!("turn-item:fork:{id}"),
        "threadId": id,
        "runId": null,
        "nodeId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": "Forked from conversation",
        "startedAt": null,
        "completedAt": created,
        "updatedAt": created,
        "type": "fork",
        "source": { "type": "run", "threadId": source_thread, "runId": source_run },
        "targetThreadId": id,
    })
}

/// A thread with the rows it shows, those it inherits as a fork among them.
pub fn read_projection(
    connection: &Connection,
    thread: &str,
    seen: &HashSet<String>,
    window: Option<&Window>,
) -> Result<Projection, ThreadError> {
    let page = &RULES.policies.page;
    let own_window = window.map(|window| match window.suppress_local {
        true => Window {
            row_limit: 0,
            anchor_item: None,
            ..window.clone()
        },
        false => window.clone(),
    });
    let wanted = match window.is_some() && !seen.is_empty() {
        true => Wanted::Timeline,
        false => Wanted::Everything,
    };
    let projection = read_own(connection, thread, own_window.as_ref(), wanted)?;
    let Some((source, run)) = inherited_fork(&projection.thread)
        .map(|(source, run)| (source.to_owned(), run.to_owned()))
        .filter(|(source, _)| !seen.contains(source))
    else {
        return Ok(projection.with_local_rows());
    };
    let by_turns = window.and_then(|window| window.user_turn_limit);
    let is_user_turn = |item: &Value| Row::of(0, "local", "", "", item).is_user_turn();
    if let (Some(_), Some(own)) = (by_turns, &own_window)
        && own.row_limit > 0
        && projection.turn_items.len() as i64 >= own.row_limit
        && !projection.own_items().any(is_user_turn)
    {
        return Ok(projection.with_local_rows());
    }
    let local = projection.local_rows();
    let local_turns = local
        .iter()
        .filter(|row| is_user_turn(&projection.items[row.item]))
        .count() as i64;
    if by_turns.is_some()
        && seen.is_empty()
        && local_turns > 0
        && local.len() > page.max_turn_items.unwrap_or(page.max_items)
    {
        return Ok(projection.with_local_rows());
    }

    let mut reader = Reader::new(connection, thread);
    let runs = fork_runs(&reader)?;
    let source_window = match window {
        None => None,
        Some(window) => {
            reader
                .bind("threadId", source.as_str())
                .bind("requiredRunId", run.as_str());
            let anchor = reader.row("forkAnchor")?;
            let anchor = anchor
                .get("turn_item_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(Window {
                row_limit: window.row_limit,
                user_turn_limit: window.user_turn_limit,
                defer: window.defer,
                prune_messages: false,
                required_run: Some(run.clone()),
                fork_runs: runs.clone(),
                suppress_local: anchor.is_none(),
                anchor_item: anchor,
            })
        }
    };
    if let (Some(limit), Some(source_window)) = (by_turns, &source_window)
        && seen.is_empty()
        && local_turns >= limit.max(page.max_user_turns as i64)
    {
        // The page is full of the fork's own rows; only their places depend on
        // how many it inherits.
        let mut counted = source_window.clone();
        if counted.suppress_local {
            counted.row_limit = 0;
        }
        let plan = plan_window(connection, &source, &counted)?;
        let row = plan.reader.row(&format!("countInherited{}", plan.shape))?;
        if let Some(inherited) = row.get("inherited_rows").and_then(Value::as_i64) {
            return Ok(with_marker(
                projection,
                Vec::new(),
                local,
                &source,
                &run,
                inherited,
            ));
        }
    }
    let source_window = source_window.map(|mut window| {
        if window.user_turn_limit.is_some() && window.row_limit > 0 && local_turns > 0 {
            window.row_limit = window
                .row_limit
                .max(RULES.turn_snapshot_row_limit - local.len() as i64);
        }
        window
    });
    let mut seen = seen.clone();
    seen.insert(thread.to_owned());
    let from = read_projection(connection, &source, &seen, source_window.as_ref())?;
    let mut projection = projection;
    let inherited = visibility::inherited(&from, &run, &runs)
        .into_iter()
        .map(|shown| {
            projection.items.push(from.items[shown.item].clone());
            Shown {
                visibility: "inherited",
                item: projection.items.len() - 1,
                ..shown
            }
        })
        .collect();
    Ok(with_marker(projection, inherited, local, &source, &run, 0))
}

pub fn fork_runs(reader: &Reader) -> Result<Vec<String>, ThreadError> {
    let row = reader.row("forkRunIds")?;
    match row.get("run_ids") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(list) => serde_json::from_str(text(list))
            .map_err(|error| ReadError::Document(format!("a fork's runs: {error}")).into()),
    }
}

/// Puts the inherited rows, then the line that says where the fork began, before
/// the thread's own.
pub fn with_marker(
    mut projection: Projection,
    inherited: Vec<Shown>,
    local: Vec<Shown>,
    source: &str,
    run: &str,
    offset: i64,
) -> Projection {
    let marker = fork_marker(&projection.thread, source, run);
    let mut rows = inherited;
    rows.push(Shown {
        visibility: "synthetic",
        source_thread: source.to_owned(),
        source_item: text(&marker["id"]).to_owned(),
        item: projection.items.len(),
        position: 0,
    });
    projection.items.push(marker);
    rows.extend(local);
    for (position, row) in rows.iter_mut().enumerate() {
        row.position = position as i64 + offset;
    }
    projection.visible = rows;
    projection
}

/// The prompt of a turn so long that the window starts after it.
pub struct DetachedPrompt {
    pub item: Value,
    pub has_earlier: bool,
}

pub struct Snapshot {
    pub projection: Projection,
    pub sequence: i64,
    pub detached_prompt: Option<DetachedPrompt>,
}

fn detached_prompt(
    connection: &Connection,
    projection: &Projection,
) -> Result<Option<DetachedPrompt>, ThreadError> {
    let Some(first) = projection.visible.first() else {
        return Ok(None);
    };
    if inherited_fork(&projection.thread).is_some()
        || projection
            .visible
            .iter()
            .any(|row| row.visibility != "local" || projection.row(row).is_user_turn())
    {
        return Ok(None);
    }
    let mut reader = Reader::new(connection, projection.id());
    let ordinal = projection.items[first.item]["ordinal"].clone();
    let row = reader.bind("firstOrdinal", ordinal).row("detachedPrompt")?;
    if row.is_empty() || row["crosses_turn"] == 1 || row["payload_json"].is_null() {
        return Ok(None);
    }
    Ok(Some(DetachedPrompt {
        item: decoded("turnItems", &row["payload_json"])?,
        has_earlier: row["has_earlier"] == 1,
    }))
}

/// The newest part of a thread, bounded by the window.
pub fn snapshot_window(
    connection: &Connection,
    thread: &str,
    window: &Window,
    detach_prompt: bool,
) -> Result<Snapshot, ThreadError> {
    let mut projection = read_projection(connection, thread, &HashSet::new(), Some(window))?;
    if !projection.thread["deletedAt"].is_null() {
        return Err(ThreadError::NotFound);
    }
    let detached_prompt = match detach_prompt {
        true => detached_prompt(connection, &projection)?,
        false => None,
    };
    let reader = Reader::new(connection, thread);
    // An open question outlives its turn's window: a client reads it from its row.
    let retained: HashSet<String> = projection
        .own_items()
        .map(|item| text(&item["id"]).to_owned())
        .collect();
    let mut added = false;
    for card in reader.records("pendingCards", "turnItems")? {
        if !retained.contains(text(&card["id"])) {
            projection.turn_items.push(projection.items.len());
            projection.items.push(card);
            added = true;
        }
    }
    if added {
        let items = &projection.items;
        projection.turn_items.sort_by(|a, b| {
            let (a, b) = (&items[*a], &items[*b]);
            a["ordinal"]
                .as_i64()
                .cmp(&b["ordinal"].as_i64())
                .then_with(|| compare_names(text(&a["id"]), text(&b["id"])))
        });
    }
    Ok(Snapshot {
        sequence: reader.snapshot_sequence()?,
        projection,
        detached_prompt,
    })
}

/// All of a thread.
pub fn snapshot(connection: &Connection, thread: &str) -> Result<Snapshot, ThreadError> {
    let projection = read_projection(connection, thread, &HashSet::new(), None)?;
    if !projection.thread["deletedAt"].is_null() {
        return Err(ThreadError::NotFound);
    }
    Ok(Snapshot {
        sequence: Reader::new(connection, thread).snapshot_sequence()?,
        projection,
        detached_prompt: None,
    })
}
