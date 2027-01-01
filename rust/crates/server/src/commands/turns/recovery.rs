//! What a server that ended left at work, when the next one starts.

use super::state;
use super::*;

const AT_WORK: &str = "SELECT run.payload_json
    FROM orchestration_v2_projection_runs AS run
    JOIN orchestration_v2_projection_provider_threads AS thread USING (provider_thread_id)
    WHERE run.status IN ('preparing', 'starting', 'running', 'waiting')
      AND json_extract(thread.payload_json, '$.driver') IN (?1, ?2)";
const OPEN: &str = "SELECT thread_id, payload_json
    FROM orchestration_v2_projection_provider_sessions
    WHERE status <> 'stopped' AND json_extract(payload_json, '$.driver') IN (?1, ?2)";

/// What ending a session says of it. Its thread may be told why before.
pub fn session_ended(thread: &str, session: &Value, at: &str) -> [Fact; 2] {
    let about = json!({
        "driver": session["driver"],
        "providerInstanceId": session["providerInstanceId"],
    });
    let stopped = with(session, json!({ "status": "stopped", "updatedAt": at }));
    let gone = json!({ "providerSessionId": session["id"], "detachedAt": at });
    [
        fact(
            "provider-session.updated",
            thread,
            about.clone(),
            stopped,
            at,
        ),
        fact("provider-session.detached", thread, about, gone, at),
    ]
}

impl Commands {
    /// Ends the runs and sessions whose agents ended with the last server, and
    /// cancels the work that was meant for them. Only before a client is served:
    /// it cannot tell a turn that is new from one that was left.
    pub fn recover(&self) -> Result<(), String> {
        self.with_owned(|connection| {
            let bound = [("now", &Value::from(to_iso(now_millis())))];
            run(connection, &ledger::DATA.lost, &bound).map(|_| ())
        })?;
        self.record(None, |connection, at| {
            let mut plan = Plan::default();
            let rows = |sql: &str| -> Result<Vec<String>, rusqlite::Error> {
                let mut statement = connection.prepare(sql)?;
                let rows = statement.query_map(DRIVERS, |row| row.get("payload_json"))?;
                rows.collect()
            };
            let parsed = |text: &String| -> Result<Value, Refusal> {
                serde_json::from_str(text)
                    .map_err(|error| ReadError::Document(error.to_string()).into())
            };
            for run in rows(AT_WORK)? {
                let run = parsed(&run)?;
                if run["status"] == "preparing" {
                    plan.facts.extend(prepare::abandoned(connection, &run, at)?);
                    continue;
                }
                let ended = finish::plan(connection, &run, &finish::End::of("interrupted"), at)?;
                plan.facts.extend(ended.facts);
                plan.effects.extend(ended.effects);
            }
            for session in rows(OPEN)? {
                let session = parsed(&session)?;
                let thread: Option<String> = {
                    use rusqlite::OptionalExtension;
                    let sql = "SELECT thread_id FROM orchestration_v2_projection_provider_sessions
                        WHERE provider_session_id = ?1";
                    connection
                        .query_row(sql, [thread::text(&session["id"])], |row| row.get(0))
                        .optional()?
                };
                if let Some(thread) = thread {
                    plan.facts.extend(session_ended(&thread, &session, at));
                }
            }
            Ok((plan, ()))
        })
    }

    /// Ends a session the agent of which is gone.
    pub(super) fn end_session(&self, id: &str) -> Result<(), String> {
        self.record(None, |connection, at| {
            let mut plan = Plan::default();
            if let Some(session) = state::find(connection, "provider_sessions", &id.into())?
                && session["status"] != "stopped"
            {
                let sql = "SELECT thread_id FROM orchestration_v2_projection_provider_sessions
                    WHERE provider_session_id = ?1";
                let thread: String = connection.query_row(sql, [id], |row| row.get(0))?;
                plan.facts.extend(session_ended(&thread, &session, at));
            }
            Ok((plan, ()))
        })
    }
}
