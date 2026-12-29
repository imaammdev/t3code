//! The application shell: every project, and one summary row per thread, which
//! is what a client's sidebar shows.
//!
//! The rows are read with the original server's own SQL (exported to
//! `contract/schema/shell-queries.json`) from the tables it keeps, read-only.
//! What the original does to those rows in code is ported here.

mod background;
mod store;
mod thread;
mod tools;
mod trim;
mod wire;

use std::sync::{Arc, LazyLock};

use futures::stream::{self, Stream, StreamExt};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use wire_rpc::{Failure, StreamItem};

pub use store::ShellStore;
pub(crate) use store::{
    Param, Query, ReadError, holds_cursor, newest_log, open_to_read, rows, run, with_placeholders,
};
pub(crate) use thread::{document, model_selection};
pub(crate) use tools::{MAX_PARSED_BYTES, t3_tool, unwrap_result};
pub use wire::WireOptions;

pub(crate) type Object = Map<String, Value>;

struct Contract {
    schema_version: Value,
    /// Each shell field in wire order, with the rule a compact row leaves it out by.
    thread_fields: Object,
    project_fields: Object,
    pending_task_fields: Vec<String>,
    t3_tools: Vec<String>,
}

static CONTRACT: LazyLock<Contract> = LazyLock::new(|| {
    let mut data: Object = serde_json::from_str(contract::STARTUP_JSON).expect("contract data");
    let mut take = |key: &str| data.remove(key).expect("contract data");
    Contract {
        schema_version: take("projectionSchemaVersion"),
        thread_fields: serde_json::from_value(take("threadShell")).expect("contract data"),
        project_fields: serde_json::from_value(take("projectShell")).expect("contract data"),
        pending_task_fields: serde_json::from_value(take("pendingTaskFields"))
            .expect("contract data"),
        t3_tools: serde_json::from_value(take("t3Tools")).expect("contract data"),
    }
});

/// Which rows a client asks the server to leave out.
#[derive(Clone, Copy, Debug, Default)]
pub struct Trims {
    pub idle_subagents: bool,
    pub older_settled: bool,
}

/// Where a client that already holds rows says it is.
#[derive(Clone, Debug)]
pub struct Cursor {
    pub sequence: i64,
    pub event_log_id: Option<String>,
}

/// The body of `GET /api/orchestration/shell`.
pub fn http_snapshot(
    store: &ShellStore,
    cursor: Option<&Cursor>,
    trims: Trims,
    options: WireOptions,
) -> Result<Value, ReadError> {
    if let Some(cursor) = cursor
        && store.is_current(cursor)?
    {
        return Ok(json!({ "resumable": true }));
    }
    let mut snapshot = store.snapshot(trims)?;
    let identities = project_identities_digest(&snapshot);
    snapshot.insert("projectIdentities".into(), identities.into());
    let (mut body, ids) = wire::shorten(snapshot, options);
    wire::mark(&mut body, ids, options);
    Ok(Value::Object(body))
}

/// Names the repository identities a snapshot's projects carry, so a client
/// that sends it back need not be told them again.
fn project_identities_digest(snapshot: &Object) -> String {
    use base64::Engine;
    let mut hash = Sha256::new();
    for project in snapshot["projects"].as_array().into_iter().flatten() {
        hash.update(json!([project["id"], project["repositoryIdentity"]]).to_string());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize())
}

/// The typed error of the methods that list threads.
pub(crate) fn failed(message: &str, error: &ReadError) -> Failure {
    eprintln!("{message}: {error}");
    Failure::Fail(json!({
        "_tag": "OrchestrationV2GetShellSnapshotError",
        "message": message,
    }))
}

/// Answers a method that lists threads, in the short form the caller reads.
fn answer(
    read: Result<Object, ReadError>,
    payload: &Value,
    message: &str,
) -> Result<Value, Failure> {
    let options = WireOptions::parse(payload);
    let (mut listed, ids) = wire::shorten(read.map_err(|error| failed(message, &error))?, options);
    wire::mark(&mut listed, ids, options);
    Ok(listed.into())
}

