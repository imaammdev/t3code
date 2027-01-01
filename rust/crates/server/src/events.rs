//! What the event log holds, as the streams that follow it send it on.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};

use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::shell::{Object, ReadError, document};
use crate::thread::{self, text};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Limits {
    pub batch: usize,
    pub resume_gap: i64,
    pub resume_bytes: i64,
    pub resume_rows: usize,
    pub resend_ms: i64,
    pub patch_fields: usize,
    pub tracked_threads: usize,
    pub retained_aggregates: usize,
    pub replay_events: usize,
    pub replay_bytes: usize,
    pub replay_stored_bytes: i64,
    pub delta_memory: usize,
    pub pending_updates: usize,
    pub buffered_items: usize,
    pub buffered_bytes: usize,
    pub body_memory: usize,
    pub window_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    limits: Limits,
    /// Names the row that says how much of the log's start is gone.
    pruned_through: String,
    acknowledged: Vec<String>,
}

static DATA: LazyLock<Data> =
    LazyLock::new(|| serde_json::from_str(contract::LIVE_JSON).expect("contract data"));

pub(crate) fn limits() -> &'static Limits {
    &DATA.limits
}

/// The last event deleted to keep the log short. Cursors before it missed some.
pub(crate) fn pruned_through(connection: &Connection) -> Result<i64, rusqlite::Error> {
    let found = connection
        .query_row(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata
             WHERE projection_name = ?1",
            [&DATA.pruned_through],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.unwrap_or(0))
}

/// Which record each type of event carries, and the fields beside it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shapes {
    events: HashMap<String, String>,
    event_fields: Vec<String>,
}

static SHAPES: LazyLock<Shapes> =
    LazyLock::new(|| serde_json::from_str(contract::THREAD_CODECS_JSON).expect("contract data"));

/// The codec of what an event carries. None for a type this server does not know.
pub(crate) fn record_of(kind: &str) -> Option<&'static str> {
    SHAPES.events.get(kind).map(String::as_str)
}

/// What an event means to the shell, which shows less than the thread.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ShellEffect {
    /// Whether it can change the thread's row.
    pub changes_row: bool,
    /// The same, for the row of a subagent, which shows less.
    pub changes_subagent_row: bool,
    /// Whether a client waits to see it before it trusts its own guess.
    pub acknowledges: bool,
    pub creates_subagent: bool,
}

impl ShellEffect {
    fn of(kind: &str, payload: &Value) -> Self {
        let changes_row = match kind {
            "message.updated" => payload["role"] == "user",
            "node.updated" => payload["kind"] == "root_turn" && payload["runId"].is_null(),
            "provider-turn.updated" => false,
            "plan.updated" => payload["kind"] == "proposed_plan",
            _ => true,
        };
        let changes_subagent_row = changes_row
            && match kind {
                "message.updated" => false,
                "turn-item.updated" => matches!(
                    text(&payload["type"]),
                    "secret_request" | "link_request" | "user_message"
                ),
                _ => true,
            };
        Self {
            changes_row,
            changes_subagent_row,
            acknowledges: DATA.acknowledged.iter().any(|known| known == kind),
            creates_subagent: kind == "thread.created"
                && payload["lineage"]["relationshipToParent"] == "subagent",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Subject {
    Project { deleted: bool },
    Thread(ShellEffect),
}

/// One event of the log.
#[derive(Debug)]
pub(crate) struct Event {
    pub sequence: i64,
    /// The project or thread it is about.
    pub id: String,
    pub subject: Subject,
    /// The item a thread's stream sends for it. Null for a project's.
    pub item: Value,
    bytes: OnceLock<usize>,
}

impl Event {
    pub fn project(sequence: i64, id: &str, kind: &str) -> Self {
        Self {
            sequence,
            id: id.to_owned(),
            subject: Subject::Project {
                deleted: kind == "project.deleted",
            },
            item: Value::Null,
            bytes: OnceLock::new(),
        }
    }

    /// Reads a row of the log. None for a type this server does not know.
    pub fn stored(row: &Object) -> Result<Option<Self>, ReadError> {
        let column = |key: &str| text(&row[key]);
        let (id, kind) = (column("stream_id"), column("event_type"));
        let sequence = row["sequence"].as_i64().unwrap_or(0);
        if column("aggregate_kind") == "project" {
            return Ok(Some(Self::project(sequence, id, kind)));
        }
        let payload = document(&row["payload_json"], "an event")?;
        let metadata = document(&row["metadata_json"], "an event's metadata")?;
        let at = (&row["event_id"], &row["occurred_at"]);
        Self::thread(sequence, kind, id, at, metadata, &payload)
    }

    /// An event about a thread. `at` holds its id and when it occurred.
    pub fn thread(
        sequence: i64,
        kind: &str,
        id: &str,
        at: (&Value, &Value),
        fields: Value,
        payload: &Value,
    ) -> Result<Option<Self>, ReadError> {
        Self::about(sequence, kind, id, at, fields, payload, false)
    }

    /// One that just happened. Unlike one read from the log, it is sent as it
    /// was written: without what a reader fills in.
    pub fn live(
        sequence: i64,
        kind: &str,
        id: &str,
        at: (&Value, &Value),
        fields: Value,
        payload: &Value,
    ) -> Result<Option<Self>, ReadError> {
        Self::about(sequence, kind, id, at, fields, payload, true)
    }

    fn about(
        sequence: i64,
        kind: &str,
        id: &str,
        at: (&Value, &Value),
        mut fields: Value,
        payload: &Value,
        as_written: bool,
    ) -> Result<Option<Self>, ReadError> {
        let Some(root) = record_of(kind) else {
            return Ok(None);
        };
        let unread = |reason: String| ReadError::Document(format!("event {sequence}: {reason}"));
        let written = payload;
        let payload = thread::read_record(root, payload).map_err(unread)?;
        let subject = Subject::Thread(ShellEffect::of(kind, &payload));
        fields["id"] = at.0.clone();
        fields["threadId"] = id.into();
        fields["occurredAt"] = at.1.clone();
        fields["type"] = kind.into();
        let mut event = Object::new();
        for key in &SHAPES.event_fields {
            if let Some(value) = fields.get(key) {
                event.insert(key.clone(), value.clone());
            }
        }
        let filled = |field: &String| as_written && written.get(field).is_none();
        let filled: Vec<String> = (payload.as_object().into_iter())
            .flat_map(|fields| fields.keys().filter(|field| filled(field)).cloned())
            .collect();
        let mut payload = thread::event_payload(kind, root, payload).map_err(unread)?;
        if let Some(fields) = payload.as_object_mut() {
            fields.retain(|field, value| {
                // The original looks for these at the end of a turn, and tells
                // of none by saying so.
                let is_told = kind == "provider-thread.updated"
                    && field == "pendingBackgroundTasks"
                    && written["status"] == "idle";
                if is_told && filled.contains(field) {
                    *value = Value::Null;
                }
                is_told || !filled.contains(field)
            });
        }
        event.insert("payload".into(), payload);
        Ok(Some(Self {
            sequence,
            id: id.to_owned(),
            subject,
            item: json!({ "kind": "event", "sequence": sequence, "event": event }),
            bytes: OnceLock::new(),
        }))
    }

    pub fn kind(&self) -> &str {
        text(&self.item["event"]["type"])
    }

    /// What it costs a reader that has yet to take it.
    pub fn bytes(&self) -> usize {
        *self.bytes.get_or_init(|| self.item.to_string().len())
    }
}

/// Events as a commit wrote them, in the order it did.
pub(crate) type Events = Vec<Arc<Event>>;
