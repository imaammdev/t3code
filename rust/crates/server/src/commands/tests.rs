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
    fn commands(&self) -> Commands {
        Commands::new(self.directory.path())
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
    let archive = json!({ "type": "thread.archive", "commandId": "c1", "threadId": "parent" });
    assert_eq!(
        defect(commands.dispatch(&archive)),
        "\"thread.archive is not ported to the Rust server yet.\""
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
