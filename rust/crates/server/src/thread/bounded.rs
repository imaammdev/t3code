//! Cuts a thread down to its newest part, and shortens what it repeats.
//! Ported from the original's `buildBoundedThreadProjection` and the compaction
//! steps a client asks for after it.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::codec;
use super::paging::{Cursor, Page, Prefix, Row, select};
use super::rules::{Policy, RULES};
use super::store::{
    DetachedPrompt, Projection, Shown, Snapshot, is_live_run, is_native_subagent, latest_run, text,
};
use super::wire;
use crate::auth::from_iso;
use crate::shell::{Object, ReadError};

pub struct Bounded {
    pub projection: Projection,
    pub cursor: Option<String>,
    pub has_more: bool,
    pub latest_ordinal: Option<i64>,
    /// Loads the rows between a detached prompt and the window after it.
    pub gap_cursor: Option<String>,
}

pub fn bytes(value: &Value) -> usize {
    value.to_string().len()
}

/// What a row costs on the wire, without its item.
pub fn frame_bytes(row: &Row) -> usize {
    bytes(&json!({
        "position": row.position,
        "visibility": row.visibility,
        "sourceThreadId": row.source_thread,
        "sourceItemId": row.source_item,
        "item": 0,
    })) - 1
}

impl Projection {
    /// Shortens every item, checkpoint and handoff for the wire.
    pub fn project(&mut self) {
        self.items.iter_mut().for_each(wire::project_item);
        for checkpoint in self.records.entry("checkpoints".into()).or_default() {
            wire::project_checkpoint(checkpoint);
        }
        for handoff in self.records.entry("contextHandoffs".into()).or_default() {
            wire::project_handoff(handoff);
        }
    }

    /// Leaves out the files of checkpoints, keeping their number.
    pub fn omit_files(&mut self) {
        for item in &mut self.items {
            if item["type"] == "checkpoint" {
                wire::omit_files(item, true);
            }
        }
        for checkpoint in self.records.entry("checkpoints".into()).or_default() {
            wire::omit_files(checkpoint, false);
        }
    }

    pub fn compact(&mut self) {
        self.items.iter_mut().for_each(wire::compact_item);
        for subagent in self.records.entry("subagents".into()).or_default() {
            wire::compact_subagent(subagent);
        }
    }

    fn is_own(&self, row: &Shown) -> bool {
        row.visibility == "local" || row.source_thread == self.id()
    }

    fn index(&self, list: &str) -> HashMap<&str, &Value> {
        self.list(list)
            .iter()
            .map(|record| (text(&record["id"]), record))
            .collect()
    }

    /// Blanks the text, files and prompts an item repeats from its record.
    /// Inherited rows keep theirs: this thread does not carry their records.
    pub fn dedupe(&mut self) {
        let messages = self.index("messages");
        let checkpoints = self.index("checkpoints");
        let subagents = self.index("subagents");
        let own: HashSet<usize> = self
            .visible
            .iter()
            .filter(|row| self.is_own(row))
            .map(|row| row.item)
            .chain(self.turn_items.iter().copied())
            .collect();
        let deduped: Vec<(usize, Value)> = own
            .into_iter()
            .filter_map(|at| {
                let source = Bodies {
                    messages: &messages,
                    checkpoints: &checkpoints,
                    subagents: &subagents,
                };
                Some((at, source.without_repeats(&self.items[at])?))
            })
            .collect();
        for (at, item) in deduped {
            self.items[at] = item;
        }
    }

    /// Drops the leading items that are the shown rows over again. Says whether
    /// it did: a client then takes them from the rows.
    pub fn omit_shown(&mut self) -> bool {
        let own: Vec<usize> = self
            .visible
            .iter()
            .filter(|row| self.is_own(row))
            .map(|row| row.item)
            .collect();
        let repeats = !own.is_empty() && self.turn_items.starts_with(&own);
        if repeats {
            self.turn_items.drain(..own.len());
        }
        repeats
    }

