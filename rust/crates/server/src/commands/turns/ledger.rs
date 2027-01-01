//! Writes events about turns: into the log, and into the rows each changes.

use std::collections::HashMap;
use std::sync::Arc;

use super::super::commit::{self, Draft, event_id, sequence_of};
use super::super::*;
use super::search;
use crate::events::{Event, record_of};

#[derive(Deserialize)]
struct Positions {
    known: Vec<Query>,
    kept: Vec<Query>,
    /// Ahead of everything else in the run.
    first: Vec<Query>,
    unassigned: Vec<Query>,
}

#[derive(Deserialize)]
pub(super) struct Lanes {
    pub control: Query,
    pub turns: Query,
    pub titles: Query,
}

/// How long an agent is kept with nothing to do, by whether it can take a
/// conversation up again.
#[derive(Deserialize)]
pub(super) struct Idle {
    pub resumable: u64,
    pub other: u64,
}

/// What is said when the folder of a thread is gone; its path follows.
#[derive(Deserialize)]
pub(super) struct Missing {
    pub code: String,
    pub message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Data {
    pub missing_folder: Missing,
    pub idle_minutes: Idle,
    pub capabilities: Value,
    /// Cancels the work that ended with the server process doing it.
    pub lost: Query,
    writes: HashMap<String, Vec<Query>>,
    positions: Positions,
    pub handoff: super::handoff::Limits,
    /// How long a message may be, in the units JavaScript counts.
    pub max_input_length: usize,
    pub claims: Lanes,
    pub nexts: Lanes,
}

pub(super) static DATA: LazyLock<Data> =
    LazyLock::new(|| serde_json::from_str(contract::TURNS_JSON).expect("contract data"));

/// Something that happened to a part of a turn, and how that leaves the part.
#[derive(Clone, Debug)]
pub(in crate::commands) struct Fact {
    pub kind: &'static str,
    pub thread: String,
    /// The run, node and provider it is about.
    pub about: Value,
    pub payload: Value,
    pub at: String,
}

/// Each statement's names, from what the event carries and from `more`.
fn perform(
    connection: &Connection,
    queries: &[Query],
    payload: &Value,
    more: &[(&str, &Value)],
) -> Result<Vec<Object>, rusqlite::Error> {
    let mut binds = more.to_vec();
    let fields = payload.as_object().into_iter().flatten();
    binds.extend(fields.map(|(name, value)| (name.as_str(), value)));
    for name in [
        "providerThreadId",
        "providerTurnId",
        "parentItemId",
        "runId",
    ] {
        binds.push((name, &Value::Null));
    }
    let mut found = Vec::new();
    for query in queries {
        found = run(connection, query, &binds)?;
    }
    Ok(found)
}

fn run_ordinal(connection: &Connection, id: &str) -> Result<Option<i64>, rusqlite::Error> {
    use rusqlite::OptionalExtension;
    connection
        .prepare_cached("SELECT ordinal FROM orchestration_v2_projection_runs WHERE run_id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// Gives each item its place among those of its run.
fn place(connection: &Connection, facts: &mut [Fact]) -> Result<(), Refusal> {
    let mut ordinals: HashMap<String, i64> = facts
        .iter()
        .filter(|fact| matches!(fact.kind, "run.created" | "run.updated"))
        .filter_map(|fact| {
            let ordinal = fact.payload["ordinal"].as_i64()?;
            Some((thread::text(&fact.payload["id"]).to_owned(), ordinal))
        })
        .collect();
    for fact in facts {
        if fact.kind != "turn-item.updated" {
            continue;
        }
        let run = fact.payload["runId"].as_str().map(str::to_owned);
        let ordinal = match &run {
            Some(run) => match ordinals.get(run) {
                Some(ordinal) => Some(*ordinal),
                None => {
                    let ordinal = run_ordinal(connection, run)?;
                    ordinals.extend(ordinal.map(|ordinal| (run.clone(), ordinal)));
                    ordinal
                }
            },
            None => None,
        };
        let positions = &DATA.positions;
        let queries = match (ordinal, fact.payload["status"] == "pending") {
            (None, _) => &positions.unassigned,
            (_, true) => &positions.kept,
            // What an agent is told first is shown first.
            _ if fact.payload["type"] == "handoff" => &positions.first,
            (_, false) => &positions.known,
        };
        let id = fact.payload["id"].clone();
        let binds = [
            ("threadId", &Value::from(fact.thread.as_str())),
            ("turnItemId", &id),
            ("runOrdinal", &ordinal.into()),
        ];
        let found = perform(connection, queries, &Value::Null, &binds)?;
        if let Some(row) = found.first() {
            fact.payload["ordinal"] = row["ordinal"].clone();
        }
    }
    Ok(())
}

/// A change to the thread itself is written as the commands about threads do.
fn draft(fact: &Fact) -> Option<Draft> {
    fact.kind.starts_with("thread.").then(|| Draft {
        kind: fact.kind,
        thread: fact.payload.clone(),
        undefined: Vec::new(),
        about: Some(&fact.about).filter(|about| !about.is_null()).cloned(),
        carries: None,
    })
}

/// Appends events to the log, in order.
pub(in crate::commands) fn append(
    connection: &Connection,
    command: Option<&str>,
    facts: &mut [Fact],
) -> Result<Events, Refusal> {
    place(connection, facts)?;
    let mut events = Events::new();
    for fact in facts {
        if let Some(draft) = draft(fact) {
            let at = Value::from(fact.at.as_str());
            let event = commit::append(connection, command, &at, &draft)?;
            events.push(Arc::new(event));
            continue;
        }
        let root = record_of(fact.kind)
            .ok_or_else(|| ReadError::Document(format!("no event is called {}", fact.kind)))?;
        let mut payload = thread::write(root, &fact.payload).map_err(|reason| {
            ReadError::Document(format!("{} {}: {reason}", fact.kind, fact.payload["id"]))
        })?;
        // The log does not hold what a reader fills in.
        if let Some(fields) = payload.as_object_mut() {
            fields.retain(|field, _| fact.payload.get(field).is_some());
        }
        fact.payload = payload;
        let (id, at) = (event_id(), Value::from(fact.at.as_str()));
        let appended = run(
            connection,
            &SQL.append,
            &[
                ("eventId", &id),
                ("threadId", &fact.thread.as_str().into()),
                ("eventType", &fact.kind.into()),
                ("occurredAt", &at),
                ("commandId", &command.into()),
                ("eventPayload", &fact.payload.to_string().into()),
                ("eventMetadata", &fact.about.to_string().into()),
            ],
        )?;
        let event = Event::live(
            sequence_of(&appended)?,
            fact.kind,
            &fact.thread,
            (&id, &at),
            fact.about.clone(),
            &fact.payload,
        )?;
        events.extend(event.map(Arc::new));
    }
    Ok(events)
}

/// Brings the rows up to date with one event.
pub(in crate::commands) fn project(connection: &Connection, fact: &Fact) -> Result<(), Refusal> {
    if let Some(draft) = draft(fact) {
        return commit::project(connection, &draft);
    }
    let mut kept = None;
    // How full the conversation is stays known when an update does not say.
    if fact.kind == "provider-turn.updated" && fact.payload.get("tokenUsage").is_none() {
        let before = super::state::find(connection, "provider_turns", &fact.payload["id"])?;
        if let Some(usage) = before.as_ref().and_then(|turn| turn.get("tokenUsage")) {
            let turn = super::with(&fact.payload, json!({ "tokenUsage": usage }));
            kept = Some(
                thread::write(record_of(fact.kind).unwrap_or_default(), &turn)
                    .map_err(ReadError::Document)?,
            );
        }
    }
    let payload = kept.as_ref().unwrap_or(&fact.payload);
    let kind = match fact.kind {
        "run.created" => "run.updated",
        "run-attempt.created" => "run-attempt.updated",
        kind => kind,
    };
    let kind = match payload.get("bodyOmitted").is_some() {
        true => "context-handoff.updated bodyOmitted",
        false => kind,
    };
    let queries = (DATA.writes.get(kind))
        .ok_or_else(|| ReadError::Document(format!("no rows keep {kind}")))?;
    let (stored, at) = (
        Value::from(super::without(payload.clone(), "bodyOmitted").to_string()),
        Value::from(&*fact.at),
    );
    let mut more: Vec<(&str, Value)> = vec![
        ("payload", stored),
        ("occurredAt", at),
        ("threadId", fact.thread.as_str().into()),
    ];
    match kind {
        "message.updated" => {
            let streaming = payload["streaming"] == true;
            let text = thread::text(&payload["text"]);
            let read = (!streaming).then(|| search::readable(text)).flatten();
            let pairs = (!streaming)
                .then(|| search::cjk_pairs(read.as_deref().unwrap_or(text)))
                .flatten();
            more.push(("streaming", i64::from(streaming).into()));
            more.push(("searchText", read.into()));
            more.push(("cjkPairs", pairs.into()));
        }
        // Only a tool that shows a widget keeps its output in the page.
        "turn-item.updated" => more.push(("inlineOutput", 0.into())),
        "checkpoint-scope.created" => {
            let advances = payload["advancesAppRunCount"] == true;
            more.push(("advancesAppRunCount", i64::from(advances).into()));
        }
        "provider-thread.updated" => {
            let mut thread = thread::stored_thread(connection, &fact.thread)
                .map_err(|error| Refusal::of_thread(&fact.thread, error))?;
            thread["activeProviderThreadId"] = payload["id"].clone();
            thread["updatedAt"] = payload["updatedAt"].clone();
            let thread = thread::write("thread", &thread).map_err(ReadError::Document)?;
            more.push(("threadPayload", thread.to_string().into()));
        }
        _ => {}
    }
    // A place kept for a queued run is not where the thread's conversation is.
    let is_kept_place = kind == "provider-thread.updated"
        && payload["nativeThreadRef"].is_null()
        && payload["firstRunOrdinal"].is_null();
    let queries = match is_kept_place {
        true => &queries[..1],
        false => queries,
    };
    // Tidying up is no activity of the thread.
    let is_activity = |query: &&Query| {
        let touches = query
            .sql
            .trim_start()
            .starts_with("UPDATE orchestration_v2_projection_threads");
        fact.about["cleanup"] != true || !touches
    };
    let queries: Vec<Query> = queries.iter().filter(is_activity).cloned().collect();
    let binds: Vec<(&str, &Value)> = more.iter().map(|(name, value)| (*name, value)).collect();
    perform(connection, &queries, payload, &binds)?;
    Ok(())
}
