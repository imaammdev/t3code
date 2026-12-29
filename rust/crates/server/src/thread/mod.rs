//! One thread as a client opens it: its records, and the newest part of its
//! timeline. Read with the original server's own SQL from the tables it keeps,
//! read-only; what the original does to those rows in code is ported here.

mod bounded;
pub(crate) mod coalesce;
mod codec;
mod deltas;
mod follow;
mod history;
mod memory;
mod output;
mod paging;
mod reads;
mod replies;
mod rules;
mod store;
mod stream;
mod text;
mod visibility;
mod wire;

use std::collections::HashMap;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use rusqlite::Connection;
use serde_json::{Value, json};
use wire_rpc::{Failure, StreamItem};

use crate::contract_data::js_trim;
use crate::live::{Hub, ThreadInbox};
use crate::shell::{self, ShellStore};
pub use codec::{is_record, read as read_record, write};
use follow::Encoder;
use paging::{Cursor, Mode};
pub(crate) use store::query;
pub use store::{ThreadError, latest_sequence, stored_thread, text};
use stream::{Accepts, TaggedSnapshot};

/// Questions the exporter put to the original, with its answers.
#[cfg(test)]
static CASES: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(contract::THREAD_CASES_JSON).expect("contract data")
});

/// The error the original wraps around a thread it could not read.
fn unread(thread: &str, cause: Value) -> Value {
    json!({
        "name": "OrchestratorProjectionError",
        "message": format!("Failed to load orchestration projection for thread {thread}."),
        "cause": cause,
    })
}

/// The error of a thread that is not there.
pub fn not_found(thread: &str) -> Value {
    let cause = json!({
        "name": "ProjectionStoreThreadNotFoundError",
        "message": format!("No orchestration projection exists for thread {thread}."),
    });
    unread(thread, cause)
}

/// The typed error of the methods that read one thread, with the causes the
/// original names.
fn failed(thread: &str, message: String, error: &ThreadError) -> Failure {
    let cause = match error {
        ThreadError::NotFound => not_found(thread),
        ThreadError::Read(error) => {
            eprintln!("{message}: {error}");
            let cause = json!({
                "name": "ProjectionStoreReadError",
                "message": format!("Failed to read orchestration projection for thread {thread}."),
            });
            unread(thread, cause)
        }
    };
    Failure::Fail(json!({
        "_tag": "OrchestrationV2GetThreadProjectionError",
        "threadId": thread,
        "message": message,
        "cause": cause,
    }))
}

fn read<T>(
    store: &ShellStore,
    from: impl FnOnce(&Connection) -> Result<T, ThreadError>,
) -> Result<T, ThreadError> {
    store
        .read(|connection| Ok(from(connection)))
        .unwrap_or_else(|error| Err(ThreadError::Read(error)))
}

/// What an event carries, as the original projects it before any client's
/// stream shortens it further.
pub fn event_payload(kind: &str, root: &str, mut payload: Value) -> Result<Value, String> {
    match kind {
        "turn-item.updated" => {
            wire::project_item(&mut payload);
            return wire::write_item(&payload);
        }
        "context-handoff.updated" => wire::project_handoff(&mut payload),
        "checkpoint.captured" => wire::project_checkpoint(&mut payload),
        _ => {}
    }
    codec::write(root, &payload)
}

/// `orchestration.subscribeThread`: the thread, or what a client that returns
/// missed of it, then every event as it is committed.
pub fn subscribe(
    store: Arc<ShellStore>,
    hub: Arc<Hub>,
    mut payload: Value,
) -> impl Stream<Item = StreamItem> + Send + 'static {
    let opening = async move {
        let thread = js_trim(text(&payload["threadId"])).to_owned();
        payload["threadId"] = thread.as_str().into();
        // Before the thread is read, so that nothing committed meanwhile is missed.
        let inbox = hub.follow_thread(&thread);
        let mut encoder = Encoder::new(&payload);
        let open = move || {
            let opened = read(&store, |connection| {
                stream::opening(connection, &payload, &mut encoder)
            });
            opened
                .map(|opening| (opening, encoder))
                .map_err(|error| not_loaded(&payload, &error))
        };
        let opened = tokio::task::spawn_blocking(open)
            .await
            .unwrap_or_else(|panic| Err(Failure::Die(panic.to_string().into())));
        let (opening, encoder) = match opened {
            Ok(opened) => opened,
            Err(failure) => return futures::stream::iter([Err(failure)]).left_stream(),
        };
        inbox.follow_from(opening.through);
        futures::stream::iter(opening.items.into_iter().map(Ok))
            .chain(follow_live(thread, inbox, encoder))
            .right_stream()
    };
    futures::stream::once(opening).flatten()
}

