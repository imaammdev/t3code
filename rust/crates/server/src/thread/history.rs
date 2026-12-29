//! One page of a thread's older history, ported from `readThreadHistoryPage` in
//! the original's `ProjectionStore.ts`. The page is picked from every row's few
//! facts, so only the rows it holds are read whole.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use serde_json::{Value, json};

use super::bounded::{Bodies, bytes, encode_row, frame_bytes};
use super::codec;
use super::paging::{
    Cursor, FoldRun, Mode, Page, Plan, Prefix, Row, Subagents, cursor_end, deferred_page,
    fold_candidates, missing_interrupt_requests, older_policy, plan_groups, select,
};
use super::rules::{Policy, RULES};
use super::store::{
    Projection, Reader, Shown, ThreadError, decoded, fork_runs, inherited_fork, read_details, text,
    with_marker,
};
use super::stream::{Accepts, intern_page};
use super::{visibility, wire};
use crate::shell::{Object, ReadError};

/// What of the history a client asks for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Request<'a> {
    pub through: Option<&'a str>,
    pub conversation: bool,
    /// Loads the rows a fold stands for.
    pub work: bool,
    pub defer: Option<Mode>,
    /// The client can show a gap between the page and what it already holds.
    pub detach: bool,
    pub from_start: bool,
}

/// How one read differs from the request it serves.
struct Read<'a> {
    cursor: Cursor,
    through: Option<&'a str>,
    /// The entry that is never folded away.
    retained: Option<&'a str>,
    conversation: bool,
    work: bool,
    defer: Option<Mode>,
    inline_limit: usize,
    policy: Option<Policy>,
}

fn stale() -> ThreadError {
    ReadError::Document("the cursor names no row of this history".into()).into()
}

/// A thread's rows in order, each with the few facts paging reads of it.
struct Timeline {
    projection: Projection,
    rows: Vec<Row>,
}

fn keep_newer<'a>(known: &mut &'a Value, attempt: &'a Value) {
    if known["attemptOrdinal"].as_i64() < attempt["attemptOrdinal"].as_i64() {
        *known = attempt;
    }
}

