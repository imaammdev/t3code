//! Which rows of a history a client is sent at once, and the cursors that lead
//! on from them. Ported from the original's `threadHistoryPaging.ts`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use super::replies::{self, Assistant, Entry, INTERACTIVE_REQUESTS, Unread};
use super::rules::{Policy, RULES};
use crate::contract_data::js_trim;
use crate::shell::Object;

/// What paging reads of one timeline row.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub position: i64,
    pub visibility: String,
    pub source_thread: String,
    pub source_item: String,
    pub kind: String,
    pub message: Option<String>,
    pub input_intent: Option<String>,
    pub created_by_user: bool,
    pub run: Option<String>,
    pub status: String,
    pub has_parent: bool,
    pub ordinal: Option<i64>,
    pub run_status: Option<String>,
    pub attempt: Option<String>,
    pub attempt_status: Option<String>,
    pub text: String,
    pub phase: Option<String>,
    pub asynchronous: bool,
    pub streaming: bool,
    pub has_attachments: bool,
    pub tool: Option<String>,
    pub question_answered: bool,
    pub prepares_workspace: bool,
    /// Neither `tool` nor `prepares_workspace` has been read yet.
    pub unread: bool,
    pub persistent_output: bool,
    pub workflow_subagent: bool,
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

impl Row {
    pub fn of(position: i64, visibility: &str, thread: &str, source: &str, item: &Value) -> Self {
        Self {
            position,
            visibility: visibility.to_owned(),
            source_thread: thread.to_owned(),
            source_item: source.to_owned(),
            kind: text(&item["type"]).unwrap_or_default(),
            message: text(&item["messageId"]),
            input_intent: text(&item["inputIntent"]),
            created_by_user: item["createdBy"] == "user",
            run: text(&item["runId"]),
            status: text(&item["status"]).unwrap_or_default(),
            has_parent: !item["parentItemId"].is_null(),
            ordinal: item["ordinal"].as_i64(),
            text: text(&item["text"]).unwrap_or_default(),
            phase: text(&item["phase"]),
            asynchronous: item["delivery"] == "async",
            streaming: item["streaming"] == true,
            has_attachments: item["attachments"]
                .as_array()
                .is_some_and(|list| !list.is_empty()),
            tool: text(&item["toolName"]),
            question_answered: item.get("questionAnswer").is_some(),
            prepares_workspace: item["type"] == "command_execution"
                && item["input"] == "Preparing workspace",
            ..Self::default()
        }
    }

    pub fn is_local(&self) -> bool {
        self.visibility == "local"
    }

    fn starts_turn(&self) -> bool {
        self.kind == "user_message"
            && matches!(
                self.input_intent.as_deref(),
                Some("turn_start" | "queued_turn")
            )
    }

    pub fn is_user_turn(&self) -> bool {
        self.starts_turn() && self.created_by_user
    }

    fn is_human_message(&self) -> bool {
        self.kind == "user_message" && self.created_by_user
    }

    /// Whether `entry` names this row or the message it shows.
    pub fn is_named(&self, entry: Option<&str>) -> bool {
        entry.is_some_and(|entry| {
            self.source_item == entry || self.message.as_deref() == Some(entry)
        })
    }

    /// Whether the messages view keeps the row in a thread people wrote in.
    pub fn is_conversation(&self) -> bool {
        !matches!(
            self.kind.as_str(),
            "command_execution" | "reasoning" | "file_change" | "dynamic_tool"
        )
    }

    fn is_work(&self) -> bool {
        self.status == "completed"
            && !self.persistent_output
            && RULES.deferred_work_item_types.contains(&self.kind)
    }

    fn is_superseded(&self) -> bool {
        self.attempt_status.as_deref() == Some("superseded")
    }

    fn run_completed(&self) -> bool {
        self.run_status.as_deref() == Some("completed")
    }

    /// Folds when its run is not blocked and its group is large enough.
    fn is_foldable_work(&self) -> bool {
        self.run.is_some() && (self.run_completed() || self.is_superseded()) && self.is_work()
    }

    fn is_blank_reply(&self) -> bool {
        !self.streaming && !self.has_attachments && js_trim(&self.text).is_empty()
    }

    fn is_withdrawn_reply(&self) -> bool {
        self.status == "cancelled" && self.text.is_empty() && !self.has_attachments
    }

