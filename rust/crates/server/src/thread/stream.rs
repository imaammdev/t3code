//! What a client is sent when it opens a thread, over the socket and over HTTP.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::bounded::{self, Bounded};
use super::coalesce::coalesce;
use super::follow::Encoder;
use super::paging::Mode;
use super::rules::RULES;
use super::store::{self, Reader, Snapshot, ThreadError, Window};
use crate::events::{Event, Events, limits, pruned_through};
use crate::shell::{Cursor, Object, ReadError, holds_cursor, newest_log};

/// The shorter forms a client says it can read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Accepts {
    pub defer: Option<Mode>,
    pub compact_turn_items: bool,
    pub deduped_bodies: bool,
    pub compact_ids: bool,
    pub compact_item_bodies: bool,
    pub pruned_messages: bool,
    pub history_gap: bool,
}

impl Accepts {
    /// Reads the flags, which the socket and HTTP name differently.
    pub fn read(work: bool, turns: bool) -> Self {
        Self {
            defer: match (work, turns) {
                (false, _) => None,
                (true, false) => Some(Mode::Work),
                (true, true) => Some(Mode::Turn),
            },
            ..Self::default()
        }
    }
}

/// Replaces the ids of a document's records with their places in one list.
fn intern(container: &mut Value) -> Vec<Value> {
    struct Table {
        ids: Vec<Value>,
        places: HashMap<Value, usize>,
    }
    impl Table {
        fn refer(&mut self, value: &mut Value) {
            if !(value.is_string() || value.is_number()) {
                return;
            }
            let id = value.take();
            let place = self.places.get(&id).copied().unwrap_or_else(|| {
                self.ids.push(id.clone());
                self.places.insert(id, self.ids.len() - 1);
                self.ids.len() - 1
            });
            *value = place.into();
        }

        fn record(&mut self, record: &mut Object) {
            for (key, value) in record {
                match value {
                    value if key == "id" || key.ends_with("Id") => self.refer(value),
                    Value::Array(list) if key.ends_with("Ids") => {
                        list.iter_mut().for_each(|id| self.refer(id));
                    }
                    Value::Object(item) if key == "item" => self.record(item),
                    _ => {}
                }
            }
        }
    }
    let mut table = Table {
        ids: Vec::new(),
        places: HashMap::new(),
    };
    for value in container
        .as_object_mut()
        .into_iter()
        .flat_map(Object::values_mut)
    {
        match value {
            Value::Array(records) => {
                for record in records.iter_mut().filter_map(Value::as_object_mut) {
                    table.record(record);
                }
            }
            Value::Object(record) => table.record(record),
            _ => {}
        }
    }
    table.ids
}

/// Interns the ids of the page itself, whose lists of records sit at its top.
pub fn intern_page(page: &mut Value) {
    let ids = intern(page);
    page["ids"] = ids.into();
}

/// The bounded snapshot's fields, in the contract's order.
fn bounded_fields(
    connection: &Connection,
    thread: &str,
    accepts: Accepts,
    snapshot: &mut Object,
    encoder: Option<&mut Encoder>,
) -> Result<(), ThreadError> {
    let window = Window {
        row_limit: RULES.snapshot_row_limit,
        user_turn_limit: Some(RULES.policies.page.max_user_turns as i64),
        defer: accepts.defer,
        prune_messages: accepts.pruned_messages,
        ..Window::default()
    };
    let mut read = store::snapshot_window(connection, thread, &window, accepts.history_gap)?;
    read.projection.project();
    let sequence = read.sequence;
    let Bounded {
        mut projection,
        cursor,
        has_more,
        latest_ordinal,
        gap_cursor,
    } = bounded::bound(read, accepts.pruned_messages);
    if accepts.compact_item_bodies {
        projection.compact();
    }
    if accepts.deduped_bodies {
        projection.dedupe();
    }
    let omitted = accepts.compact_turn_items && projection.omit_shown();
    let mut projection = projection.encode()?;
    if let Some(encoder) = encoder {
        encoder.seed(&projection, omitted);
    }
    let ids = accepts.compact_ids.then(|| intern(&mut projection));
    let mut set = |key: &str, value: Value| snapshot.insert(key.into(), value);
    set("snapshotSequence", sequence.into());
    set("projection", projection);
    set("historyCursor", cursor.into());
    set("hasMoreHistory", has_more.into());
    set("latestLocalTurnOrdinal", latest_ordinal.into());
    if let Some(cursor) = gap_cursor {
        set("historyGapCursor", cursor.into());
    }
    if omitted {
        set("turnItemsOmitLocalVisible", true.into());
    }
    if let Some(ids) = ids {
        set("ids", ids.into());
    }
    Ok(())
}

/// All of a thread, for a client that asks for no bound.
fn whole_fields(
    connection: &Connection,
    thread: &str,
    accepts: Accepts,
    snapshot: &mut Object,
    encoder: Option<&mut Encoder>,
) -> Result<(), ThreadError> {
    let Snapshot {
        mut projection,
        sequence,
        ..
    } = store::snapshot(connection, thread)?;
    projection.project();
    if accepts.compact_item_bodies {
        projection.compact();
    }
    if accepts.deduped_bodies {
        projection.dedupe();
    }
    let projection = projection.encode()?;
    if let Some(encoder) = encoder {
        encoder.seed(&projection, false);
    }
    snapshot.insert("snapshotSequence".into(), sequence.into());
    snapshot.insert("projection".into(), projection);
    Ok(())
}