/// `orchestration.getThreadFamily`.
pub fn family(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    let member = payload["threadId"].as_str().unwrap_or_default();
    answer(
        store.family(member),
        payload,
        "Failed to load the thread family",
    )
}

/// `orchestration.getArchivedShellSnapshot`.
pub fn archive(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    answer(
        store.archive(),
        payload,
        "Failed to load archived thread snapshot",
    )
}

/// `orchestration.getOlderSettledThreads`.
pub fn older_settled(store: &ShellStore, payload: &Value) -> Result<Value, Failure> {
    answer(
        store.older_settled(payload),
        payload,
        "Failed to load older settled threads",
    )
}

impl WireOptions {
    fn parse(payload: &Value) -> Self {
        Self {
            compact: payload["compactShell"] == true,
            intern: payload["compactIds"] == true,
        }
    }
}

struct Subscription {
    cursor: Option<Cursor>,
    event_log_id: Option<String>,
    http_snapshot_fallback: bool,
    completion_marker: bool,
    trims: Trims,
    options: WireOptions,
}

impl Subscription {
    fn parse(payload: &Value) -> Self {
        let flag = |key: &str| payload[key] == true;
        let event_log_id = payload["eventLogId"].as_str().map(str::to_owned);
        Self {
            cursor: payload["afterSequence"].as_i64().map(|sequence| Cursor {
                sequence,
                event_log_id: event_log_id.clone(),
            }),
            event_log_id,
            http_snapshot_fallback: flag("httpSnapshotFallback"),
            completion_marker: flag("requestCompletionMarker"),
            trims: Trims {
                idle_subagents: flag("omitIdleSubagents"),
                older_settled: flag("omitOlderSettled"),
            },
            options: WireOptions::parse(payload),
        }
    }
}

/// `orchestration.subscribeShell`: the shell as it is now, then a marker that
/// the client is up to date. Nothing in this server writes threads or projects
/// yet, so no change can follow and the stream stays open in silence.
pub fn subscribe(
    store: Arc<ShellStore>,
    payload: Value,
) -> impl Stream<Item = StreamItem> + Send + 'static {
    let opening = async move {
        let read = tokio::task::spawn_blocking(move || {
            initial_items(&store, &Subscription::parse(&payload))
        });
        match read.await {
            Ok(Ok(initial)) => {
                let items = stream::iter(initial.items.into_iter().map(Ok));
                if initial.stays_open {
                    items.chain(stream::pending()).boxed()
                } else {
                    items.boxed()
                }
            }
            Ok(Err(error)) => {
                let message = "Failed to prepare the application shell stream";
                stream::iter([Err(failed(message, &error))]).boxed()
            }
            Err(panicked) => stream::iter([Err(Failure::Die(panicked.to_string().into()))]).boxed(),
        }
    };
    stream::once(opening).flatten()
}

struct Initial {
    items: Vec<Value>,
    stays_open: bool,
}

fn initial_items(store: &ShellStore, subscription: &Subscription) -> Result<Initial, ReadError> {
    let current_log = store.event_log_id()?;
    let mut items = Vec::new();
    let holds_everything = match &subscription.cursor {
        Some(cursor) => store.is_current(cursor)?,
        None => false,
    };
    if !holds_everything {
        // There is no log to replay a gap from yet, so any gap is a fresh start.
        if subscription.cursor.is_some() && subscription.http_snapshot_fallback {
            return Ok(Initial {
                items: vec![json!({ "kind": "snapshot-required" })],
                stays_open: false,
            });
        }
        let snapshot = store.snapshot(subscription.trims)?;
        let (snapshot, ids) = wire::shorten(snapshot, subscription.options);
        let mut item = Object::new();
        item.insert("kind".into(), "snapshot".into());
        item.insert("snapshot".into(), snapshot.into());
        wire::mark(&mut item, ids, subscription.options);
        items.push(Value::Object(item));
    }
    if subscription.completion_marker {
        let mut marker = json!({ "kind": "synchronized" });
        if let Some(id) = current_log
            && subscription.event_log_id.as_ref() != Some(&id)
        {
            marker["eventLogId"] = id.into();
        }
        items.push(marker);
    }
    Ok(Initial {
        items,
        stays_open: true,
    })
}

#[cfg(test)]
pub(crate) mod tests;