    fn reply_entry(&self) -> Option<Entry> {
        let is_tool = matches!(self.kind.as_str(), "dynamic_tool" | "command_execution");
        if self.unread && is_tool {
            return Some(Entry::Work {
                tool: None,
                unread: true,
            });
        }
        match self.kind.as_str() {
            "user_message" => matches!(
                self.input_intent.as_deref(),
                Some("steer" | "promoted_queued_to_steer")
            )
            .then_some(Entry::Steer),
            "assistant_message" => {
                (!self.is_withdrawn_reply() && !self.is_blank_reply()).then(|| {
                    Entry::Assistant(Assistant {
                        id: self.source_item.clone(),
                        text: self.text.clone(),
                        phase: self.phase.clone(),
                        asynchronous: self.asynchronous,
                    })
                })
            }
            "checkpoint" | "system_notice" | "todo_list" => None,
            _ if self.prepares_workspace => None,
            "user_input_request" if self.question_answered => Some(Entry::QuestionAnswer),
            "reasoning" => Some(Entry::Reasoning),
            kind if INTERACTIVE_REQUESTS.contains(&kind) => Some(Entry::Pause),
            kind => Some(Entry::Work {
                tool: (kind == "dynamic_tool")
                    .then(|| self.tool.clone())
                    .flatten(),
                unread: false,
            }),
        }
    }
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

/// Where a page of history ends, as an opaque text the client sends back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cursor {
    pub sequence: i64,
    pub source_thread: String,
    pub source_item: String,
    pub position: i64,
    pub ordinal: Option<i64>,
    pub inclusive: bool,
    pub deferred_turn: bool,
    pub deferred_subagents: Option<bool>,
}

const CURSOR_MAX_LENGTH: usize = 4_096;

impl Cursor {
    pub fn encode(&self) -> String {
        let mut cursor = Object::new();
        let mut set = |key: &str, value: Value| cursor.insert(key.into(), value);
        set("v", 1.into());
        set("seq", self.sequence.into());
        set("st", self.source_thread.as_str().into());
        set("si", self.source_item.as_str().into());
        set("p", self.position.into());
        if let Some(ordinal) = self.ordinal {
            set("o", ordinal.into());
        }
        if self.inclusive {
            set("inclusive", true.into());
        }
        if self.deferred_turn {
            set("dt", true.into());
            if let Some(subagents) = self.deferred_subagents {
                set("ds", subagents.into());
            }
        }
        URL_SAFE_NO_PAD.encode(Value::Object(cursor).to_string())
    }

    pub fn decode(cursor: &str) -> Option<Self> {
        if cursor.is_empty() || cursor.len() > CURSOR_MAX_LENGTH {
            return None;
        }
        let json = URL_SAFE_NO_PAD.decode(cursor.trim_end_matches('=')).ok()?;
        let read: Value = serde_json::from_slice(&json).ok()?;
        let count = |key: &str| read[key].as_i64().filter(|count| *count >= 0);
        let name = |key: &str| text(&read[key]).filter(|name| !name.is_empty());
        let flag = |key: &str| match read.get(key) {
            None => Some(None),
            Some(Value::Bool(flag)) => Some(Some(*flag)),
            Some(_) => None,
        };
        if read["v"] != 1 {
            return None;
        }
        Some(Self {
            sequence: count("seq")?,
            source_thread: name("st")?,
            source_item: name("si")?,
            position: count("p")?,
            ordinal: match read.get("o") {
                None => None,
                Some(_) => Some(count("o")?),
            },
            inclusive: flag("inclusive")? == Some(true),
            deferred_turn: flag("dt")? == Some(true),
            deferred_subagents: flag("ds")?,
        })
    }
}

/// The rows from `start` up to `end` of the history a page was picked from.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    pub start: usize,
    pub end: usize,
    pub next_cursor: Option<String>,
    pub has_earlier_user_message: bool,
}

impl Page {
    const EMPTY: Self = Self {
        start: 0,
        end: 0,
        next_cursor: None,
        has_earlier_user_message: false,
    };

    pub fn has_more(&self) -> bool {
        self.next_cursor.is_some()
    }
}

/// What is known of the history before the first row at hand.
#[derive(Clone, Debug, Default)]
pub struct Prefix {
    pub user_turn: bool,
    pub human_message: bool,
    pub started_runs: HashSet<String>,
}

