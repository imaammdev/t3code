use super::*;
use crate::shell::tests::{AT, State};

const FILE: &str = "secret-00000000-0000-4000-8000-000000000000-docx";
const OTHER_FILE: &str = "secret-00000000-0000-4000-8000-000000000001-docx";

fn commands(state: &State) -> Commands {
    Commands::new(state.directory.path(), Arc::default())
}

fn delete(commands: &Commands, thread: &str) {
    let command = format!("delete-{thread}");
    commands
        .dispatch(&json!({ "type": "thread.delete", "commandId": command, "threadId": thread }))
        .unwrap();
}

/// Everything the database holds, as text.
fn contents(state: &State) -> String {
    let tables = "SELECT name FROM sqlite_schema WHERE type = 'table'";
    crate::shell::rows(&state.database, tables, &[])
        .unwrap()
        .iter()
        .map(|table| {
            let sql = format!("SELECT * FROM \"{}\"", thread::text(&table["name"]));
            format!(
                "{:?}",
                crate::shell::rows(&state.database, &sql, &[]).unwrap()
            )
        })
        .collect()
}

fn write(path: PathBuf) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "content").unwrap();
    path
}

fn state() -> State {
    let state = State::new();
    state.add_thread("secret", json!({ "title": "hidden words" }));
    state
        .database
        .execute(
            "INSERT INTO orchestration_v2_projection_messages
               (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
             VALUES ('m', 'secret', 'user', 0, ?1, ?1, ?2)",
            (
                AT,
                json!({ "text": "hidden words", "attachments": [{ "id": FILE }] }).to_string(),
            ),
        )
        .unwrap();
    state
}

#[test]
fn a_deleted_thread_leaves_no_content_and_no_files() {
    let state = state();
    let directory = state.directory.path();
    let logs = directory.join("logs/terminals");
    let gone = [
        write(directory.join(format!("attachments/{FILE}.docx"))),
        write(directory.join(format!("attachments/{FILE}.docx-v2.txt"))),
        write(logs.join("secret.log")),
        write(logs.join("terminal_c2VjcmV0_ZGVm.log")),
    ];
    let kept = [
        write(directory.join(format!("attachments/{OTHER_FILE}.docx"))),
        write(logs.join("terminal_c2VjcmV0MQ_ZGVm.log")),
    ];
    let commands = commands(&state);
    delete(&commands, "secret");
    assert!(contents(&state).contains("hidden words"));
    commands.clean_up().unwrap();

    assert!(!contents(&state).contains("hidden words"));
    assert!(gone.iter().all(|path| !path.exists()));
    assert!(kept.iter().all(|path| path.exists()));
    let effects = "SELECT DISTINCT status FROM orchestration_v2_effect_outbox
                   WHERE thread_id = 'secret'";
    let left = crate::shell::rows(&state.database, effects, &[]).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["status"], "succeeded");
}

#[test]
fn the_sweep_takes_only_deleted_threads() {
    let state = state();
    let commands = commands(&state);
    commands.open().unwrap();
    commands.purge(None).unwrap();
    assert!(contents(&state).contains("hidden words"));
    state
        .database
        .execute(
            "UPDATE orchestration_v2_projection_threads SET deleted_at = ?1 WHERE thread_id = 'secret'",
            [AT],
        )
        .unwrap();
    commands.purge(None).unwrap();
    assert!(!contents(&state).contains("hidden words"));
}

#[test]
fn work_that_fails_is_tried_five_times() {
    let state = state();
    let commands = commands(&state);
    delete(&commands, "secret");
    let blocked = state
        .directory
        .path()
        .join(format!("attachments/{FILE}.docx"));
    fs::create_dir_all(blocked).unwrap();
    for _ in 0..MAX_ATTEMPTS {
        commands.clean_up().unwrap();
        state
            .database
            .execute(
                "UPDATE orchestration_v2_effect_outbox SET available_at = ?1",
                [AT],
            )
            .unwrap();
    }
    let effects = "SELECT status, attempt_count FROM orchestration_v2_effect_outbox
                   WHERE status = 'failed'";
    let failed = crate::shell::rows(&state.database, effects, &[]).unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["attempt_count"], MAX_ATTEMPTS);
    commands.clean_up().unwrap();
    assert!(!contents(&state).contains("hidden words"));
}

#[test]
fn an_attachment_id_names_no_file_elsewhere() {
    let state = State::new();
    let directory = state.directory.path().join("attachments");
    write(state.directory.path().join("outside.bin"));
    for id in ["../outside", "..", "a/b", "", "/etc/hosts"] {
        assert_eq!(attachment(&directory, id), None);
    }
}