    /// The projection as a client is sent it, fields in the contract's order.
    pub fn encode(&self) -> Result<Value, ReadError> {
        let failed = |root: &str, reason: String| ReadError::Document(format!("{root}: {reason}"));
        let write = |root: &str, value: &Value| {
            codec::write(root, value).map_err(|reason| failed(root, reason))
        };
        let mut items: HashMap<usize, Value> = HashMap::new();
        for at in self
            .turn_items
            .iter()
            .copied()
            .chain(self.visible.iter().map(|row| row.item))
        {
            if let std::collections::hash_map::Entry::Vacant(slot) = items.entry(at) {
                slot.insert(
                    wire::write_item(&self.items[at])
                        .map_err(|reason| failed("turnItems", reason))?,
                );
            }
        }
        let mut sent = Object::new();
        for field in &RULES.item_field_order {
            let value = match field.as_str() {
                "thread" => write("thread", &self.thread)?,
                "updatedAt" => self.thread["updatedAt"].clone(),
                "turnItems" => self.turn_items.iter().map(|at| items[at].clone()).collect(),
                "visibleTurnItems" => self
                    .visible
                    .iter()
                    .map(|row| encode_row(row, items[&row.item].clone()))
                    .collect(),
                name => self
                    .list(name)
                    .iter()
                    .map(|record| write(name, record))
                    .collect::<Result<_, _>>()?,
            };
            sent.insert(field.clone(), value);
        }
        Ok(sent.into())
    }
}

pub fn encode_row(row: &Shown, item: Value) -> Value {
    json!({
        "position": row.position,
        "visibility": row.visibility,
        "sourceThreadId": row.source_thread,
        "sourceItemId": row.source_item,
        "item": item,
    })
}

/// The records an item can repeat.
pub struct Bodies<'a> {
    pub messages: &'a HashMap<&'a str, &'a Value>,
    pub checkpoints: &'a HashMap<&'a str, &'a Value>,
    pub subagents: &'a HashMap<&'a str, &'a Value>,
}

impl Bodies<'_> {
    pub fn without_repeats(&self, item: &Value) -> Option<Value> {
        let mut blanked = item.clone();
        match text(&item["type"]) {
            "user_message" | "assistant_message" => {
                let message = self.messages.get(text(&item["messageId"]))?;
                if item["text"] == "" || message["text"] != item["text"] {
                    return None;
                }
                blanked["text"] = "".into();
                blanked["textOmitted"] = true.into();
            }
            "checkpoint" => {
                let files = &self.checkpoints.get(text(&item["checkpointId"]))?["files"];
                if item["files"].as_array().is_none_or(Vec::is_empty) || *files != item["files"] {
                    return None;
                }
                blanked["files"] = json!([]);
                blanked["filesOmitted"] = true.into();
            }
            "subagent" => {
                let record = self.subagents.get(text(&item["subagentId"]))?;
                let prompt = item["prompt"] != "" && record["prompt"] == item["prompt"];
                let result = !item["result"].is_null() && record["result"] == item["result"];
                if !prompt && !result {
                    return None;
                }
                if prompt {
                    blanked["prompt"] = "".into();
                    blanked["promptOmitted"] = true.into();
                }
                if result {
                    blanked["result"] = Value::Null;
                    blanked["resultOmitted"] = true.into();
                }
            }
            _ => return None,
        }
        Some(blanked)
    }
}

/// The newest to-do list still in force, by the run that holds it.
fn latest_todo(projection: &Projection) -> Option<String> {
    let ordinals: HashMap<&str, i64> = projection
        .list("runs")
        .iter()
        .filter_map(|run| Some((text(&run["id"]), run["ordinal"].as_i64()?)))
        .collect();
    let mut latest: Option<(i64, &str)> = None;
    for plan in projection.list("plans") {
        let Some(ordinal) = ordinals.get(text(&plan["runId"])) else {
            continue;
        };
        if plan["kind"] == "todo_list"
            && plan["status"] != "superseded"
            && latest.is_none_or(|(at, _)| *ordinal >= at)
        {
            latest = Some((*ordinal, text(&plan["id"])));
        }
    }
    latest.map(|(_, id)| id.to_owned())
}