impl Prefix {
    pub fn of(rows: &[Row]) -> Self {
        let inputs = rows
            .iter()
            .filter(|row| matches!(row.kind.as_str(), "user_message" | "notification"));
        Self {
            user_turn: rows.iter().any(Row::is_user_turn),
            human_message: rows.iter().any(Row::is_human_message),
            started_runs: inputs.filter_map(|row| row.run.clone()).collect(),
        }
    }
}

/// Which rows begin a turn. A notification does when it is its run's first input.
fn turn_starts(rows: &[Row], prefix: &Prefix) -> Vec<bool> {
    let mut started: HashSet<&str> = prefix.started_runs.iter().map(String::as_str).collect();
    rows.iter()
        .map(|row| match row.kind.as_str() {
            "user_message" => {
                started.extend(row.run.as_deref());
                row.starts_turn()
            }
            "notification" => row.run.as_deref().is_some_and(|run| started.insert(run)),
            _ => false,
        })
        .collect()
}

/// The newest rows before `end` that `policy` allows. The first is always
/// taken, so one row larger than a page cannot stop paging.
pub fn select(
    rows: &[Row],
    end: usize,
    sequence: i64,
    policy: &Policy,
    cost: impl Fn(usize) -> usize,
    deferred: Option<bool>,
    prefix: &Prefix,
) -> Page {
    let end = end.min(rows.len());
    if end == 0 {
        return Page::EMPTY;
    }
    let starts = turn_starts(&rows[..end], prefix);
    let by_turns = prefix.user_turn || rows[..end].iter().any(Row::is_user_turn);
    let max_items = match by_turns {
        true => policy.max_turn_items.unwrap_or(policy.max_items),
        false => policy.max_items,
    };
    let max_raw = policy.max_raw_turns.unwrap_or(RULES.max_raw_turns);
    let (mut start, mut bytes, mut user_turns, mut raw_turns) = (end, 0, 0, 0);
    while start > 0 {
        let taken = end - start;
        let full = taken >= max_items
            || (by_turns && (user_turns >= policy.max_user_turns || raw_turns >= max_raw));
        if taken > 0 && full {
            break;
        }
        let size = cost(start - 1);
        if taken > 0 && bytes + size > policy.max_encoded_bytes {
            break;
        }
        start -= 1;
        bytes += size;
        user_turns += usize::from(rows[start].is_user_turn());
        raw_turns += usize::from(starts[start]);
    }
    if user_turns == 0 && policy.trim_unmatched_turn {
        start = start.max(end.saturating_sub(policy.max_items));
    }
    let oldest = &rows[start];
    let more = start > 0;
    let has_earlier_user_message = more && user_turns == 0 && {
        let steered = rows[start..end].iter().any(Row::is_human_message);
        let earlier = &rows[..start];
        prefix.user_turn
            || match steered {
                true => earlier.iter().any(Row::is_user_turn),
                false => prefix.human_message || earlier.iter().any(Row::is_human_message),
            }
    };
    let next_cursor = more.then(|| {
        Cursor {
            sequence,
            source_thread: oldest.source_thread.clone(),
            source_item: oldest.source_item.clone(),
            position: oldest.position,
            ordinal: oldest.ordinal.filter(|_| oldest.is_local()),
            inclusive: false,
            deferred_turn: deferred.is_some(),
            deferred_subagents: deferred,
        }
        .encode()
    });
    Page {
        start,
        end,
        next_cursor,
        has_earlier_user_message,
    }
}

/// Where the rows a cursor leads to end.
pub fn cursor_end(rows: &[Row], cursor: &Cursor) -> usize {
    let same = |row: &Row| {
        row.source_thread == cursor.source_thread && row.source_item == cursor.source_item
    };
    if let Some(at) = rows.iter().position(same) {
        return at + usize::from(cursor.inclusive);
    }
    // Undoing a run can take away the row a cursor names and move the others.
    let found = match cursor.ordinal {
        Some(ordinal) => rows.iter().position(|row| {
            row.is_local()
                && row.source_thread == cursor.source_thread
                && row.ordinal.is_some_and(|at| {
                    at > ordinal || (at == ordinal && row.source_item >= cursor.source_item)
                })
        }),
        None if cursor.inclusive => rows.iter().position(|row| {
            row.source_thread == cursor.source_thread
                && row.ordinal.unwrap_or(row.position) > cursor.position
        }),
        None => rows.iter().position(|row| row.position >= cursor.position),
    };
    found.unwrap_or(rows.len())
}