/// Reads the facts of a thread's own items into bare items, for the rules that
/// decide which rows show.
fn read_index(
    connection: &Connection,
    thread: &str,
    seen: &HashSet<String>,
) -> Result<Projection, ThreadError> {
    let mut reader = Reader::new(connection, thread);
    let stored = reader.rows("thread")?;
    let stored = stored.first().ok_or(ThreadError::NotFound)?;
    let runs: Vec<Value> = objects(reader.rows("timelineRuns")?);
    let attempts: Vec<Value> = objects(reader.rows("timelineAttempts")?);
    let packed = reader.row("timelineItems")?;
    let packed: Vec<Vec<Value>> = serde_json::from_str(text(&packed["items"]))
        .map_err(|error| ReadError::Document(format!("timeline items: {error}")))?;

    let told = ["error", "user_message", "assistant_message"];
    let ids: Vec<&Value> = packed
        .iter()
        .filter(|row| told.iter().any(|kind| row[4] == *kind))
        .map(|row| &row[0])
        .collect();
    reader.bind("rowIds", json!(ids).to_string());
    let facts: HashMap<i64, Object> = reader
        .rows("timelineMeta")?
        .into_iter()
        .filter_map(|row| Some((row["rowid"].as_i64()?, row)))
        .collect();
    reader.bind_list("nodeIds", packed.iter().filter_map(|row| row[3].as_str()));
    let roots: HashMap<String, String> = reader
        .rows("nodeRoots")?
        .iter()
        .filter_map(|row| {
            Some((
                row["node_id"].as_str()?.into(),
                row["root_node_id"].as_str()?.into(),
            ))
        })
        .collect();

    let statuses: HashMap<&str, &Value> = runs
        .iter()
        .map(|run| (text(&run["id"]), &run["status"]))
        .collect();
    let mut by_root: HashMap<(&str, &str), &Value> = HashMap::new();
    let mut latest: HashMap<&str, &Value> = HashMap::new();
    for attempt in &attempts {
        let run = text(&attempt["runId"]);
        let root = text(&attempt["rootNodeId"]);
        by_root
            .entry((run, root))
            .and_modify(|known| keep_newer(known, attempt))
            .or_insert(attempt);
        latest
            .entry(run)
            .and_modify(|known| keep_newer(known, attempt))
            .or_insert(attempt);
    }

    let mut items = Vec::with_capacity(packed.len());
    for row in &packed {
        let [rowid, id, run, node, kind, status, ordinal, persistent] = row.as_slice() else {
            return Err(ReadError::Document("a timeline item is misshapen".into()).into());
        };
        let mut item = json!({
            "rowid": rowid,
            "id": id,
            "threadId": thread,
            "runId": run,
            "nodeId": node,
            "type": kind,
            "status": status,
            "ordinal": ordinal,
            "persistent": persistent,
        });
        for (key, column) in [
            ("parentItemId", "parent_item_id"),
            ("inputIntent", "input_intent"),
            ("createdBy", "created_by"),
            ("messageId", "message_id"),
        ] {
            let fact = rowid.as_i64().and_then(|rowid| facts.get(&rowid));
            if let Some(fact) = fact
                .map(|fact| &fact[column])
                .filter(|fact| !fact.is_null())
            {
                item[key] = fact.clone();
            }
        }
        if let Some(run) = run.as_str() {
            if let Some(status) = statuses.get(run) {
                item["runStatus"] = (*status).clone();
            }
            let attempt = node.as_str().and_then(|node| {
                let root = roots.get(node);
                let known = by_root.get(&(run, root.map_or(node, String::as_str)));
                // Retention deletes a finished step's node; its run's attempt stands in.
                let is_step = RULES.step_node_item_types.iter().any(|step| kind == step);
                known.or_else(|| latest.get(run).filter(|_| root.is_none() && is_step))
            });
            if let Some(attempt) = attempt {
                item["attemptId"] = attempt["id"].clone();
                item["attemptStatus"] = attempt["status"].clone();
            }
        }
        items.push(item);
    }

    let mut projection = Projection {
        thread: decoded("thread", &stored["payload_json"])?,
        turn_items: (0..items.len()).collect(),
        items,
        ..Projection::default()
    };
    projection.records.insert("runs".into(), runs);
    projection.records.insert("attempts".into(), attempts);
    let local = projection.local_rows();
    let fork = inherited_fork(&projection.thread)
        .map(|(source, run)| (source.to_owned(), run.to_owned()))
        .filter(|(source, _)| !seen.contains(source));
    let Some((source, run)) = fork else {
        projection.visible = local;
        return Ok(projection);
    };
    let members = fork_runs(&reader)?;
    let mut seen = seen.clone();
    seen.insert(thread.to_owned());
    let from = read_index(connection, &source, &seen)?;
    let inherited = visibility::inherited(&from, &run, &members)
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

fn objects(rows: Vec<Object>) -> Vec<Value> {
    rows.into_iter().map(Value::Object).collect()
}

impl Timeline {
    fn read(connection: &Connection, thread: &str) -> Result<Self, ThreadError> {
        let projection = read_index(connection, thread, &HashSet::new())?;
        if !projection.thread["deletedAt"].is_null() {
            return Err(ThreadError::NotFound);
        }
        let some = |value: &Value| value.as_str().map(str::to_owned);
        let rows = projection
            .visible
            .iter()
            .map(|shown| {
                let item = &projection.items[shown.item];
                Row {
                    run_status: some(&item["runStatus"]),
                    attempt: some(&item["attemptId"]),
                    attempt_status: some(&item["attemptStatus"]),
                    persistent_output: item["persistent"] == 1,
                    unread: item["type"] == "dynamic_tool" || item["type"] == "command_execution",
                    ..projection.row(shown)
                }
            })
            .collect();
        Ok(Self { projection, rows })
    }

    fn rowid(&self, at: usize) -> &Value {
        &self.projection.items[self.projection.visible[at].item]["rowid"]
    }

    /// The rows as the queries that read them whole take them.
    fn sources(&self, places: &[usize]) -> String {
        let wanted: Vec<Value> = places
            .iter()
            .filter(|at| !self.rowid(**at).is_null())
            .map(|at| {
                let row = &self.rows[*at];
                json!({ "threadId": row.source_thread, "id": row.source_item, "rowid": self.rowid(*at) })
            })
            .collect();
        json!(wanted).to_string()
    }

    /// The rows whole, as a client is sent them.
    fn materialize(
        &self,
        reader: &Reader,
        places: &[usize],
        folds: &HashMap<usize, Value>,
    ) -> Result<Vec<Value>, ThreadError> {
        if places.is_empty() {
            return Ok(Vec::new());
        }
        let mut reader = reader.clone();
        let stored = reader
            .bind("sources", self.sources(places))
            .rows("historyItems")?;
        let stored: HashMap<(&str, &str), &Value> = stored
            .iter()
            .map(|row| {
                let id = (text(&row["thread_id"]), text(&row["turn_item_id"]));
                (id, &row["payload_json"])
            })
            .collect();
        places
            .iter()
            .map(|at| {
                let row = &self.rows[*at];
                // A fork's marker is made, not stored, and a fork of the fork inherits it.
                let mut item = match self.rowid(*at).is_null() {
                    true => self.projection.items[self.projection.visible[*at].item].clone(),
                    false => {
                        let id = (row.source_thread.as_str(), row.source_item.as_str());
                        let payload = stored.get(&id).ok_or_else(stale)?;
                        decoded("turnItems", payload)?
                    }
                };
                if let Some(fold) = folds.get(at) {
                    item["deferredWork"] = fold.clone();
                }
                wire::project_item(&mut item);
                Ok(item)
            })
            .collect()
    }

    /// Reads the replies of `runs` and the tools that decide how they fold.
    fn hydrate(
        &self,
        reader: &Reader,
        rows: &mut [Row],
        runs: &[FoldRun],
    ) -> Result<(), ThreadError> {
        if runs.is_empty() {
            return Ok(());
        }
        let wanted: Vec<Value> = runs
            .iter()
            .map(|(thread, run)| json!({ "threadId": thread, "id": run }))
            .collect();
        let mut reader = reader.clone();
        let replies = reader
            .bind("runs", json!(wanted).to_string())
            .rows("foldMeta")?;
        let replies: HashMap<(&str, &str), &Object> = replies
            .iter()
            .map(|row| ((text(&row["thread_id"]), text(&row["turn_item_id"])), row))
            .collect();
        let active: HashSet<(&str, &str)> = runs
            .iter()
            .map(|(thread, run)| (thread.as_str(), run.as_str()))
            .collect();
        let mut candidates = Vec::new();
        for (at, row) in rows.iter_mut().enumerate() {
            let Some(run) = row.run.as_deref() else {
                continue;
            };
            if !active.contains(&(row.source_thread.as_str(), run)) {
                continue;
            }
            candidates.push(at);
            let id = (row.source_thread.as_str(), row.source_item.as_str());
            if let Some(reply) = replies.get(&id) {
                let set = |key: &str| reply[key] == 1;
                let phase = reply["assistant_phase"].as_str().filter(|phase| {
                    ["commentary", "partial_answer", "final_answer"].contains(phase)
                });
                row.text = text(&reply["assistant_text"]).to_owned();
                row.phase = phase.map(str::to_owned);
                row.asynchronous = reply["assistant_delivery"] == "async";
                row.streaming = set("assistant_streaming");
                row.has_attachments = set("assistant_has_attachments");
                row.workflow_subagent = set("is_workflow_subagent");
                row.question_answered = set("has_question_answer");
            }
        }
        let nothing = HashSet::new();
        let mut planned: Vec<Row> = candidates.iter().map(|at| rows[*at].clone()).collect();
        loop {
            let unread = RefCell::new(HashSet::new());
            plan_groups(
                &planned,
                &Plan {
                    mode: Mode::Turn,
                    inline_limit: RULES.inline_work_item_limit,
                    latest_started_run: None,
                    subagents: Subagents::Normal,
                    only: None,
                    unfolded: &nothing,
                    unread: Some(&unread),
                },
            );
            let mut by_thread: HashMap<String, HashSet<usize>> = HashMap::new();
            for at in unread.into_inner() {
                let thread = planned[at].source_thread.clone();
                by_thread.entry(thread).or_default().insert(at);
            }
            if by_thread.is_empty() {
                break;
            }
            for (thread, unread) in by_thread {
                read_details(reader.bind("threadId", thread), &mut planned, unread)?;
            }
        }
        for (at, row) in candidates.into_iter().zip(planned) {
            rows[at] = row;
        }
        Ok(())
    }
}

/// The rows a page is picked from, once folding has left some out.
struct Selection {
    policy: Policy,
    /// Places in the timeline.
    places: Vec<usize>,
    folds: HashMap<usize, Value>,
    page: Page,
}

fn choose(
    timeline: &Timeline,
    reader: &Reader,
    read: &Read,
    sequence: i64,
) -> Result<Selection, ThreadError> {
    let mut rows = timeline.rows.clone();
    let turn_work = read.work && read.cursor.deferred_turn;
    if turn_work {
        restore_undone_run(&mut rows, read.through);
    }
    let older = RULES.policies.older;
    if read.work {
        if let Some(anchor) = rows
            .iter()
            .find(|row| Some(row.source_item.as_str()) == read.through)
            .filter(|row| turn_work && row.run_status.as_deref() == Some("completed"))
            && let Some(run) = anchor.run.clone()
        {
            let run = (anchor.source_thread.clone(), run);
            timeline.hydrate(reader, &mut rows, &[run])?;
        }
        let places = deferred_page(&rows, &read.cursor, read.through, None).ok_or_else(stale)?;
        let picked: Vec<Row> = places.iter().map(|at| rows[*at].clone()).collect();
        let subagents = turn_work.then_some(read.cursor.deferred_subagents != Some(false));
        let none = Prefix::default();
        let page = select(
            &picked,
            picked.len(),
            sequence,
            &older,
            |_| 0,
            subagents,
            &none,
        );
        return Ok(Selection {
            policy: older,
            places,
            folds: HashMap::new(),
            page,
        });
    }

    let mut unfolded = HashSet::new();
    if read.defer.is_some() && read.inline_limit == RULES.inline_work_item_limit {
        let threads: HashSet<&str> = rows.iter().map(|row| row.source_thread.as_str()).collect();
        let mut reader = reader.clone();
        let runs = reader
            .bind_list("threadIds", threads)
            .rows("oversizedRuns")?;
        unfolded.extend(runs.iter().map(|row| text(&row["run_key"]).to_owned()));
    }
    let policy = read
        .policy
        .unwrap_or_else(|| older_policy(&rows, &read.cursor, read.through));
    let end = cursor_end(&rows, &read.cursor);
    let mut omitted = HashSet::new();
    let mut folds = HashMap::new();
    if let Some(mode) = read.defer {
        let turn = mode == Mode::Turn;
        let mut only = HashSet::new();
        let mut latest = None;
        if turn {
            let row = reader.row("latestStartedRun")?;
            latest = row.get("run_id").and_then(Value::as_str).map(str::to_owned);
            let limit = read.inline_limit;
            let runs = fold_candidates(&rows, end, &policy, limit, read.retained, &unfolded);
            timeline.hydrate(reader, &mut rows, &runs)?;
            only.extend(runs);
        }
        let groups = plan_groups(
            &rows,
            &Plan {
                mode,
                inline_limit: read.inline_limit,
                latest_started_run: latest.as_deref(),
                subagents: Subagents::Normal,
                only: Some(&only),
                unfolded: &unfolded,
                unread: None,
            },
        );
        for group in groups {
            let hidden = |at: usize| !rows[at].is_named(read.retained);
            omitted.extend(group.rows[1..].iter().copied().filter(|at| hidden(*at)));
            folds.insert(group.rows[0], group.deferred_work(&rows, hidden));
        }
    }
    // Folding can hide the cursor's row. The page then ends at the first one kept.
    let places: Vec<usize> = (0..rows.len()).filter(|at| !omitted.contains(at)).collect();
    let end = places
        .iter()
        .position(|at| *at >= end)
        .unwrap_or(places.len());
    let kept: Vec<Row> = places.iter().map(|at| rows[*at].clone()).collect();
    let page = select(
        &kept,
        end,
        sequence,
        &policy,
        |_| 0,
        None,
        &Prefix::default(),
    );
    Ok(Selection {
        policy,
        places,
        folds,
        page,
    })
}

/// Undoing a run of a fork's source leaves it in the fork. Only a completed run
/// has a fold to open, so it is planned as one again.
fn restore_undone_run(rows: &mut [Row], through: Option<&str>) {
    let anchor = rows
        .iter()
        .find(|row| Some(row.source_item.as_str()) == through)
        .filter(|row| {
            row.visibility == "inherited" && row.run_status.as_deref() == Some("rolled_back")
        })
        .and_then(|row| Some((row.source_thread.clone(), row.run.clone()?)));
    let Some((thread, run)) = anchor else {
        return;
    };
    for row in rows {
        if row.visibility == "inherited"
            && row.source_thread == thread
            && row.run.as_deref() == Some(&run)
        {
            row.run_status = Some("completed".into());
        }
    }
}

/// What reading the page's rows costs, beside the rows as they are sent.
#[derive(Default)]
struct Sizes {
    rows: HashMap<(String, String), usize>,
    subagents: HashMap<String, usize>,
    messages: HashMap<String, usize>,
}

fn size(row: &Object, column: &str) -> usize {
    row[column].as_u64().unwrap_or(0) as usize
}

/// The newest rows that fit the page's size, whole, and what each costs. The
/// first that does not fit is kept, so the page knows that more follow.
fn load(
    timeline: &Timeline,
    reader: &Reader,
    places: &[usize],
    folds: &HashMap<usize, Value>,
    most: usize,
    with_messages: bool,
) -> Result<(Vec<Value>, Vec<usize>), ThreadError> {
    if places.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let thread = timeline.projection.id();
    let message_of = |at: usize| -> Option<String> {
        let row = &timeline.rows[at];
        (with_messages && row.kind == "assistant_message" && row.source_thread == thread)
            .then(|| row.message.clone())?
    };
    let mut sized = reader.clone();
    let mut sizes = Sizes::default();
    let mut subagent_of: HashMap<(String, String), String> = HashMap::new();
    for row in sized
        .bind("sources", timeline.sources(places))
        .rows("historySizes")?
    {
        let id = (
            text(&row["thread_id"]).to_owned(),
            text(&row["turn_item_id"]).to_owned(),
        );
        sizes.rows.insert(id.clone(), size(&row, "bytes"));
        if let Some(subagent) = row["subagent_id"].as_str() {
            sizes
                .subagents
                .insert(subagent.into(), size(&row, "subagent_bytes"));
            subagent_of.insert(id, subagent.into());
        }
    }
    let messages: Vec<String> = places.iter().filter_map(|at| message_of(*at)).collect();
    if !messages.is_empty() {
        let ids = messages.iter().map(String::as_str);
        for row in sized
            .bind_list("messageIds", ids)
            .rows("historyMessageSizes")?
        {
            let id = text(&row["message_id"]).to_owned();
            sizes.messages.insert(id, size(&row, "bytes"));
        }
    }

    // A record that several rows show is counted once.
    let extra = |at: usize, seen: &mut HashSet<String>| -> usize {
        let row = &timeline.rows[at];
        let id = (row.source_thread.clone(), row.source_item.clone());
        let mut cost = 0;
        if let Some(message) = message_of(at) {
            let bytes = sizes.messages.get(&message).copied().unwrap_or(0);
            cost += if seen.insert(message) { bytes } else { 0 };
        }
        if let Some(subagent) = subagent_of.get(&id) {
            let bytes = sizes.subagents.get(subagent).copied().unwrap_or(0);
            cost += if seen.insert(subagent.clone()) {
                bytes
            } else {
                0
            };
        }
        cost
    };
    let (mut read, mut sent) = (HashSet::new(), HashSet::new());
    let (mut items, mut costs) = (Vec::new(), Vec::new());
    let (mut spent, mut full, mut end) = (0, false, places.len());
    while end > 0 && !full {
        let left = most.saturating_sub(spent);
        let (mut start, mut stored) = (end, 0);
        while start > 0 {
            let row = &timeline.rows[places[start - 1]];
            let id = (row.source_thread.clone(), row.source_item.clone());
            let before = read.clone();
            let bytes =
                sizes.rows.get(&id).copied().unwrap_or(0) + extra(places[start - 1], &mut read);
            if start < end && stored + bytes > left {
                read = before;
                break;
            }
            stored += bytes;
            start -= 1;
        }
        let batch = timeline.materialize(reader, &places[start..end], folds)?;
        for (at, item) in places[start..end].iter().zip(batch).rev() {
            let mut row = timeline.rows[*at].clone();
            row.position = items.len() as i64;
            let cost = frame_bytes(&row) + bytes(&item) + extra(*at, &mut sent);
            spent += cost;
            full = !items.is_empty() && spent > most;
            items.push(item);
            costs.push(cost);
            if full {
                break;
            }
        }
        end = start;
    }
    items.reverse();
    costs.reverse();
    Ok((items, costs))
}

/// A page before it is written out.
struct Loaded {
    sequence: i64,
    rows: Vec<(Shown, Value)>,
    next_cursor: Option<String>,
    has_earlier_user_message: bool,
    deferred_turn: bool,
    detached: bool,
    subagents: Vec<Value>,
    messages: Vec<Value>,
}

fn read_page(connection: &Connection, thread: &str, read: &Read) -> Result<Loaded, ThreadError> {
    let timeline = Timeline::read(connection, thread)?;
    let mut reader = Reader::new(connection, thread);
    let row = reader.row("historySequence")?;
    let sequence = row["sequence"].as_i64().unwrap_or(0);
    let Selection {
        policy,
        places,
        folds,
        page,
    } = choose(&timeline, &reader, read, sequence)?;
    let turn_work = read.work && read.cursor.deferred_turn;
    let picked = &places[page.start..page.end];
    let rows = &timeline.rows;
    let end = picked.last().map_or(0, |at| at + 1);
    let has_user_turns = read.conversation && rows[..end].iter().any(Row::is_user_turn);
    let candidates: Vec<usize> = picked
        .iter()
        .copied()
        .filter(|at| !has_user_turns || rows[*at].is_conversation())
        .collect();
    let most = policy.max_encoded_bytes;
    let (items, costs) = load(&timeline, &reader, &candidates, &folds, most, turn_work)?;
    let loaded = &candidates[candidates.len() - items.len()..];
    let prefix = match loaded.first().or(picked.first()) {
        Some(first) if !read.work => Prefix::of(&rows[..*first]),
        _ => Prefix::default(),
    };
    let shown: Vec<Row> = loaded.iter().map(|at| rows[*at].clone()).collect();
    let bounded = select(
        &shown,
        shown.len(),
        sequence,
        &policy,
        |at| costs[at],
        turn_work.then_some(read.cursor.deferred_subagents != Some(false)),
        &prefix,
    );

    let within: Vec<&Row> = shown[bounded.start..bounded.end].iter().collect();
    let requests = match read.work {
        true => Vec::new(),
        false => missing_interrupt_requests(rows, &within),
    };
    let asked = timeline.materialize(&reader, &requests, &HashMap::new())?;
    let taken = loaded[bounded.start..bounded.end].iter().copied();
    let kept: Vec<(Shown, Value)> = requests
        .iter()
        .copied()
        .chain(taken)
        .zip(
            asked
                .into_iter()
                .chain(items.into_iter().skip(bounded.start)),
        )
        .enumerate()
        .filter(|(_, (at, _))| !read.conversation || rows[*at].is_conversation())
        .map(|(position, (at, item))| {
            let shown = Shown {
                position: position as i64,
                ..timeline.projection.visible[at].clone()
            };
            (shown, item)
        })
        .collect();
    let own = |kind: &str, field: &str| -> Vec<String> {
        kept.iter()
            .filter(|(row, item)| row.source_thread == thread && item["type"] == kind)
            .map(|(_, item)| text(&item[field]).to_owned())
            .collect()
    };
    // A bounded snapshot keeps only recent or active records.
    let mut records = |kind: &str, field: &str, bind, query: &str, root: &str| {
        let ids = own(kind, field);
        match ids.is_empty() {
            true => Ok(Vec::new()),
            false => reader
                .bind_list(bind, ids.iter().map(String::as_str))
                .records(query, root),
        }
    };
    let subagents = records(
        "subagent",
        "subagentId",
        "subagentIds",
        "historySubagents",
        "subagents",
    )?;
    let messages = match turn_work {
        true => records(
            "assistant_message",
            "messageId",
            "messageIds",
            "historyMessages",
            "messages",
        )?,
        false => Vec::new(),
    };
    let last = if bounded.has_more() { bounded } else { page };
    Ok(Loaded {
        sequence,
        rows: kept,
        has_earlier_user_message: !read.work && last.has_more() && last.has_earlier_user_message,
        next_cursor: last.next_cursor,
        deferred_turn: turn_work,
        detached: false,
        subagents,
        messages,
    })
}

/// The page around an entry far before the cursor, when the client can hold a
/// gap. None when the entry is near, absent, or not reached by such a page.
fn read_detached(
    connection: &Connection,
    thread: &str,
    cursor: &Cursor,
    request: &Request,
    through: &str,
) -> Result<Option<Loaded>, ThreadError> {
    let detach = &RULES.detach;
    let mut reader = Reader::new(connection, thread);
    // A client cannot place the rows of another thread beside a gap.
    if cursor.source_thread != thread || !reader.rows("isFork")?.is_empty() {
        return Ok(None);
    }
    let ordinal = |row: Object| row.get("ordinal").and_then(Value::as_i64);
    let from = reader
        .bind("itemId", cursor.source_item.as_str())
        .row("ordinalOfItem")?;
    let from = ordinal(from).or(cursor.ordinal);
    let target = reader.bind("messageId", through).row("ordinalOfMessage")?;
    let target = match ordinal(target) {
        Some(target) => Some(target),
        None => ordinal(reader.bind("itemId", through).row("ordinalOfItem")?),
    };
    let (Some(from), Some(target)) = (from, target) else {
        return Ok(None);
    };
    if target >= from {
        return Ok(None);
    }
    reader.bind("after", target).bind("before", from);
    let count = |row: Object| row.get("rows").and_then(Value::as_i64).unwrap_or(0);
    if count(reader.row("rowsBetween")?) <= detach.min_rows {
        return Ok(None);
    }
    let mut row_past = |rows: i64| -> Result<Option<Object>, rusqlite::Error> {
        let row = reader.bind("offset", rows).row("rowPast")?;
        Ok(Some(row).filter(|row| !row.is_empty()))
    };
    let lead = row_past(detach.lead_rows)?;
    let near = row_past(detach.trailing_rows)?;
    let mut turns = match &lead {
        None => Vec::new(),
        Some(lead) => reader
            .bind("through", lead["ordinal"].clone())
            .rows("turnsAfter")?,
    };
    // A page holds a bounded number of turns, so it ends before it holds too many
    // to reach back to the entry. Otherwise a turn too close leaves it too short.
    let full = turns.len() == detach.lead_turns;
    let primary = match turns.pop() {
        None => lead,
        Some(turn) if full => Some(turn),
        Some(turn) => {
            let row = reader
                .bind("before", turn["ordinal"].clone())
                .row("rowsReached")?;
            match count(row) * 2 >= detach.lead_rows {
                true => Some(turn),
                false => lead,
            }
        }
    };
    let id = |row: &Option<Object>| row.as_ref().map(|row| row["id"].clone());
    let near = near.filter(|near| Some(&near["id"]) != id(&primary).as_ref());
    // A page can fill up before it reaches the entry; one that ends closer may not.
    for end in [primary, near].into_iter().flatten() {
        let page = read_page(
            connection,
            thread,
            &Read {
                cursor: Cursor {
                    source_thread: thread.to_owned(),
                    source_item: text(&end["id"]).to_owned(),
                    ordinal: end["ordinal"].as_i64(),
                    ..Cursor::default()
                },
                through: None,
                retained: Some(through),
                conversation: request.conversation,
                work: false,
                defer: Some(match request.conversation {
                    true => Mode::Work,
                    false => request.defer.unwrap_or(Mode::Work),
                }),
                inline_limit: RULES.inline_work_item_limit,
                policy: Some(RULES.policies.detached),
            },
        )?;
        let reached =
            |(_, item): &(Shown, Value)| item["id"] == through || item["messageId"] == through;
        if page.rows.iter().any(reached) {
            return Ok(Some(Loaded {
                detached: true,
                has_earlier_user_message: false,
                ..page
            }));
        }
    }
    Ok(None)
}

/// The first entry of the view a client pages, which is how far "from the
/// start" reaches.
fn first_entry(
    connection: &Connection,
    thread: &str,
    conversation: bool,
) -> Result<Option<String>, ThreadError> {
    let timeline = Timeline::read(connection, thread)?;
    let told = ["user_message", "assistant_message", "proposed_plan"];
    Ok(timeline
        .rows
        .iter()
        .find(|row| !conversation || told.contains(&row.kind.as_str()))
        .map(|row| row.source_item.clone()))
}

/// A page as HTTP sends it.
pub fn page(
    connection: &Connection,
    thread: &str,
    cursor: Cursor,
    request: Request,
    accepts: Accepts,
) -> Result<Value, ThreadError> {
    let first = match request.from_start && !request.work {
        true => first_entry(connection, thread, request.conversation)?,
        false => None,
    };
    let through = first.as_deref().or(request.through);
    let detached = match through.filter(|_| request.detach && !request.work) {
        Some(through) => read_detached(connection, thread, &cursor, &request, through)?,
        None => None,
    };
    let loaded = match detached {
        Some(loaded) => loaded,
        None => {
            let defers = request.defer.or(request.detach.then_some(Mode::Work));
            let read = Read {
                cursor,
                through,
                retained: through,
                conversation: request.conversation,
                work: request.work,
                defer: defers
                    .filter(|_| !request.work)
                    .map(|mode| match request.conversation {
                        true => Mode::Work,
                        false => mode,
                    }),
                inline_limit: match through.is_none() || request.detach {
                    true => RULES.inline_work_item_limit,
                    false => 1,
                },
                policy: None,
            };
            read_page(connection, thread, &read)?
        }
    };
    Ok(encode(loaded, accepts)?)
}

fn encode(mut page: Loaded, accepts: Accepts) -> Result<Value, ReadError> {
    if accepts.compact_item_bodies {
        page.rows
            .iter_mut()
            .for_each(|(_, item)| wire::compact_item(item));
        page.subagents.iter_mut().for_each(wire::compact_subagent);
    }
    if accepts.deduped_bodies {
        let messages = page.messages.iter().map(|one| (text(&one["id"]), one));
        let subagents = page.subagents.iter().map(|one| (text(&one["id"]), one));
        let (messages, subagents) = (messages.collect(), subagents.collect());
        let bodies = Bodies {
            messages: &messages,
            checkpoints: &HashMap::new(),
            subagents: &subagents,
        };
        for (_, item) in &mut page.rows {
            if let Some(shorter) = bodies.without_repeats(item) {
                *item = shorter;
            }
        }
    }
    let written = |reason: String| ReadError::Document(format!("a history page: {reason}"));
    let records = |root: &str, records: &[Value]| -> Result<Value, ReadError> {
        records
            .iter()
            .map(|record| codec::write(root, record).map_err(written))
            .collect()
    };
    let items = page
        .rows
        .iter()
        .map(|(row, item)| Ok(encode_row(row, wire::write_item(item).map_err(written)?)))
        .collect::<Result<Value, ReadError>>()?;
    let mut sent = json!({
        "snapshotSequence": page.sequence,
        "items": items,
        "nextCursor": page.next_cursor,
        "hasMoreHistory": page.next_cursor.is_some(),
    });
    if !page.subagents.is_empty() {
        sent["subagents"] = records("subagents", &page.subagents)?;
    }
    if !page.messages.is_empty() {
        sent["messages"] = records("messages", &page.messages)?;
    }
    for (key, set) in [
        ("deferredTurn", page.deferred_turn),
        ("detached", page.detached),
        ("hasEarlierUserMessage", page.has_earlier_user_message),
    ] {
        if set {
            sent[key] = true.into();
        }
    }
    if accepts.compact_ids {
        intern_page(&mut sent);
    }
    Ok(sent)
}