/// Clients build an open question's answer panel, and pair a stop with its
/// request, from the item: it stays though its row is out of the window.
fn is_dependency(item: &Value, pending: &HashSet<String>) -> bool {
    match text(&item["type"]) {
        "run_interrupt_request" => true,
        "user_input_request" | "approval_request" => pending.contains(text(&item["requestId"])),
        _ => false,
    }
}

pub fn bound(snapshot: Snapshot, prune_messages: bool) -> Bounded {
    let Snapshot {
        mut projection,
        sequence,
        detached_prompt,
    } = snapshot;
    let policy = RULES.policies.page;
    let latest_todo = latest_todo(&projection);
    let latest_ordinal = projection
        .own_items()
        .filter_map(|item| item["ordinal"].as_i64())
        .max();
    let is_current = |plan: &Value| {
        plan["status"] == "active" || latest_todo.as_deref() == Some(text(&plan["id"]))
    };
    let is_open = |handoff: &Value| handoff["status"] == "pending" || handoff["status"] == "ready";
    let take = |projection: &mut Projection, name: &str| {
        projection.records.remove(name).unwrap_or_default()
    };
    let plans = take(&mut projection, "plans");
    let handoffs = take(&mut projection, "contextHandoffs");
    let current = |records: &[Value], keep: &dyn Fn(&Value) -> bool| {
        records.iter().filter(|one| keep(one)).cloned().collect()
    };
    projection
        .records
        .insert("plans".into(), current(&plans, &is_current));
    projection
        .records
        .insert("contextHandoffs".into(), current(&handoffs, &is_open));

    let pending: HashSet<String> = projection
        .list("runtimeRequests")
        .iter()
        .filter(|request| request["status"] == "pending")
        .map(|request| text(&request["id"]).to_owned())
        .collect();
    let reserve: usize = projection
        .own_items()
        .filter(|item| is_dependency(item, &pending))
        .map(bytes)
        .sum();
    let budget = window_budget(&projection, &policy, reserve);

    let rows: Vec<Row> = projection
        .visible
        .iter()
        .map(|row| projection.row(row))
        .collect();
    let id = projection.id().to_owned();
    // An own item is sent twice, in its row and in the item list.
    let cost_of = |row: &Row, item: &Value| {
        let twice = row.is_local() || row.source_thread == id;
        frame_bytes(row) + bytes(item) * if twice { 2 } else { 1 }
    };
    let cost = |at: usize| cost_of(&rows[at], &projection.items[projection.visible[at].item]);
    let within = |bytes: usize| {
        let policy = Policy {
            max_encoded_bytes: bytes,
            ..policy
        };
        select(
            &rows,
            rows.len(),
            sequence,
            &policy,
            cost,
            None,
            &Prefix::default(),
        )
    };
    let prompt = detached_prompt.map(|prompt| {
        let source = text(&prompt.item["id"]).to_owned();
        let row = Row::of(0, "local", &id, &source, &prompt.item);
        let bytes = cost_of(&row, &prompt.item);
        (prompt, row, bytes)
    });
    // The prompt shares the window's budget. When the newest row alone leaves
    // it no room, the window keeps the whole of it.
    let (page, prompt) = match prompt {
        None => (within(budget), None),
        Some((prompt, row, prompt_bytes)) => {
            let page = within(budget.saturating_sub(prompt_bytes));
            let used: usize = (page.start..page.end).map(cost).sum();
            if used + prompt_bytes <= budget {
                (page, Some((prompt, row)))
            } else {
                (within(budget), None)
            }
        }
    };
    let window = &rows[page.start..page.end];
    let prompt = prompt.filter(|(_, row)| leads(row, window));
    let (cursor, has_more, gap_cursor) = cursors(&page, prompt.as_ref(), window, &id, sequence);

    projection.visible.drain(..page.start);
    if let Some((prompt, row)) = prompt {
        projection.visible.insert(
            0,
            Shown {
                visibility: "local",
                source_thread: id.clone(),
                source_item: row.source_item,
                item: projection.items.len(),
                position: 0,
            },
        );
        projection.items.push(prompt.item);
    }
    for (position, row) in projection.visible.iter_mut().enumerate() {
        row.position = position as i64;
    }
    keep_window_items(&mut projection, &pending);
    keep_records(&mut projection, plans, handoffs, &is_current, &is_open);
    keep_messages(&mut projection, prune_messages);
    Bounded {
        projection,
        cursor,
        has_more,
        latest_ordinal,
        gap_cursor,
    }
}