/// A page on the way to `through` reaches the turn that holds it.
pub fn older_policy(rows: &[Row], cursor: &Cursor, through: Option<&str>) -> Policy {
    let policy = RULES.policies.older;
    let Some(through) = through else {
        return policy;
    };
    let end = cursor_end(rows, cursor);
    let names = |row: &Row| row.message.as_deref().unwrap_or(&row.source_item) == through;
    let Some(target) = rows.iter().position(names).filter(|target| *target < end) else {
        return policy;
    };
    let turns = rows[target..end]
        .iter()
        .filter(|row| row.is_user_turn())
        .count();
    Policy {
        max_user_turns: turns + usize::from(!rows[target].is_user_turn()),
        ..RULES.policies.jump
    }
}

/// The requests a page's interrupt results answer, when they lie outside it:
/// without them a client takes a result for something else and hides it.
pub fn missing_interrupt_requests(rows: &[Row], page: &[&Row]) -> Vec<usize> {
    let runs = |kind: &str| -> HashSet<&str> {
        page.iter()
            .filter(|row| row.kind == kind)
            .filter_map(|row| row.run.as_deref())
            .collect()
    };
    let answered = runs("run_interrupt_result");
    let asked = runs("run_interrupt_request");
    rows.iter()
        .enumerate()
        .filter(|(_, row)| row.kind == "run_interrupt_request")
        .filter(|(_, row)| {
            row.run
                .as_deref()
                .is_some_and(|run| answered.contains(run) && !asked.contains(run))
        })
        .map(|(at, _)| at)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// Folds only tool calls and their like.
    Work,
    /// Also folds replies, subagents and checkpoints of a completed run.
    Turn,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Subagents {
    Normal,
    Include,
    Exclude,
}

pub struct Plan<'a> {
    pub mode: Mode,
    pub inline_limit: usize,
    pub latest_started_run: Option<&'a str>,
    pub subagents: Subagents,
    /// Only these runs fold replies, named by thread and run.
    pub only: Option<&'a HashSet<FoldRun>>,
    pub unfolded: &'a HashSet<String>,
    /// Gathers rows whose unread details could change the plan.
    pub unread: Option<&'a RefCell<HashSet<usize>>>,
}

/// Rows a client shows as one, by their places in the history; the first stays.
pub struct Group {
    pub rows: Vec<usize>,
    pub deferred_turn: bool,
    pub deferred_subagents: bool,
}

impl Group {
    /// The cursor that loads the rows, and what the row left in place says of them.
    pub fn deferred_work(&self, rows: &[Row], omitted: impl Fn(usize) -> bool) -> Value {
        let last = &rows[*self.rows.last().expect("a group has rows")];
        let at = last.ordinal.unwrap_or(last.position);
        let cursor = Cursor {
            source_thread: last.source_thread.clone(),
            source_item: last.source_item.clone(),
            position: at,
            inclusive: true,
            deferred_turn: self.deferred_turn,
            deferred_subagents: Some(self.deferred_subagents),
            ..Cursor::default()
        };
        let mut work = json!({
            "cursor": cursor.encode(),
            "itemCount": self.rows.len(),
            "lastOrdinal": at,
        });
        let hides_turn = self.rows[1..].iter().any(|row| {
            omitted(*row) && matches!(rows[*row].kind.as_str(), "assistant_message" | "subagent")
        });
        if self.deferred_turn && hides_turn {
            work["deferredTurn"] = true.into();
        }
        work
    }
}

/// A run, by the thread it is in and its id.
pub type FoldRun = (String, String);

