use super::*;
use crate::shell::tests::{AT, State};

const LATER: &str = "2026-03-01T00:00:00.000Z";

fn visit(command: &str, thread: &str) -> Value {
    json!({
        "type": "thread.visit",
        "commandId": command,
        "threadId": thread,
        "visitedAt": LATER,
        "opened": true,
    })
}

fn told(outcome: Result<Value, Failure>) -> Value {
    match outcome {
        Err(Failure::Fail(error)) => error,
        other => panic!("expected a typed error, got {other:?}"),
    }
}

fn defect(outcome: Result<Value, Failure>) -> String {
    match outcome {
        Err(Failure::Die(reason)) => reason.to_string(),
        other => panic!("expected a defect, got {other:?}"),
    }
}

impl State {
    pub(crate) fn commands(&self) -> Arc<Commands> {
        self.commands_with(Arc::default())
    }

    pub(crate) fn commands_with(&self, hub: Arc<Hub>) -> Arc<Commands> {
        let path = self.directory.path();
        let owner = Arc::new(Ownership::of(path));
        let settings = Arc::new(SettingsStore::open(path, owner.clone()).unwrap());
        Arc::new(Commands::new(path, owner, settings, hub, Arc::default()))
    }

    fn all(&self, sql: &str) -> Vec<Object> {
        crate::shell::rows(&self.database, sql, &[]).unwrap()
    }

    fn count(&self, table: &str) -> i64 {
        let rows = self.all(&format!("SELECT COUNT(*) AS n FROM {table}"));
        rows[0]["n"].as_i64().unwrap()
    }

    fn payload(&self, thread: &str) -> Value {
        let sql = "SELECT thread_id, payload_json FROM orchestration_v2_projection_threads";
        let rows = self.all(sql);
        let row = rows.iter().find(|row| row["thread_id"] == thread).unwrap();
        serde_json::from_str(row["payload_json"].as_str().unwrap()).unwrap()
    }
}

#[test]
fn a_visit_is_an_event_a_receipt_and_a_changed_thread() {
    let state = State::new();
    let answer = state.commands().dispatch(&visit("c1", "parent")).unwrap();
    assert_eq!(answer, json!({ "sequence": 4 }));

    let events = state.all("SELECT * FROM orchestration_events WHERE sequence = 4");
    let event = &events[0];
    assert_eq!(event["event_type"], "thread.visit-recorded");
    assert_eq!(event["stream_id"], "parent");
    assert_eq!(event["stream_version"], 2);
    assert_eq!(event["command_id"], "c1");
    assert_eq!(event["correlation_id"], "c1");
    assert_eq!(event["metadata_json"], r#"{"providerInstanceId":"codex"}"#);
    let recorded: Value = serde_json::from_str(event["payload_json"].as_str().unwrap()).unwrap();
    let thread = state.payload("parent");
    assert_eq!(recorded["lastVisitedAt"], LATER);
    assert_eq!(recorded["opens"]["score"], 1);
    assert_eq!(thread["lastVisitedAt"], LATER);
    assert_eq!(thread["opens"], recorded["opens"]);
    assert_eq!(thread["updatedAt"], AT);

    let receipts = state.all("SELECT * FROM orchestration_command_receipts");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["status"], "accepted");
    assert_eq!(receipts[0]["result_sequence"], 4);
    assert_eq!(receipts[0]["accepted_at"], event["occurred_at"]);
    let projected = state.all(
        "SELECT last_sequence FROM orchestration_v2_projection_metadata
         WHERE projection_name = 'thread-projections'",
    );
    assert_eq!(projected[0]["last_sequence"], 4);
}

#[test]
fn a_command_is_carried_out_once() {
    let state = State::new();
    let commands = state.commands();
    let first = commands.dispatch(&visit("c1", "parent")).unwrap();
    assert_eq!(commands.dispatch(&visit("c1", "parent")).unwrap(), first);
    assert_eq!(state.count("orchestration_events"), 4);
    let error = told(commands.dispatch(&visit("c1", "child")));
    assert_eq!(error["cause"]["name"], "OrchestratorCommandIdConflictError");
    assert_eq!(state.payload("child").get("lastVisitedAt"), None);
}

