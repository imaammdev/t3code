//! What every kind of agent needs around a turn: what its run is to start with,
//! and the run's facts written while it is at work.

use super::finish::{self, End};
use super::state;
use super::*;

/// What a run needs to start.
pub struct Opening {
    pub run: Value,
    pub thread: Value,
    pub provider_thread: Value,
    pub scope: Value,
    /// How many turns the conversation had.
    pub turns: i64,
    /// Which turn of the conversation this one is, those included that failed
    /// before they began.
    pub ordinal: i64,
}

fn next_ordinal(connection: &Connection, run: &Value) -> Result<i64, Refusal> {
    let sql = "SELECT turns.ordinal
        FROM orchestration_v2_projection_run_attempts attempts
        JOIN orchestration_v2_projection_runs runs ON runs.run_id = attempts.run_id
        LEFT JOIN orchestration_v2_projection_provider_turns turns
          ON turns.run_attempt_id = attempts.attempt_id
        WHERE attempts.provider_thread_id = ?1 AND attempts.attempt_id <> ?2
          AND attempts.thread_id = ?3
          AND json_extract(attempts.payload_json, '$.startedAt') IS NOT NULL
        ORDER BY runs.ordinal DESC, attempts.attempt_ordinal DESC";
    let mut began = connection.prepare_cached(sql)?;
    let about = ["providerThreadId", "activeAttemptId", "threadId"];
    let ids = about.map(|name| thread::text(&run[name]));
    let began = began.query_map(ids, |row| row.get::<_, Option<i64>>(0))?;
    let began = began.collect::<Result<Vec<_>, _>>()?;
    let unstored = began.iter().take_while(|ordinal| ordinal.is_none()).count();
    let last: i64 = connection
        .prepare_cached(
            "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_provider_turns
             WHERE provider_thread_id = ?1",
        )?
        .query_row([ids[0]], |row| row.get(0))?;
    Ok(last + 1 + i64::try_from(unstored).unwrap_or_default())
}

impl Commands {
    /// What a run that waits to start is to start with. Its folder is kept as
    /// it is now.
    pub(super) async fn opening(self: &Arc<Self>, run: &str) -> Result<Option<Opening>, String> {
        let run = run.to_owned();
        let opening = self
            .record_aside(move |connection, _| {
                let run = state::get(connection, "runs", &run.into())?;
                if run["status"] != "starting" {
                    return Ok((Plan::default(), None));
                }
                let thread_id = thread::text(&run["threadId"]);
                let thread = thread::stored_thread(connection, thread_id)
                    .map_err(|error| Refusal::of_thread(thread_id, error))?;
                let provider_thread =
                    state::get(connection, "provider_threads", &run["providerThreadId"])?;
                let node = state::get(connection, "nodes", &run["rootNodeId"])?;
                let scope =
                    state::get(connection, "checkpoint_scopes", &node["checkpointScopeId"])?;
                let turns = connection
                    .prepare_cached(
                        "SELECT COUNT(*) FROM orchestration_v2_projection_provider_turns
                         WHERE provider_thread_id = ?1",
                    )?
                    .query_row([thread::text(&provider_thread["id"])], |row| row.get(0))?;
                let ordinal = next_ordinal(connection, &run)?;
                let opening = Opening {
                    run,
                    thread,
                    provider_thread,
                    scope,
                    turns,
                    ordinal,
                };
                Ok((Plan::default(), Some(opening)))
            })
            .await?;
        if let Some(opening) = &opening {
            let commands = self.clone();
            let (scope, ordinal) = (opening.scope.clone(), opening.run["ordinal"].as_i64());
            let kept = tokio::task::spawn_blocking(move || {
                commands.keep_start(&scope, ordinal.unwrap_or_default());
            });
            kept.await.map_err(|panic| panic.to_string())?;
        }
        Ok(opening)
    }

    /// Ends a run whose agent could not be made ready, and goes on with the next.
    pub(super) async fn give_up(
        self: &Arc<Self>,
        run: Value,
        message: String,
    ) -> Result<(), String> {
        let thread = thread::text(&run["threadId"]).to_owned();
        self.record_aside(move |connection, at| {
            let run_id = thread::text(&run["id"]);
            let plan = match finish::current(connection, run_id, &run["activeAttemptId"])? {
                Some(run) => finish::unopened(connection, &run, &message, at)?,
                None => Plan::default(),
            };
            Ok((plan, ()))
        })
        .await?;
        let commands = self.clone();
        tokio::task::spawn_blocking(move || commands.start_queued(&thread, false))
            .await
            .unwrap_or_else(|panic| Err(panic.to_string()))
    }

    /// What the user wrote for a run.
    pub(super) async fn words_of(self: &Arc<Self>, run: &Value) -> Result<String, String> {
        self.message_text(run["userMessageId"].clone()).await
    }

    pub(super) async fn message_text(self: &Arc<Self>, id: Value) -> Result<String, String> {
        self.record_aside(move |connection, _| {
            let message = state::get(connection, "messages", &id)?;
            Ok((Plan::default(), thread::text(&message["text"]).to_owned()))
        })
        .await
    }

    /// Writes what happened in a turn, while its run is still at work. Whether
    /// it still was.
    pub(super) async fn write_turn(self: &Arc<Self>, run: &Value, facts: Vec<Fact>) -> bool {
        if facts.is_empty() {
            return true;
        }
        let attempt = run["activeAttemptId"].clone();
        let run = thread::text(&run["id"]).to_owned();
        let written = self.record_aside(move |connection, _| {
            let is_current = finish::current(connection, &run, &attempt)?.is_some();
            let facts = if is_current { facts } else { Vec::new() };
            let plan = Plan {
                facts,
                ..Plan::default()
            };
            Ok((plan, is_current))
        });
        written.await.unwrap_or_else(|reason| {
            eprintln!("what an agent did was not saved: {reason}");
            true
        })
    }

    pub(super) async fn write_end(self: &Arc<Self>, run: &Value, end: End) {
        let attempt = run["activeAttemptId"].clone();
        let run = thread::text(&run["id"]).to_owned();
        let written = self.record_aside(move |connection, at| {
            let plan = match finish::current(connection, &run, &attempt)? {
                Some(run) => finish::plan(connection, &run, &end, at)?,
                None => finish::superseded(connection, &run, &attempt, &end, at)?,
            };
            Ok((plan, ()))
        });
        if let Err(reason) = written.await {
            eprintln!("the end of a turn was not saved: {reason}");
        }
    }
}
