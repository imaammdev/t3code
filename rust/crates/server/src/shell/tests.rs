use rusqlite::Connection;
use tempfile::TempDir;

use super::*;

pub(crate) const AT: &str = "2026-01-02T03:04:05.000Z";
const LOG: &str = "aaaa";

/// A state directory with a database like the original's, for tests to fill.
pub(crate) struct State {
    pub directory: TempDir,
    pub database: Connection,
}

impl State {
    /// One project, two threads and three events, in a log that began once before.
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = Connection::open(directory.path().join("statev2.sqlite")).unwrap();
        database.execute_batch(contract::STATE_TABLES_SQL).unwrap();
        database
            .execute(
                "INSERT INTO projection_projects
                   (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                 VALUES ('p', 'Project', '/work', '[]', ?1, ?1)",
                [AT],
            )
            .unwrap();
        let state = Self {
            directory,
            database,
        };
        state.start_log("0000", 0);
        state.start_log(LOG, 1);
        state.add_thread("parent", json!({}));
        state.add_thread(
            "child",
            json!({ "lineage": {
                "rootThreadId": "parent",
                "parentThreadId": "parent",
                "relationshipToParent": "subagent",
            } }),
        );
        for _ in 0..3 {
            state.add_event();
        }
        state
    }

    fn start_log(&self, id: &str, sequence: i64) {
        self.database
            .execute(
                "INSERT INTO orchestration_v2_projection_metadata VALUES (?1, 2, ?2, ?3)",
                (format!("event-log-run:{id}"), sequence, AT),
            )
            .unwrap();
    }

    fn add_event(&self) {
        self.database
            .execute(
                "INSERT INTO orchestration_events
                   (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at,
                    actor_kind, payload_json, metadata_json, application_event_version)
                 SELECT hex(randomblob(8)), 'thread', thread_id, 1, 'thread.created', ?1,
                    'server', payload_json, '{}', 2
                 FROM orchestration_v2_projection_threads WHERE thread_id = 'parent'",
                [AT],
            )
            .unwrap();
    }

    pub fn add_thread(&self, id: &str, more: Value) {
        let mut thread = json!({
            "createdBy": "user",
            "creationSource": "web",
            "id": id,
            "projectId": "p",
            "title": id,
            "providerInstanceId": "codex",
            "modelSelection": { "instanceId": "codex", "model": "m" },
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "branch": null,
            "worktreePath": null,
            "activeProviderThreadId": null,
            "lineage": {
                "rootThreadId": id,
                "parentThreadId": null,
                "relationshipToParent": null,
            },
            "forkedFrom": null,
            "createdAt": AT,
            "updatedAt": AT,
            "archivedAt": null,
            "deletedAt": null,
        });
        for (key, value) in more.as_object().unwrap() {
            thread[key] = value.clone();
        }
        self.database
            .execute(
                "INSERT INTO orchestration_v2_projection_threads
                   (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
                    created_at, updated_at, payload_json, provider_instance_id)
                 VALUES (?1, 'p', ?1, 'codex', 'full-access', 'default', ?2, ?2, ?3, 'codex')",
                (id, AT, thread.to_string()),
            )
            .unwrap();
    }

    pub fn store(&self) -> ShellStore {
        ShellStore::new(self.directory.path())
    }

    fn open(&self, payload: Value) -> Opening {
        let store = Arc::new(self.store());
        let mut follower = Follower::new(store.clone(), Subscription::parse(&payload));
        open(&store, &Hub::default(), &mut follower).unwrap()
    }
}

fn kinds(initial: &Opening) -> Vec<&str> {
    initial
        .items
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect()
}

fn thread_ids(snapshot: &Value) -> Vec<&str> {
    snapshot["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|thread| thread["id"].as_str().unwrap())
        .collect()
}

#[test]
fn a_new_client_gets_every_row_and_then_the_marker() {
    let state = State::new();
    let opened = state.open(json!({ "requestCompletionMarker": true }));
    assert!(opened.stays_open);
    assert_eq!(kinds(&opened), ["snapshot", "synchronized"]);
    let snapshot = &opened.items[0]["snapshot"];
    assert_eq!(snapshot["snapshotSequence"], 3);
    assert_eq!(snapshot["projects"][0]["title"], "Project");
    assert_eq!(thread_ids(snapshot), ["child", "parent"]);
    assert_eq!(snapshot["threads"][1]["status"], "idle");
    assert_eq!(opened.items[1]["eventLogId"], LOG);

    assert_eq!(kinds(&state.open(json!({}))), ["snapshot"]);
}

#[test]
fn a_client_at_the_head_gets_only_the_marker() {
    let state = State::new();
    let opened = state.open(json!({
        "afterSequence": 3, "eventLogId": LOG, "requestCompletionMarker": true,
    }));
    assert!(opened.stays_open);
    assert_eq!(opened.items, [json!({ "kind": "synchronized" })]);
}

#[test]
fn a_client_that_missed_events_gets_the_rows_they_changed() {
    let state = State::new();
    let opened = state.open(json!({
        "afterSequence": 1, "eventLogId": LOG, "requestCompletionMarker": true,
    }));
    // Two events of one thread are one row.
    assert_eq!(kinds(&opened), ["thread.updated", "synchronized"]);
    assert_eq!(opened.items[0]["sequence"], 3);
    assert_eq!(opened.items[1]["throughSequence"], 3);
}

#[test]
fn a_client_ahead_or_from_another_log_starts_afresh() {
    let state = State::new();
    for (sequence, log) in [(4, LOG), (3, "0000"), (3, "unknown")] {
        let cursor = json!({ "afterSequence": sequence, "eventLogId": log });
        assert_eq!(kinds(&state.open(cursor.clone())), ["snapshot"], "{cursor}");

        let mut with_fallback = cursor;
        with_fallback["httpSnapshotFallback"] = true.into();
        let opened = state.open(with_fallback);
        assert_eq!(kinds(&opened), ["snapshot-required"]);
        assert!(!opened.stays_open);
    }
}

#[test]
fn an_idle_subagent_is_left_out_on_request() {
    let state = State::new();
    let opened = state.open(json!({ "omitIdleSubagents": true }));
    assert_eq!(thread_ids(&opened.items[0]["snapshot"]), ["parent"]);
}

#[test]
fn the_http_answer_says_when_the_stream_alone_will_do() {
    let state = State::new();
    let ask = |sequence, log: &str| {
        let cursor = Cursor {
            sequence,
            event_log_id: Some(log.into()),
        };
        http_snapshot(
            &state.store(),
            &Hub::default(),
            Some(&cursor),
            Trims::default(),
            WireOptions::default(),
        )
        .unwrap()
    };
    assert_eq!(ask(2, LOG), json!({ "resumable": true }));
    let snapshot = ask(2, "unknown");
    assert_eq!(thread_ids(&snapshot), ["child", "parent"]);
    assert!(snapshot["projectIdentities"].is_string());
}

#[test]
fn a_missing_database_is_an_error_until_it_appears() {
    let directory = tempfile::tempdir().unwrap();
    let store = ShellStore::new(directory.path());
    assert!(store.snapshot(Trims::default()).is_err());
    assert!(!directory.path().join("statev2.sqlite").exists());
    Connection::open(directory.path().join("statev2.sqlite"))
        .unwrap()
        .execute_batch(contract::STATE_TABLES_SQL)
        .unwrap();
    assert!(store.snapshot(Trims::default()).is_ok());
}