fn follow_live(
    thread: String,
    inbox: Arc<ThreadInbox>,
    encoder: Encoder,
) -> impl Stream<Item = StreamItem> + Send {
    let state = Some((thread, inbox, encoder));
    futures::stream::unfold(state, |state| async move {
        let (thread, inbox, mut encoder) = state?;
        let next = match inbox.next().await {
            Ok(events) => {
                let items = events.iter().map(|event| event.item.clone()).collect();
                encoder.encode(items).map_err(|error| error.to_string())
            }
            Err(overflow) => Err(overflow.to_string()),
        };
        let (items, state) = match next {
            Ok(items) => (
                items.into_iter().map(Ok).collect(),
                Some((thread, inbox, encoder)),
            ),
            Err(reason) => {
                let message = format!("Failed while streaming orchestration V2 thread {thread}");
                eprintln!("{message}: {reason}");
                let failure = Failure::Fail(json!({
                    "_tag": "OrchestrationV2GetThreadProjectionError",
                    "threadId": thread,
                    "message": message,
                    "cause": { "name": "LiveStreamBufferError", "message": reason },
                }));
                (vec![Err(failure)], None)
            }
        };
        Some((futures::stream::iter(items), state))
    })
    .flatten()
}

pub fn projection(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    read(store, |connection| reads::projection(connection, payload))
        .map_err(|error| not_loaded(payload, &error))
}

fn not_loaded(payload: &Value, error: &ThreadError) -> Failure {
    let thread = store::text(&payload["threadId"]);
    let message = format!("Failed to load orchestration V2 thread {thread}");
    failed(thread, message, error)
}

pub fn turn_item(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    let thread = store::text(&payload["threadId"]);
    let item = store::text(&payload["itemId"]);
    read(store, |connection| {
        reads::turn_item(connection, thread, item)
    })
    .map_err(|error| failed(thread, "Failed to load turn item".into(), &error))
}

pub fn titles(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    store
        .read(|connection| Ok(reads::titles(connection, &payload["threadIds"])))
        .flatten()
        .map_err(|error| shell::failed("Failed to load thread titles", &error))
}

pub fn link_metadata(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    store
        .read(|connection| Ok(reads::link_metadata(connection, &payload["threadIds"])))
        .flatten()
        .map_err(|error| shell::failed("Failed to load thread link metadata", &error))
}

/// `GET /api/orchestration/threads/:threadId`.
pub fn http_whole(store: &ShellStore, thread: &str) -> Result<Value, ThreadError> {
    read(store, |connection| stream::http_whole(connection, thread))
}

fn is_set(query: &HashMap<String, String>, key: &str) -> bool {
    query.get(key).is_some_and(|value| value == "1")
}

fn http_accepts(query: &HashMap<String, String>) -> Accepts {
    let set = |key: &str| is_set(query, key);
    Accepts {
        compact_turn_items: set("compactTurnItems"),
        deduped_bodies: set("dedupeBodies"),
        compact_ids: set("compactIds"),
        compact_item_bodies: set("compactItemBodies"),
        pruned_messages: set("pruneOffWindowMessages"),
        history_gap: set("historyGap"),
        ..Accepts::read(set("deferWork"), set("deferTurns"))
    }
}

/// `GET /api/orchestration/threads/:threadId/bounded`.
pub fn http_bounded(
    store: &ShellStore,
    thread: &str,
    query: &HashMap<String, String>,
) -> Result<TaggedSnapshot, ThreadError> {
    read(store, |connection| {
        stream::http_bounded(connection, thread, http_accepts(query))
    })
}

/// Whether a page's query fits the contract. One that does not is refused
/// before any handler runs, with an empty answer.
pub fn is_history_query(query: &HashMap<String, String>) -> bool {
    let blank = |key: &str| query.get(key).map(|text| js_trim(text).is_empty());
    let within = |key: &str, known: &[&str]| {
        let given = query.get(key).map(String::as_str);
        given.is_none_or(|given| known.contains(&given))
    };
    blank("cursor") == Some(false)
        && blank("throughEntryId") != Some(true)
        && within("throughStart", &["1"])
        && within("view", &["conversation", "activity", "work"])
}

/// `GET /api/orchestration/threads/:threadId/history`. None when the cursor
/// cannot be read.
pub fn http_history(
    store: &ShellStore,
    thread: &str,
    query: &HashMap<String, String>,
) -> Option<Result<Value, ThreadError>> {
    let cursor = Cursor::decode(js_trim(query.get("cursor")?))?;
    let accepts = http_accepts(query);
    let view = query.get("view").map(String::as_str);
    let conversation = view == Some("conversation");
    let request = history::Request {
        through: query.get("throughEntryId").map(|id| js_trim(id)),
        conversation,
        work: view == Some("work"),
        defer: match accepts.defer {
            Some(Mode::Turn) if conversation => Some(Mode::Work),
            defer => defer,
        },
        detach: is_set(query, "detach"),
        from_start: is_set(query, "throughStart"),
    };
    Some(read(store, |connection| {
        history::page(connection, thread, cursor, request, accepts)
    }))
}

#[cfg(test)]
mod tests;