/// The completed runs whose replies must be read to fold the page before `end`.
pub fn fold_candidates(
    rows: &[Row],
    end: usize,
    policy: &Policy,
    inline_limit: usize,
    retained: Option<&str>,
    unfolded: &HashSet<String>,
) -> Vec<FoldRun> {
    if end == 0 {
        return Vec::new();
    }
    let blocked = blocked(rows, unfolded);
    let folds_with_turn = |row: &Row| {
        row.run_completed()
            && !row.is_superseded()
            && matches!(
                row.kind.as_str(),
                "assistant_message" | "subagent" | "checkpoint"
            )
    };
    let run_of = |row: &Row| {
        let run = row.run.clone()?;
        Some((row.source_thread.clone(), run))
    };
    let mut foldable = HashSet::new();
    let mut omitted: HashSet<usize> = HashSet::new();
    for places in grouped(rows, |_, row, run| {
        !blocked.contains(run) && (row.is_foldable_work() || folds_with_turn(row))
    }) {
        let Some(first) = places.iter().position(|at| rows[*at].is_foldable_work()) else {
            continue;
        };
        let places = &places[first..];
        if places.len() <= inline_limit {
            continue;
        }
        let rest = &places[1..];
        omitted.extend(rest.iter().filter(|at| !rows[**at].is_named(retained)));
        if rest.iter().any(|at| folds_with_turn(&rows[*at])) {
            foldable.extend(run_of(&rows[places[0]]));
        }
    }
    if foldable.is_empty() {
        return Vec::new();
    }
    let before = &rows[..end];
    let starts = turn_starts(before, &Prefix::default());
    let by_turns = before.iter().any(Row::is_user_turn);
    let max_items = match by_turns {
        true => policy.max_turn_items.unwrap_or(policy.max_items),
        false => policy.max_items,
    };
    let max_raw = policy.max_raw_turns.unwrap_or(RULES.max_raw_turns);
    let mut selected = Vec::new();
    let mut select = |row: &Row| {
        if let Some(run) = run_of(row).filter(|run| foldable.contains(run))
            && !selected.contains(&run)
        {
            selected.push(run);
        }
    };
    // Whether the cursor's own row survives depends on its run too.
    if let Some(row) = rows.get(end) {
        select(row);
    }
    let (mut kept, mut user_turns, mut raw_turns) = (0, 0, 0);
    for at in (0..end).rev() {
        let full = kept >= max_items
            || (by_turns && (user_turns >= policy.max_user_turns || raw_turns >= max_raw));
        if kept > 0 && full {
            break;
        }
        select(&rows[at]);
        kept += usize::from(!omitted.contains(&at));
        user_turns += usize::from(rows[at].is_user_turn());
        raw_turns += usize::from(starts[at]);
    }
    selected
}

/// The rows `folds` accepts, by the prompt and the attempt they follow.
fn grouped(rows: &[Row], folds: impl Fn(usize, &Row, &str) -> bool) -> Vec<Vec<usize>> {
    let mut segments: HashMap<RunKey, usize> = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut known: HashMap<(RunKey, usize, &str), usize> = HashMap::new();
    for (at, row) in rows.iter().enumerate() {
        let Some(run) = row.run.as_deref() else {
            continue;
        };
        let key = (row.source_thread.as_str(), run);
        let segment = segments.entry(key).or_default();
        *segment += usize::from(row.kind == "user_message");
        if !folds(at, row, run) {
            continue;
        }
        let key = (key, *segment, row.attempt.as_deref().unwrap_or_default());
        let group = *known.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(at);
    }
    groups
}

struct RunFold {
    index: HashMap<usize, usize>,
    streams: bool,
    has_live_subagent: bool,
    terminal: Option<usize>,
    length: usize,
    kept: HashSet<String>,
}

/// Runs that were stopped or failed keep every row in sight.
fn blocked(rows: &[Row], unfolded: &HashSet<String>) -> HashSet<String> {
    let stops = |row: &&Row| match row.kind.as_str() {
        "run_interrupt_request" | "run_interrupt_result" => row.status != "cancelled",
        "error" => row.status == "failed" && !row.has_parent,
        _ => false,
    };
    rows.iter()
        .filter(stops)
        .filter_map(|row| row.run.clone())
        .chain(unfolded.iter().cloned())
        .collect()
}

type RunKey<'a> = (&'a str, &'a str);

fn run_folds<'a>(
    rows: &'a [Row],
    blocked: &HashSet<String>,
    plan: &Plan,
) -> HashMap<RunKey<'a>, RunFold> {
    let mut by_run: HashMap<RunKey, Vec<usize>> = HashMap::new();
    for (at, row) in rows.iter().enumerate() {
        let Some(run) = row.run.as_deref() else {
            continue;
        };
        let wanted =
            |only: &HashSet<FoldRun>| only.contains(&(row.source_thread.clone(), run.to_owned()));
        if row.run_completed() && !blocked.contains(run) && plan.only.is_none_or(wanted) {
            by_run
                .entry((&row.source_thread, run))
                .or_default()
                .push(at);
        }
    }
    by_run
        .into_iter()
        .map(|(key, places)| (key, run_fold(rows, &places, plan)))
        .collect()
}

