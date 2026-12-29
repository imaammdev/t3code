use std::collections::HashMap;

use super::*;
use crate::shell::tests::{AT, State};

const TURNS: usize = 450;

impl State {
    fn add_item(&self, thread: &str, ordinal: usize, more: Value) {
        let mut item = json!({
            "id": format!("{thread}:{ordinal:05}"),
            "threadId": thread,
            "runId": null,
            "nodeId": null,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": null,
            "startedAt": null,
            "completedAt": AT,
            "updatedAt": AT,
        });
        for (key, value) in more.as_object().unwrap() {
            item[key] = value.clone();
        }
        self.database
            .execute(
                "INSERT INTO orchestration_v2_projection_turn_items
                   (turn_item_id, thread_id, ordinal, type, status, updated_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4, 'completed', ?5, ?6)",
                (
                    text(&item["id"]),
                    thread,
                    ordinal as i64,
                    text(&item["type"]),
                    AT,
                    item.to_string(),
                ),
            )
            .unwrap();
    }

    /// Messages and answers in turn, more of them than one page holds.
    fn add_turns(&self, thread: &str, turns: usize) {
        for turn in 0..turns {
            let said = json!({
                "type": "user_message",
                "messageId": format!("{thread}:asked:{turn}"),
                "createdBy": "user",
                "creationSource": "web",
                "inputIntent": "turn_start",
                "text": format!("question {turn}"),
                "attachments": [],
            });
            self.add_item(thread, turn * 2, said);
            let told = json!({
                "type": "assistant_message",
                "messageId": format!("{thread}:told:{turn}"),
                "text": format!("answer {turn}"),
                "streaming": false,
            });
            self.add_item(thread, turn * 2 + 1, told);
        }
    }
}

fn ids(items: &Value) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|row| text(&row["item"]["id"]).to_owned())
        .collect()
}

fn page(state: &State, thread: &str, query: &[(&str, &str)]) -> Option<Value> {
    let query: HashMap<String, String> = query
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    http_history(&state.store(), thread, &query).map(|page| page.unwrap())
}

/// Every row of a thread, paged from the newest back to the first.
fn paged(state: &State, thread: &str) -> Vec<String> {
    let bounded = http_bounded(&state.store(), thread, &HashMap::new()).unwrap();
    let bounded: Value = serde_json::from_str(&bounded.body).unwrap();
    let mut rows = ids(&bounded["projection"]["visibleTurnItems"]);
    let mut cursor = bounded["historyCursor"].as_str().map(str::to_owned);
    for _ in 0..20 {
        let Some(from) = cursor else { break };
        let older = page(state, thread, &[("cursor", &from)]).unwrap();
        rows = [ids(&older["items"]), rows].concat();
        cursor = older["nextCursor"].as_str().map(str::to_owned);
        assert_eq!(older["hasMoreHistory"], cursor.is_some());
    }
    rows
}

fn opened(state: &State, ask: Value) -> Result<Vec<Value>, ThreadError> {
    let mut encoder = Encoder::new(&ask);
    read(&state.store(), |connection| {
        stream::opening(connection, &ask, &mut encoder)
    })
    .map(|opening| opening.items)
}

#[test]
fn a_thread_opens_with_a_snapshot_and_says_when_it_is_whole() {
    let state = State::new();
    state.add_turns("parent", 2);
    let ask = json!({ "threadId": "parent", "requestCompletionMarker": true });
    let items = opened(&state, ask).unwrap();
    assert_eq!(items[0]["kind"], "snapshot");
    assert_eq!(ids(&items[0]["projection"]["visibleTurnItems"]).len(), 4);
    assert_eq!(items.last().unwrap()["kind"], "synchronized");

    // One that holds all of it already is told no more than that.
    let sequence = items[0]["snapshotSequence"].clone();
    let ask = json!({
        "threadId": "parent",
        "requestCompletionMarker": true,
        "afterSequence": sequence,
        "eventLogId": items[0]["eventLogId"],
    });
    let items = opened(&state, ask).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "synchronized");
    assert!(opened(&state, json!({ "threadId": "gone" })).is_err());
}

#[test]
fn pages_hold_every_row_once() {
    let state = State::new();
    state.add_turns("parent", TURNS);
    let expected: Vec<String> = (0..TURNS * 2).map(|at| format!("parent:{at:05}")).collect();
    assert_eq!(paged(&state, "parent"), expected);
}

#[test]
fn a_fork_of_a_fork_pages_through_both_markers() {
    let state = State::new();
    state.add_turns("parent", TURNS);
    let run = |id: &str, thread: &str| {
        json!({
            "id": id,
            "threadId": thread,
            "ordinal": 1,
            "providerInstanceId": "codex",
            "modelSelection": { "instanceId": "codex", "model": "m" },
            "providerThreadId": null,
            "userMessageId": "m",
            "rootNodeId": null,
            "activeAttemptId": null,
            "status": "completed",
            "queuePosition": null,
            "requestedAt": AT,
            "startedAt": null,
            "completedAt": AT,
            "checkpointId": null,
            "contextHandoffId": null,
        })
    };
    for (id, thread) in [("run:1", "parent"), ("run:2", "fork")] {
        state
            .database
            .execute(
                "INSERT INTO orchestration_v2_projection_runs
                   (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
                 VALUES (?1, ?2, 1, 'codex', 'completed', ?3, ?4)",
                (id, thread, AT, run(id, thread).to_string()),
            )
            .unwrap();
    }
    let from = |thread: &str, run: &str| json!({ "forkedFrom": { "type": "run", "threadId": thread, "runId": run } });
    state.add_thread("fork", from("parent", "run:1"));
    state.add_thread("again", from("fork", "run:2"));
    let rows = paged(&state, "again");
    let markers: Vec<&String> = rows.iter().filter(|id| id.contains(":fork:")).collect();
    assert_eq!(markers, ["turn-item:fork:fork", "turn-item:fork:again"]);
}

#[test]
fn a_page_needs_a_cursor_it_can_read() {
    let state = State::new();
    assert_eq!(page(&state, "parent", &[("cursor", "nonsense")]), None);
    let fits = |query: &[(&str, &str)]| {
        let owned = |(key, value): &(&str, &str)| ((*key).to_owned(), (*value).to_owned());
        is_history_query(&query.iter().map(owned).collect())
    };
    assert!(fits(&[
        ("cursor", "c"),
        ("view", "work"),
        ("throughStart", "1")
    ]));
    assert!(!fits(&[]));
    assert!(!fits(&[("cursor", " ")]));
    assert!(!fits(&[("cursor", "c"), ("view", "all")]));
    assert!(!fits(&[("cursor", "c"), ("throughStart", "2")]));
    assert!(!fits(&[("cursor", "c"), ("throughEntryId", "")]));
}

#[test]
fn one_item_and_other_threads_names() {
    let state = State::new();
    state.add_turns("parent", 1);
    let store = state.store();
    let item = |thread: &str, id: &str| {
        turn_item(&store, &json!({ "threadId": thread, "itemId": id })).unwrap()
    };
    assert_eq!(item("parent", "parent:00001")["item"]["text"], "answer 0");
    assert_eq!(item("child", "parent:00001"), json!({ "item": null }));
    let ask = json!({ "threadIds": ["child", "gone", "parent"] });
    assert_eq!(
        titles(&store, &ask).unwrap(),
        json!({ "child": "child", "parent": "parent" })
    );
    assert_eq!(
        link_metadata(&store, &ask).unwrap()["child"],
        json!({ "title": "child", "projectId": "p" })
    );
}