/// Records cannot be paged, so rows keep at least half of the budget.
fn window_budget(projection: &Projection, policy: &Policy, reserve: usize) -> usize {
    let mut control = Object::new();
    for field in &RULES.item_field_order {
        let value = match field.as_str() {
            "thread" => projection.thread.clone(),
            "updatedAt" => projection.thread["updatedAt"].clone(),
            "messages" | "turnItems" | "visibleTurnItems" => json!([]),
            name => projection.list(name).into(),
        };
        control.insert(field.clone(), value);
    }
    let most = policy.max_encoded_bytes;
    let left = most.saturating_sub(reserve + bytes(&control.into()) + 1_024);
    (most / 2).saturating_sub(reserve).max(left)
}

/// Whether the prompt began the turn the window is inside.
fn leads(prompt: &Row, window: &[Row]) -> bool {
    let run = window.iter().find_map(|row| row.run.as_ref());
    window.first().is_some_and(|oldest| {
        oldest.is_local()
            && prompt.ordinal < oldest.ordinal
            && run == prompt.run.as_ref()
            && !window.iter().any(Row::is_user_turn)
    })
}

type Cursors = (Option<String>, bool, Option<String>);

fn cursors(
    page: &Page,
    prompt: Option<&(DetachedPrompt, Row)>,
    window: &[Row],
    thread: &str,
    sequence: i64,
) -> Cursors {
    let Some((prompt, row)) = prompt else {
        return (page.next_cursor.clone(), page.has_more(), None);
    };
    let before = |row: &Row| {
        Cursor {
            sequence,
            source_thread: thread.to_owned(),
            source_item: row.source_item.clone(),
            ordinal: row.ordinal,
            ..Cursor::default()
        }
        .encode()
    };
    let gap = page
        .next_cursor
        .clone()
        .or_else(|| window.first().map(before));
    (
        prompt.has_earlier.then(|| before(row)),
        prompt.has_earlier,
        gap,
    )
}

/// The items of the thread's own rows, then those a client needs besides.
fn keep_window_items(projection: &mut Projection, pending: &HashSet<String>) {
    let shown: Vec<usize> = projection
        .visible
        .iter()
        .filter(|row| projection.is_own(row))
        .map(|row| row.item)
        .collect();
    let ids: HashSet<&str> = shown
        .iter()
        .map(|at| text(&projection.items[*at]["id"]))
        .collect();
    let needed: Vec<usize> = projection
        .turn_items
        .iter()
        .copied()
        .filter(|at| {
            let item = &projection.items[*at];
            is_dependency(item, pending) && !ids.contains(text(&item["id"]))
        })
        .collect();
    projection.turn_items = shown.into_iter().chain(needed).collect();
}

/// Plans and handoffs no longer in force stay only while a row shows them, and
/// then without what the row says.
fn keep_records(
    projection: &mut Projection,
    plans: Vec<Value>,
    handoffs: Vec<Value>,
    is_current: &dyn Fn(&Value) -> bool,
    is_open: &dyn Fn(&Value) -> bool,
) {
    let named = |kinds: &[&str], key: &str| -> HashSet<String> {
        projection
            .own_items()
            .filter(|item| kinds.contains(&text(&item["type"])))
            .map(|item| text(&item[key]).to_owned())
            .collect()
    };
    let shown_plans = named(&["proposed_plan", "todo_list"], "planId");
    let shown_handoffs = named(&["handoff"], "contextHandoffId");
    let plans = plans
        .into_iter()
        .filter_map(|mut plan| {
            if is_current(&plan) {
                return Some(plan);
            }
            if !shown_plans.contains(text(&plan["id"])) {
                return None;
            }
            if plan["kind"] == "proposed_plan" {
                plan["markdown"] = "".into();
            } else {
                // Set to `undefined` by the original, which is null on the wire.
                plan["explanation"] = Value::Null;
            }
            plan["detailInTurnItem"] = true.into();
            Some(plan)
        })
        .collect();
    let handoffs = handoffs
        .into_iter()
        .filter_map(|mut handoff| {
            if is_open(&handoff) {
                return Some(handoff);
            }
            if !shown_handoffs.contains(text(&handoff["id"])) {
                return None;
            }
            handoff["summaryText"] = "".into();
            handoff["detailInTurnItem"] = true.into();
            Some(handoff)
        })
        .collect();
    projection.records.insert("plans".into(), plans);
    projection
        .records
        .insert("contextHandoffs".into(), handoffs);
}