fn run_fold(rows: &[Row], places: &[usize], plan: &Plan) -> RunFold {
    let (mut streams, mut has_live_subagent, mut has_async) = (false, false, false);
    let mut blank_fallback = None;
    let (mut entries, mut entry_places) = (Vec::new(), Vec::new());
    let mut finals = Vec::new();
    for (index, at) in places.iter().enumerate() {
        let row = &rows[*at];
        if row.kind == "assistant_message" {
            streams |= row.streaming;
            if row.phase.as_deref() == Some("final_answer") {
                finals.push(row.source_item.clone());
            }
            if !row.is_withdrawn_reply() {
                if !row.asynchronous {
                    blank_fallback = Some(index);
                } else if !row.is_blank_reply() {
                    has_async = true;
                }
            }
        } else if row.kind == "subagent" && !is_terminal(&row.status) {
            has_live_subagent = true;
        }
        if let Some(entry) = row.reply_entry() {
            entries.push(entry);
            entry_places.push(index);
        }
    }
    let terminal = replies::last_reply(&entries)
        .map(|entry| entry_places[entry])
        .or(blank_fallback.filter(|_| !has_async));
    let unread = Unread::default();
    let mut kept = replies::retained(&entries, &unread);
    kept.extend(replies::steer_answers(&entries, &unread));
    kept.extend(terminal.map(|index| rows[places[index]].source_item.clone()));
    kept.extend(finals);
    if let Some(wanted) = plan.unread {
        let unread = unread.into_inner();
        wanted
            .borrow_mut()
            .extend(unread.into_iter().map(|entry| places[entry_places[entry]]));
    }
    RunFold {
        index: places
            .iter()
            .enumerate()
            .map(|(index, at)| (*at, index))
            .collect(),
        streams,
        has_live_subagent,
        terminal,
        length: places.len(),
        kept,
    }
}

/// The groups of rows long enough to be shown as one.
pub fn plan_groups(rows: &[Row], plan: &Plan) -> Vec<Group> {
    let blocked = blocked(rows, plan.unfolded);
    let turn = plan.mode == Mode::Turn;
    let folds = match turn {
        true => run_folds(rows, &blocked, plan),
        false => HashMap::new(),
    };
    let folds_turn_row = |at: usize, row: &Row, run: &str| {
        if !turn || row.is_superseded() {
            return false;
        }
        let Some(fold) = folds.get(&(row.source_thread.as_str(), run)) else {
            return false;
        };
        let before_last = fold
            .index
            .get(&at)
            .is_some_and(|index| *index < fold.terminal.unwrap_or(fold.length));
        if fold.streams || !before_last {
            return false;
        }
        match row.kind.as_str() {
            "assistant_message" => {
                row.status == "completed"
                    && !row.streaming
                    && !row.asynchronous
                    && !row.has_attachments
                    && !fold.kept.contains(&row.source_item)
            }
            "subagent" => match plan.subagents {
                Subagents::Exclude => false,
                Subagents::Include => !row.workflow_subagent,
                Subagents::Normal => {
                    !fold.has_live_subagent
                        && is_terminal(&row.status)
                        && !row.workflow_subagent
                        && plan.latest_started_run != Some(run)
                }
            },
            "checkpoint" => fold.terminal.is_some(),
            _ => false,
        }
    };
    let groups = grouped(rows, |at, row, run| {
        !blocked.contains(run) && (row.is_foldable_work() || folds_turn_row(at, row, run))
    });
    groups
        .into_iter()
        .filter_map(|mut places| {
            // A client looks for the fold on a work row, and merges from there on.
            let first = places.iter().position(|at| rows[*at].is_foldable_work())?;
            places.drain(..first);
            (places.len() > plan.inline_limit).then(|| Group {
                deferred_turn: turn && places.iter().any(|at| !rows[*at].is_work()),
                deferred_subagents: turn && places.iter().any(|at| rows[*at].kind == "subagent"),
                rows: places,
            })
        })
        .collect()
}

