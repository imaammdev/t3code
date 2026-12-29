use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use wire_rpc::StreamItem;

use super::*;
use crate::shell::tests::{AT, State};

/// The next item, or a failed test when none comes soon.
async fn next(stream: &mut (impl Stream<Item = StreamItem> + Unpin)) -> Value {
    let item = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
    item.expect("an item in time")
        .expect("an open stream")
        .unwrap()
}

/// The next item that is not a repository being found meanwhile.
async fn next_change(stream: &mut (impl Stream<Item = StreamItem> + Unpin)) -> Value {
    loop {
        let item = next(stream).await;
        if item.get("resolvedRepositoryIdentityRoots").is_none() {
            return item;
        }
    }
}

fn command(kind: &str, id: &str) -> Value {
    json!({ "type": kind, "commandId": id, "threadId": "parent" })
}

#[tokio::test]
async fn a_commit_reaches_the_streams_that_were_open() {
    let state = State::new();
    let hub = Arc::new(Hub::default());
    let store = Arc::new(state.store());
    let commands = state.commands_with(hub.clone());
    let mut shell = Box::pin(crate::shell::subscribe(
        store.clone(),
        hub.clone(),
        json!({}),
    ));
    let ask = json!({ "threadId": "parent" });
    let mut thread = Box::pin(crate::thread::subscribe(store.clone(), hub.clone(), ask));
    assert_eq!(next(&mut shell).await["kind"], "snapshot");
    assert_eq!(next(&mut thread).await["kind"], "snapshot");

    commands.dispatch(&command("thread.pin", "c1")).unwrap();
    let row = next_change(&mut shell).await;
    assert_eq!(row["kind"], "thread.updated");
    assert!(row["thread"]["pinnedAt"].is_string());
    let event = next(&mut thread).await;
    assert_eq!(event["event"]["type"], "thread.pinned");
    assert_eq!(event["sequence"], row["sequence"]);
    // The original writes a field it sets to nothing as null here, and not in the log.
    let sent = &event["event"]["payload"];
    assert_eq!(sent.get("lastSnoozeWakeAt"), Some(&Value::Null));

    commands.dispatch(&command("thread.archive", "c2")).unwrap();
    let removed = next_change(&mut shell).await;
    assert_eq!(removed["kind"], "thread.removed");
    assert_eq!(removed.get("deleted"), None);

    // One that comes back hears only of what it missed.
    let again = json!({
        "threadId": "parent",
        "afterSequence": event["sequence"],
        "requestCompletionMarker": true,
    });
    let mut thread = Box::pin(crate::thread::subscribe(store, hub, again));
    assert_eq!(next(&mut thread).await["event"]["type"], "thread.archived");
    assert_eq!(next(&mut thread).await["kind"], "synchronized");
}

#[tokio::test]
async fn a_reader_too_far_behind_is_let_go() {
    let hub = Hub::default();
    let inbox = hub.follow_thread("t");
    let shell = hub.follow_shell();
    for sequence in 0..=limits().buffered_items as i64 {
        let thread = json!({
            "createdBy": "user", "creationSource": "web", "id": "t", "projectId": "p", "title": "t",
            "providerInstanceId": "codex",
            "modelSelection": { "instanceId": "codex", "model": "m" },
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "activeProviderThreadId": null,
            "lineage": { "rootThreadId": "t", "parentThreadId": null, "relationshipToParent": null },
            "forkedFrom": null, "createdAt": AT, "updatedAt": AT, "archivedAt": null,
            "deletedAt": null,
        });
        let at = (&Value::from("e"), &Value::from(AT));
        let event = Event::thread(sequence + 1, "thread.pinned", "t", at, json!({}), &thread);
        hub.publish(&vec![Arc::new(event.unwrap().unwrap())]);
    }
    assert_eq!(inbox.next().await.unwrap_err(), Overflow);
    // However many events a thread has, it is one row to read.
    assert_eq!(shell.next().await.unwrap().len(), 1);
}