#[test]
fn a_visit_that_changes_nothing_leaves_only_a_receipt() {
    let state = State::new();
    let commands = state.commands();
    commands.dispatch(&visit("c1", "parent")).unwrap();
    let mut stale = visit("c2", "parent");
    stale["opened"] = false.into();
    stale["visitedAt"] = AT.into();
    let answer = commands.dispatch(&stale).unwrap();
    assert_eq!(answer, json!({ "sequence": 4 }));
    assert_eq!(state.count("orchestration_events"), 4);
    assert_eq!(state.count("orchestration_command_receipts"), 2);
}

#[test]
fn a_refused_command_stays_refused() {
    let state = State::new();
    let commands = state.commands();
    let error = told(commands.dispatch(&visit("c1", "gone")));
    let reason = "No orchestration projection exists for thread gone.";
    assert_eq!(error["message"], reason);
    assert_eq!(error["detail"], reason);
    state.add_thread("gone", json!({}));
    let error = told(commands.dispatch(&visit("c1", "gone")));
    let again = format!("Command c1 was previously rejected: {reason}");
    assert_eq!(error["message"], again);
    assert_eq!(state.count("orchestration_events"), 3);
}

#[test]
fn a_deleted_thread_cannot_be_visited() {
    let state = State::new();
    state.add_thread("deleted", json!({ "deletedAt": AT }));
    let error = told(state.commands().dispatch(&visit("c1", "deleted")));
    assert_eq!(error["message"], "Thread deleted is deleted.");
}

#[test]
fn what_is_not_ported_writes_nothing() {
    let state = State::new();
    let commands = state.commands();
    let stop = json!({ "type": "thread.fork", "commandId": "c1", "threadId": "parent" });
    assert_eq!(
        defect(commands.dispatch(&stop)),
        "\"thread.fork is not ported to the Rust server yet.\""
    );
    for (key, value) in [("searchQuery", "cafe\u{301}"), ("visitedAt", "2026-03-01")] {
        let mut odd = visit("c1", "parent");
        odd[key] = value.into();
        defect(commands.dispatch(&odd));
    }
    assert_eq!(state.count("orchestration_command_receipts"), 0);
    assert_eq!(state.count("orchestration_events"), 3);
}

#[test]
fn a_directory_another_server_owns_is_not_written() {
    let state = State::new();
    let owner = Connection::open(state.directory.path().join("server-owner.sqlite")).unwrap();
    owner.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let commands = state.commands();
    let error = told(commands.dispatch(&visit("c1", "parent")));
    assert_eq!(error["cause"]["name"], "ServerAlreadyRunningError");
    assert_eq!(state.count("orchestration_events"), 3);
    owner.execute_batch("ROLLBACK").unwrap();
    commands.dispatch(&visit("c1", "parent")).unwrap();
}

#[test]
fn a_thread_a_provider_holds_is_left_alone() {
    let state = State::new();
    let commands = state.commands();
    state
        .database
        .execute_batch(
            r#"INSERT INTO orchestration_v2_projection_provider_sessions
                 (provider_session_id, thread_id, provider, status, updated_at, payload_json)
               VALUES ('s', 'parent', 'codex', 'ready', '', '{}');
               INSERT INTO orchestration_v2_projection_provider_session_bindings
               VALUES ('s', 'parent')"#,
        )
        .unwrap();
    for kind in ["thread.archive", "thread.settle", "thread.delete"] {
        defect(
            commands.dispatch(&json!({ "type": kind, "commandId": kind, "threadId": "parent" })),
        );
    }
    assert_eq!(state.count("orchestration_events"), 3);
    assert_eq!(state.count("orchestration_command_receipts"), 0);
    assert_eq!(state.count("orchestration_v2_effect_outbox"), 0);
}

