//! Takes up the work that turns leave in the outbox.

use super::claude::Actor;
use super::session::{Order, Session};
use super::state;
use super::*;
use crate::providers::claude::setup_of;

/// How long to wait when the outbox could not be read, or says nothing is due.
const IDLE: Duration = Duration::from_secs(60);

impl Commands {
    /// Carries out the work of turns, each thread's in order, until the server
    /// ends.
    pub async fn run_turns_forever(self: Arc<Self>) {
        loop {
            let commands = self.clone();
            let claimed = tokio::task::spawn_blocking(move || commands.claim()).await;
            let (claimed, next) = match claimed.unwrap_or_else(|panic| Err(panic.to_string())) {
                Ok(found) => found,
                Err(reason) => {
                    eprintln!("looking for the work of turns: {reason}");
                    (Vec::new(), None)
                }
            };
            for effect in claimed {
                tokio::spawn(self.clone().take_up(effect));
            }
            let wait = next.map_or(IDLE, |at| {
                Duration::from_millis(u64::try_from(at - now_millis()).unwrap_or(0).max(50))
            });
            tokio::select! {
                () = self.turns.wake.notified() => {}
                () = tokio::time::sleep(wait.min(IDLE)) => {}
            }
        }
    }

    /// Everything that is due, and when more will be.
    fn claim(&self) -> Result<(Vec<Object>, Option<EpochMillis>), String> {
        let (claims, nexts) = (&ledger::DATA.claims, &ledger::DATA.nexts);
        let worker = cleanup::worker();
        let since = Value::from(self.turns.since.as_str());
        let found = self.owned(|connection| {
            let mut found = Vec::new();
            for claim in [&claims.control, &claims.turns, &claims.titles] {
                loop {
                    let now = Value::from(to_iso(now_millis()));
                    let bound = [("worker", &worker), ("now", &now), ("since", &since)];
                    let claimed = run(connection, claim, &bound)?;
                    if claimed.is_empty() {
                        break;
                    }
                    found.extend(claimed);
                }
            }
            let mut next: Option<EpochMillis> = None;
            for query in [&nexts.control, &nexts.turns, &nexts.titles] {
                let rows = run(connection, query, &[("since", &since)])?;
                let at = rows.first().map(|row| thread::text(&row["available_at"]));
                let at = at.and_then(crate::auth::from_iso);
                next = next.into_iter().chain(at).min();
            }
            Ok((found, next))
        });
        let found = found.map_err(|error| error.to_string())?;
        Ok(found.unwrap_or_default())
    }

    async fn take_up(self: Arc<Self>, effect: Object) {
        let request = effect["payload_json"].as_str().unwrap_or_default();
        let done = match serde_json::from_str::<Value>(request) {
            Ok(request) => {
                let thread = thread::text(&effect["thread_id"]).to_owned();
                let command = thread::text(&effect["command_id"]).to_owned();
                let attempts = effect["attempt_count"].as_i64();
                let is_last = attempts.is_none_or(|attempts| attempts >= cleanup::MAX_ATTEMPTS);
                self.do_turn_work(&thread, &command, &request, is_last)
                    .await
            }
            Err(error) => Err(error.to_string()),
        };
        let settled = tokio::task::spawn_blocking(move || {
            self.settle(&effect, &cleanup::worker(), done)?;
            self.wake();
            Ok::<_, String>(())
        });
        if let Ok(Err(reason)) = settled.await {
            eprintln!("settling the work of a turn: {reason}");
        }
    }

