//! The application shell: every project, and one summary row per thread, which
//! is what a client's sidebar shows.
//!
//! The rows are read with the original server's own SQL (exported to
//! `contract/schema/shell-queries.json`) from the tables it keeps, read-only.
//! What the original does to those rows in code is ported here.

mod background;
pub(crate) mod changes;
mod follow;
mod resume;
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

use follow::Follower;
use resume::Plan;
pub use store::ShellStore;
pub(crate) use store::{
    Param, Query, ReadError, holds_cursor, latest_sequence, newest_log, open_to_read,
    project_shell, rows, run, thread_shell, with_placeholders,
};
pub(crate) use thread::{document, model_selection};
pub(crate) use tools::{MAX_PARSED_BYTES, t3_tool, unwrap_result};
pub use wire::WireOptions;

use crate::live::{Hub, ShellInbox};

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
    hub: &Hub,
    cursor: Option<&Cursor>,
    trims: Trims,
    options: WireOptions,
) -> Result<Value, ReadError> {
    if let Some(cursor) = cursor
        && !resume::plan(store, hub, cursor)?.is_snapshot()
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
    /// Send only the fields that changed.
    deltas: bool,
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
            deltas: flag("acceptShellDeltas"),
        }
    }
}

/// `orchestration.subscribeShell`: the shell, or what a client that returns
/// missed of it, then every row again as it changes.
pub fn subscribe(
    store: Arc<ShellStore>,
    hub: Arc<Hub>,
    payload: Value,
) -> impl Stream<Item = StreamItem> + Send + 'static {
    let opening = async move {
        // Before the rows are read, so that no change made meanwhile is missed.
        let inbox = hub.follow_shell();
        let mut follower = Follower::new(store.clone(), Subscription::parse(&payload));
        let open = move || {
            let opened = open(&store, &hub, &mut follower);
            opened.map(|opening| (opening, follower))
        };
        let message = "Failed to prepare the application shell stream";
        match blocking(open, message).await {
            Ok((opening, follower)) => {
                let items = stream::iter(opening.items.into_iter().map(Ok));
                match opening.stays_open {
                    true => items.chain(follow_live(inbox, follower)).boxed(),
                    false => items.boxed(),
                }
            }
            Err(failure) => stream::iter([Err(failure)]).boxed(),
        }
    };
    stream::once(opening).flatten()
}

async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, ReadError> + Send + 'static,
    message: &str,
) -> Result<T, Failure> {
    match tokio::task::spawn_blocking(read).await {
        Ok(read) => read.map_err(|error| failed(message, &error)),
        Err(panicked) => Err(Failure::Die(panicked.to_string().into())),
    }
}

fn follow_live(
    inbox: Arc<ShellInbox>,
    follower: Follower,
) -> impl Stream<Item = StreamItem> + Send {
    stream::unfold(Some((inbox, follower)), |state| async move {
        let (inbox, mut follower) = state?;
        let message = "Failed while streaming the application shell";
        let read = match inbox.next().await {
            Ok(changes) => {
                let read = move || follower.items(&changes).map(|items| (items, follower));
                blocking(read, message).await
            }
            Err(overflow) => Err(failed(message, &ReadError::Document(overflow.to_string()))),
        };
        let (items, state) = match read {
            Ok((items, follower)) => (items.into_iter().map(Ok).collect(), Some((inbox, follower))),
            Err(failure) => (vec![Err(failure)], None),
        };
        Some((stream::iter(items), state))
    })
    .flatten()
}

struct Opening {
    items: Vec<Value>,
    stays_open: bool,
}

fn open(store: &ShellStore, hub: &Hub, follower: &mut Follower) -> Result<Opening, ReadError> {
    let cursor = follower.subscription.cursor.clone();
    let plan = match &cursor {
        Some(cursor) => resume::plan(store, hub, cursor)?,
        None => Plan::Snapshot,
    };
    let after = cursor.as_ref().map_or(-1, |cursor| cursor.sequence);
    let mut items = Vec::new();
    // Set when the client's cursor moves without a snapshot.
    let mut caught_up = None;
    match plan {
        Plan::Snapshot => {
            if cursor.is_some() && follower.subscription.http_snapshot_fallback {
                return Ok(Opening {
                    items: vec![json!({ "kind": "snapshot-required" })],
                    stays_open: false,
                });
            }
            items.push(follower.snapshot()?);
            follower.through = follower.covered();
        }
        Plan::Changes { through, changes } => {
            follower.subagents = store.active_subagents()?;
            follower.through = after;
            items = follower.items(&changes)?;
            follower.through = through;
            caught_up = (after < through).then_some(through);
        }
        Plan::Events { through } => {
            follower.subagents = store.active_subagents()?;
            if after < through {
                let rows = store.replay_rows(after, through)?;
                for batch in resume::batches(&rows, after, &mut follower.subagents)? {
                    items.extend(follower.rows(batch)?);
                }
                caught_up = Some(through);
            }
            follower.through = through;
        }
    }
    if follower.subscription.completion_marker {
        let mut marker = json!({ "kind": "synchronized" });
        if let Some(through) = caught_up {
            marker["throughSequence"] = through.into();
        }
        if let Some(id) = store.newest_log()?
            && follower.subscription.event_log_id.as_ref() != Some(&id)
        {
            marker["eventLogId"] = id.into();
        }
        items.push(marker);
    }
    Ok(Opening {
        items,
        stays_open: true,
    })
}

#[cfg(test)]
pub(crate) mod tests;