#[test]
fn a_project_comes_and_goes_with_its_threads() {
    let state = State::new();
    let commands = state.commands();
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let ask = |id: &str, kind: &str, more: Value| {
        let mut command = json!({ "type": kind, "commandId": id, "projectId": "new" });
        let more = more.as_object().unwrap().clone();
        command.as_object_mut().unwrap().extend(more);
        commands.mutate_project(&command)
    };
    let place = json!({ "title": "New", "workspaceRoot": root.to_str() });
    let made = ask("c1", "project.create", place.clone()).unwrap();
    assert_eq!(made["title"], "New");
    let again = told(ask("c2", "project.create", place));
    assert_eq!(again["cause"]["name"], "ProjectInvalidError");
    let renamed = ask("c3", "project.update", json!({ "title": "Other" })).unwrap();
    assert_eq!(renamed["title"], "Other");

    state.add_thread("inside", json!({ "projectId": "new" }));
    state
        .database
        .execute_batch(
            "UPDATE orchestration_v2_projection_threads SET project_id = 'new'
             WHERE thread_id = 'inside'",
        )
        .unwrap();
    let full = told(ask("c4", "project.delete", json!({})));
    assert_eq!(full["cause"]["name"], "ProjectNotEmptyError");
    let sequence =
        state.all("SELECT MAX(sequence) AS at FROM orchestration_events")[0]["at"].clone();
    let sure = json!({
        "force": true,
        "expectedThreadIds": ["inside"],
        "snapshotSequence": sequence,
    });
    ask("c5", "project.delete", sure).unwrap();
    assert!(state.payload("inside")["deletedAt"].is_string());
    let gone = told(ask("c6", "project.update", json!({ "title": "x" })));
    assert_eq!(gone["cause"]["name"], "ProjectNotFoundError");
}

#[test]
fn only_a_bare_logout_signs_out() {
    let send = |text: &str, attachments: Value| json!({ "type": "message.dispatch", "text": text, "attachments": attachments });
    assert!(signs_out(&send(" /logout ", json!([]))));
    assert!(!signs_out(&send("/logout now", json!([]))));
    assert!(!signs_out(&send("/logout", json!([{}]))));
    let task = json!({ "type": "delegated_task.request", "task": "/logout" });
    assert!(signs_out(&task));
}

#[test]
fn what_the_settings_keep_of_a_project_is_saved_with_it() {
    let state = State::new();
    let commands = state.commands();
    let workspace = tempfile::tempdir().unwrap();
    let ask = |id: &str, kind: &str, more: Value| {
        let mut command = json!({ "type": kind, "commandId": id, "projectId": "new" });
        let more = more.as_object().unwrap().clone();
        command.as_object_mut().unwrap().extend(more);
        commands.mutate_project(&command)
    };
    let saved = || {
        commands
            .settings
            .get()
            .unwrap()
            .get("projectSettingsOverrides")["new"]
            .clone()
    };
    let script = |id: &str| {
        let words = json!({ "name": "B", "command": "true", "icon": "build" });
        json!([{ "id": id, "name": words["name"], "command": words["command"], "icon": words["icon"], "runOnWorktreeCreate": false }])
    };
    let place =
        json!({ "title": "New", "workspaceRoot": workspace.path(), "scripts": script("build") });
    ask("c1", "project.create", place).unwrap();
    assert_eq!(saved()["defaultProjectScripts"], script("build"));

    let bad = told(ask(
        "c2",
        "project.update",
        json!({ "scripts": script("Not one"), "autoPull": true }),
    ));
    assert!(bad["message"].as_str().is_some());
    assert_eq!(saved().get("defaultAutoPull"), None);
    ask("c3", "project.update", json!({ "autoPull": true })).unwrap();
    assert_eq!(saved()["defaultAutoPull"], true);

    ask("c4", "project.delete", json!({})).unwrap();
    assert_eq!(saved(), Value::Null);
}