/// Everything a client at `cursor` missed, or None when it needs a new snapshot.
fn missed(
    connection: &Connection,
    thread: &str,
    cursor: &Cursor,
) -> Result<Option<(Events, i64)>, ReadError> {
    let limits = limits();
    let after = cursor.sequence;
    let newest = store::latest_sequence(connection, thread)?;
    if !holds_cursor(connection, cursor)? || after > newest {
        return Ok(None);
    }
    // An idle thread's cursor is at its own last event, so nothing is replayed.
    if after == newest {
        return Ok(Some((Events::new(), newest)));
    }
    if after < pruned_through(connection)? {
        return Ok(None);
    }
    let mut reader = Reader::new(connection, thread);
    reader
        .bind("afterSequence", after)
        .bind("throughSequence", newest)
        .bind("eventLimit", limits.replay_events as i64 + 1);
    let stats = reader.row("replayStats")?;
    let count = |key: &str| stats[key].as_i64().unwrap_or(0);
    if count("eventCount") > limits.replay_events as i64
        || count("rawPayloadBytes") > limits.replay_stored_bytes
    {
        return Ok(None);
    }
    // One made again under its old id starts over, unless it is gone too.
    if count("hasCreateEvent") != 0
        && let Ok(stored) = store::stored_thread(connection, thread)
        && stored["deletedAt"].is_null()
    {
        return Ok(None);
    }
    let mut events = Events::new();
    for row in reader.rows("replayEvents")? {
        events.extend(Event::stored(&row)?.map(Arc::new));
    }
    if let Some(deleted) = events
        .iter()
        .rposition(|event| event.kind() == "thread.deleted")
    {
        events.drain(..deleted);
    }
    let events = coalesce(events);
    let bytes: usize = events.iter().map(|event| event.bytes()).sum();
    let fits = events.len() <= limits.replay_events && bytes <= limits.replay_bytes;
    Ok(fits.then_some((events, newest)))
}

/// What a thread's stream starts with, and the last event that covers.
pub struct Opening {
    pub items: Vec<Value>,
    pub through: i64,
}

/// The items `orchestration.subscribeThread` opens with: what the client
/// missed, or the thread as it is now.
pub fn opening(
    connection: &Connection,
    payload: &Value,
    encoder: &mut Encoder,
) -> Result<Opening, ThreadError> {
    let flag = |key: &str| payload[key] == true;
    let thread = store::text(&payload["threadId"]);
    let event_log_id = payload["eventLogId"].as_str();
    let missed = match payload["afterSequence"].as_i64() {
        None => None,
        Some(sequence) => {
            let event_log_id = event_log_id.map(str::to_owned);
            let cursor = Cursor {
                sequence,
                event_log_id,
            };
            missed(connection, thread, &cursor)?
        }
    };
    let (mut items, through) = match missed {
        Some((events, through)) => {
            let items = events.iter().map(|event| event.item.clone()).collect();
            (encoder.encode(items)?, through)
        }
        None => {
            let is_bounded = flag("acceptBoundedSnapshot");
            let accepts = Accepts {
                compact_turn_items: flag("acceptCompactTurnItems"),
                deduped_bodies: flag("acceptDedupedBodies"),
                compact_ids: flag("acceptCompactIds"),
                compact_item_bodies: flag("acceptCompactItemBodies"),
                pruned_messages: is_bounded && flag("acceptPrunedOffWindowMessages"),
                history_gap: flag("acceptHistoryGap"),
                ..Accepts::read(flag("acceptDeferredWork"), flag("acceptDeferredTurns"))
            };
            let mut item = Object::new();
            item.insert("kind".into(), "snapshot".into());
            let encoder = Some(encoder);
            match is_bounded {
                true => bounded_fields(connection, thread, accepts, &mut item, encoder)?,
                false => whole_fields(connection, thread, accepts, &mut item, encoder)?,
            }
            let through = item["snapshotSequence"].as_i64().unwrap_or(0);
            (vec![item.into()], through)
        }
    };
    if flag("requestCompletionMarker") {
        let mut marker = json!({ "kind": "synchronized" });
        if let Some(log) = newest_log(connection)?
            && event_log_id != Some(&log)
        {
            marker["eventLogId"] = log.into();
        }
        items.push(marker);
    }
    Ok(Opening { items, through })
}

/// A bounded snapshot as HTTP sends it, and the tag that names its content.
pub struct TaggedSnapshot {
    pub etag: String,
    pub body: String,
}

pub fn http_bounded(
    connection: &Connection,
    thread: &str,
    accepts: Accepts,
) -> Result<TaggedSnapshot, ThreadError> {
    let mut snapshot = Object::new();
    bounded_fields(connection, thread, accepts, &mut snapshot, None)?;
    let json = Value::Object(snapshot).to_string();
    let hash = Sha256::digest(json.as_bytes());
    let hash: String = hash[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // Left out of the tag, so an unchanged thread still answers 304 after a restart.
    let log = newest_log(connection)?;
    Ok(TaggedSnapshot {
        etag: format!("W/\"tbs-{hash}\""),
        body: format!("{{\"eventLogId\":{},{}", json!(log), &json[1..]),
    })
}

/// All of a thread as HTTP sends it.
pub fn http_whole(connection: &Connection, thread: &str) -> Result<Value, ThreadError> {
    let mut snapshot = Object::new();
    whole_fields(connection, thread, Accepts::default(), &mut snapshot, None)?;
    Ok(snapshot.into())
}
