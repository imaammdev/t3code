//! The rows of a thread's turns, as documents.

use rusqlite::OptionalExtension;

use super::super::*;

fn parsed(text: String, table: &str) -> Result<Value, Refusal> {
    serde_json::from_str(&text)
        .map_err(|error| ReadError::Document(format!("a row of {table}: {error}")).into())
}

/// The column that names a row of each table.
fn key(table: &str) -> &'static str {
    match table {
        "runs" => "run_id",
        "run_attempts" => "attempt_id",
        "nodes" => "node_id",
        "provider_sessions" => "provider_session_id",
        "provider_threads" => "provider_thread_id",
        "provider_turns" => "provider_turn_id",
        "runtime_requests" => "runtime_request_id",
        "messages" => "message_id",
        "turn_items" => "turn_item_id",
        "checkpoint_scopes" => "scope_id",
        "checkpoints" => "checkpoint_id",
        "context_handoffs" => "context_handoff_id",
        other => unreachable!("{other} has no rows here"),
    }
}

/// A row by its id.
pub fn find(connection: &Connection, table: &str, id: &Value) -> Result<Option<Value>, Refusal> {
    let Some(id) = id.as_str() else {
        return Ok(None);
    };
    let key = key(table);
    let sql =
        format!("SELECT payload_json FROM orchestration_v2_projection_{table} WHERE {key} = ?1");
    let found: Option<String> = connection
        .prepare_cached(&sql)?
        .query_row([id], |row| row.get(0))
        .optional()?;
    found.map(|text| parsed(text, table)).transpose()
}

/// A row that is there unless the database is damaged.
pub fn get(connection: &Connection, table: &str, id: &Value) -> Result<Value, Refusal> {
    find(connection, table, id)?
        .ok_or_else(|| ReadError::Document(format!("{table} has no {id}")).into())
}

/// The rows of a thread that `also` picks, in its order.
pub fn of_thread(
    connection: &Connection,
    table: &str,
    thread: &str,
    also: &str,
) -> Result<Vec<Value>, Refusal> {
    let sql = format!(
        "SELECT payload_json FROM orchestration_v2_projection_{table} WHERE thread_id = ?1 {also}"
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let rows = statement.query_map([thread], |row| row.get::<_, String>(0))?;
    let texts = rows.collect::<Result<Vec<_>, _>>()?;
    texts.into_iter().map(|text| parsed(text, table)).collect()
}

pub fn runs(connection: &Connection, thread: &str) -> Result<Vec<Value>, Refusal> {
    of_thread(connection, "runs", thread, "ORDER BY ordinal")
}

/// Whether a run is at work, which keeps another of its thread from starting.
pub fn is_at_work(run: &Value) -> bool {
    matches!(
        thread::text(&run["status"]),
        "preparing" | "starting" | "running" | "waiting"
    )
}

/// Picks the sessions that a thread uses.
pub const BOUND: &str = "AND EXISTS (
    SELECT 1 FROM orchestration_v2_projection_provider_session_bindings AS binding
    WHERE binding.thread_id = ?1 AND binding.provider_session_id
      = orchestration_v2_projection_provider_sessions.provider_session_id)";

/// The sessions of a thread that have not ended.
pub fn live_sessions(connection: &Connection, thread: &str) -> Result<Vec<Value>, Refusal> {
    let also = format!("AND status <> 'stopped' {BOUND}");
    of_thread(connection, "provider_sessions", thread, &also)
}