    async fn do_turn_work(
        self: &Arc<Self>,
        thread: &str,
        command: &str,
        request: &Value,
        is_last: bool,
    ) -> Result<(), String> {
        let text = |field: &str| thread::text(&request[field]).to_owned();
        let session = text("providerSessionId");
        match thread::text(&request["type"]) {
            kind @ ("provider-turn.start" | "provider-turn.restart") => {
                let run = text("runId");
                if kind == "provider-turn.restart" {
                    let turn = text("providerTurnId");
                    let (over, is_over) = tokio::sync::oneshot::channel();
                    let asked = self.order(&session, None, |done| Order::Interrupt {
                        turn,
                        over: Some(over),
                        done,
                    });
                    asked.await.transpose()?;
                    let _ = is_over.await;
                }
                let Some((session, instance)) = self.session_of(&run).await? else {
                    return Ok(());
                };
                let start = |done| Order::Start {
                    run: run.clone(),
                    is_last,
                    done,
                };
                if let Some(done) = self.order(&session, Some(instance.clone()), start).await {
                    return done;
                }
                // It was let go just then, so another one takes its place.
                (self.order(&session, Some(instance), start).await)
                    .unwrap_or_else(|| Err("The provider session has ended.".to_owned()))
            }
            "provider-turn.interrupt" => {
                let turn = text("providerTurnId");
                let asked = self.order(&session, None, |done| Order::Interrupt {
                    turn,
                    over: None,
                    done,
                });
                match asked.await {
                    Some(done) => done,
                    None => self.end_lost(text("providerTurnId")).await,
                }
            }
            "provider-turn.steer" => {
                let order = |done| Order::Steer {
                    request: request.clone(),
                    done,
                };
                match self.order(&session, None, order).await {
                    Some(done) => done,
                    None => self.unread(request).await,
                }
            }
            "runtime-request.respond" => {
                let request = request.clone();
                self.order(&session, None, |done| Order::Respond { request, done })
                    .await
                    .unwrap_or_else(|| Err("The provider session has ended.".to_owned()))
            }
            "provider-session.detach" => {
                match self
                    .order(&session, None, |done| Order::Stop { done })
                    .await
                {
                    Some(done) => done,
                    None => {
                        self.aside(move |commands| commands.end_session(&session))
                            .await
                    }
                }
            }
            "delegated-tasks.stop" => Ok(()),
            "thread-title.generate" => {
                let (thread, command) = (thread.to_owned(), command.to_owned());
                self.aside(move |commands| commands.keep_title(&thread, &command))
                    .await
            }
            kind => Err(format!("The Rust server cannot do {kind}.")),
        }
    }

    pub(super) async fn aside(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let commands = self.clone();
        tokio::task::spawn_blocking(move || work(&commands))
            .await
            .unwrap_or_else(|panic| Err(panic.to_string()))
    }

    /// The session a run is to start in, unless it no longer waits to start.
    async fn session_of(self: &Arc<Self>, run: &str) -> Result<Option<(String, String)>, String> {
        let run = Value::from(run);
        self.record_aside(move |connection, _| {
            let run = state::find(connection, "runs", &run)?;
            let Some(run) = run.filter(|run| run["status"] == "starting") else {
                return Ok((Plan::default(), None));
            };
            let thread = state::get(connection, "provider_threads", &run["providerThreadId"])?;
            let text = |value: &Value| thread::text(value).to_owned();
            let found = (
                text(&thread["providerSessionId"]),
                text(&run["providerInstanceId"]),
            );
            Ok((Plan::default(), Some(found)))
        })
        .await
    }

    /// Ends the run of a turn whose agent is gone.
    async fn end_lost(self: &Arc<Self>, turn: String) -> Result<(), String> {
        self.record_aside(move |connection, at| {
            let none = Ok((Plan::default(), ()));
            let Some(turn) = state::find(connection, "provider_turns", &turn.into())? else {
                return none;
            };
            let attempt = state::get(connection, "run_attempts", &turn["runAttemptId"])?;
            let run = thread::text(&attempt["runId"]);
            match finish::current(connection, run, &attempt["id"])? {
                Some(run) => {
                    let end = finish::End::of("interrupted");
                    Ok((finish::plan(connection, &run, &end, at)?, ()))
                }
                None => none,
            }
        })
        .await
    }

    /// Gives a session an order and waits until it is carried out. One that is
    /// not open is opened for an `instance`, or else there is no answer.
    async fn order(
        self: &Arc<Self>,
        session: &str,
        instance: Option<String>,
        order: impl FnOnce(tokio::sync::oneshot::Sender<Result<(), String>>) -> Order,
    ) -> Option<Result<(), String>> {
        let (done, answer) = tokio::sync::oneshot::channel();
        {
            let mut sessions = self.turns.sessions();
            let known = sessions.get(session).filter(|known| !known.is_closed());
            let orders = match (known, instance) {
                (Some(known), _) => known.clone(),
                (None, None) => return None,
                (None, Some(instance)) => {
                    let start = match setup_of(&self.settings(), &instance).is_some() {
                        true => Actor::start,
                        false => Session::start,
                    };
                    let orders = start(self.clone(), session.to_owned(), instance);
                    sessions.insert(session.to_owned(), orders.clone());
                    orders
                }
            };
            orders.send(order(done)).ok()?;
        }
        // A session that ended meanwhile has settled what it was doing.
        answer.await.ok()
    }
}