/// The rows a fold's cursor leads to, or none when it names nothing here.
pub fn deferred_page(
    rows: &[Row],
    cursor: &Cursor,
    through: Option<&str>,
    anchor: Option<&Row>,
) -> Option<Vec<usize>> {
    let end = cursor_end(rows, cursor);
    let start = through.and_then(|through| rows.iter().position(|row| row.source_item == through));
    if start.is_some_and(|start| start >= end) {
        return None;
    }
    let Some(anchor) = start.map(|start| &rows[start]).or(anchor) else {
        // Retention deleted the fold's first row; the rest of its run stands in.
        let left: Vec<usize> = (0..end)
            .filter(|at| rows[*at].source_thread == cursor.source_thread)
            .collect();
        let run = left.last().and_then(|at| rows[*at].run.as_deref());
        return Some(
            left.into_iter()
                .filter(|at| rows[*at].run.as_deref() == run)
                .filter(|at| cursor.deferred_turn || rows[*at].is_work())
                .collect(),
        );
    };
    if cursor.deferred_turn {
        let start = start?;
        let only = anchor
            .run
            .clone()
            .map(|run| (anchor.source_thread.clone(), run))
            .into_iter()
            .collect();
        let groups = plan_groups(
            rows,
            &Plan {
                mode: Mode::Turn,
                inline_limit: 0,
                latest_started_run: None,
                subagents: match cursor.deferred_subagents {
                    Some(false) => Subagents::Exclude,
                    _ => Subagents::Include,
                },
                only: Some(&only),
                unfolded: &HashSet::new(),
                unread: None,
            },
        );
        let group = groups.into_iter().find(|group| {
            let first = &rows[group.rows[0]];
            first.source_thread == anchor.source_thread && first.source_item == anchor.source_item
        })?;
        return Some(
            group
                .rows
                .into_iter()
                .filter(|at| (start..end).contains(at))
                .collect(),
        );
    }
    Some(
        (start.unwrap_or(0)..end)
            .filter(|at| {
                let row = &rows[*at];
                row.source_thread == anchor.source_thread
                    && row.run == anchor.run
                    && row.attempt == anchor.attempt
                    && row.is_work()
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::CASES;

    fn history(case: &Value) -> Vec<Row> {
        case["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let item = &row["item"];
                Row {
                    run_status: text(&item["runStatus"]),
                    attempt: text(&item["attemptId"]),
                    attempt_status: text(&item["attemptStatus"]),
                    persistent_output: item["persistentOutput"] == true,
                    workflow_subagent: item["isWorkflowSubagent"] == true,
                    ..Row::of(
                        row["position"].as_i64().unwrap(),
                        row["visibility"].as_str().unwrap(),
                        row["sourceThreadId"].as_str().unwrap(),
                        row["sourceItemId"].as_str().unwrap(),
                        item,
                    )
                }
            })
            .collect()
    }

    #[test]
    fn the_same_rows_fold_as_in_the_original() {
        let nothing = HashSet::new();
        for (index, case) in CASES["folds"].as_array().unwrap().iter().enumerate() {
            let rows = history(case);
            let groups = plan_groups(
                &rows,
                &Plan {
                    mode: match case["mode"] == "turn" {
                        true => Mode::Turn,
                        false => Mode::Work,
                    },
                    inline_limit: case["inlineLimit"].as_u64().unwrap() as usize,
                    latest_started_run: Some("r1"),
                    subagents: Subagents::Normal,
                    only: None,
                    unfolded: &nothing,
                    unread: None,
                },
            );
            let groups: Vec<Value> = groups
                .iter()
                .map(|group| {
                    json!({
                        "rows": group.rows,
                        "deferredTurn": group.deferred_turn,
                        "deferredSubagents": group.deferred_subagents,
                    })
                })
                .collect();
            assert_eq!(Value::from(groups), case["groups"], "case {index}");
        }
    }

    #[test]
    fn a_page_holds_the_rows_the_original_picks() {
        for (index, case) in CASES["folds"].as_array().unwrap().iter().enumerate() {
            let page = &case["page"];
            let Some(cursor) = page["cursor"].as_str() else {
                continue;
            };
            let rows = history(case);
            let read = Cursor::decode(cursor).unwrap();
            assert_eq!(read.encode(), cursor);
            let policy: Policy = serde_json::from_value(page["policy"].clone()).unwrap();
            let end = cursor_end(&rows, &read);
            let taken = select(
                &rows,
                end,
                7,
                &policy,
                |at| at % 5 + 1,
                None,
                &Prefix::default(),
            );
            let ids: Vec<&str> = rows[taken.start..taken.end]
                .iter()
                .map(|row| row.source_item.as_str())
                .collect();
            assert_eq!(json!(ids), page["ids"], "case {index}");
            assert_eq!(json!(taken.next_cursor), page["next"], "case {index}");
            assert_eq!(
                json!(taken.has_earlier_user_message),
                page["earlier"],
                "case {index}"
            );
        }
    }
}