/// The message with the greatest time under `key`, ids deciding ties.
fn newest<'a>(messages: impl Iterator<Item = &'a Value>, key: &str) -> Option<&'a Value> {
    messages.max_by_key(|message| {
        (
            message[key].as_str().and_then(from_iso),
            text(&message["id"]),
        )
    })
}

fn keep_messages(projection: &mut Projection, prune: bool) {
    let messages = projection.records.remove("messages").unwrap_or_default();
    let runs = projection.list("runs");
    let latest = latest_run(runs).map(|run| text(&run["id"]));
    let mut kept: HashSet<&str> = projection
        .own_items()
        .filter_map(|item| item["messageId"].as_str())
        .collect();
    let mut open: HashSet<&str> = HashSet::new();
    for run in runs {
        let id = text(&run["id"]);
        if Some(id) == latest || is_live_run(run) {
            open.insert(id);
            kept.insert(text(&run["userMessageId"]));
        }
    }
    let run_of = |message: &Value, runs: &HashSet<&str>| {
        message["runId"]
            .as_str()
            .is_some_and(|run| runs.contains(run))
    };
    if !prune {
        let messages = messages
            .iter()
            .filter(|message| {
                kept.contains(text(&message["id"]))
                    || run_of(message, &open)
                    || message.get("delegatedCompletion").is_some()
                    || message["workflowScript"] == true
            })
            .cloned()
            .collect();
        projection.records.insert("messages".into(), messages);
        return;
    }
    let shown_runs: HashSet<&str> = projection
        .own_items()
        .filter_map(|item| item["runId"].as_str())
        .collect();
    let tasks = projection
        .list("providerThreads")
        .iter()
        .flat_map(|thread| {
            thread["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
        });
    let mut answered = open;
    answered.extend(
        tasks
            .chain(projection.list("checkpoints"))
            .filter_map(|record| record["runId"].as_str()),
    );
    kept.extend(
        projection
            .list("contextHandoffs")
            .iter()
            .filter_map(|handoff| handoff["summaryMessageId"].as_str()),
    );
    for run in runs {
        kept.extend(run["delegatedCompletion"]["delivery"]["messageId"].as_str());
        let id = text(&run["id"]);
        if answered.contains(id) || shown_runs.contains(id) {
            kept.insert(text(&run["userMessageId"]));
        }
    }
    let prompts = || messages.iter().filter(|message| message["role"] == "user");
    kept.extend(newest(prompts(), "updatedAt").map(|message| text(&message["id"])));
    if is_native_subagent(&projection.thread) {
        let first = prompts().min_by_key(|message| {
            (
                message["createdAt"].as_str().and_then(from_iso),
                text(&message["id"]),
            )
        });
        kept.extend(first.map(|message| text(&message["id"])));
    }
    let mut replies: HashMap<&str, Vec<&Value>> = HashMap::new();
    for message in &messages {
        if message["role"] == "assistant"
            && message["streaming"] != true
            && run_of(message, &answered)
        {
            replies
                .entry(text(&message["runId"]))
                .or_default()
                .push(message);
        }
    }
    for replies in replies.into_values() {
        kept.extend(newest(replies.into_iter(), "createdAt").map(|reply| text(&reply["id"])));
    }
    let messages = messages
        .iter()
        .filter(|message| {
            kept.contains(text(&message["id"]))
                || message["streaming"] == true
                || (message["role"] == "user" && run_of(message, &answered))
                || message["workflowScript"] == true
        })
        .cloned()
        .collect();
    projection.records.insert("messages".into(), messages);
}
