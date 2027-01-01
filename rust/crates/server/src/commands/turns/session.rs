//! An agent at work for one thread, and what it does written down as it
//! happens.
//!
//! Each session is a task of its own. It takes orders from the worker and
//! messages from the agent one at a time, so that what it writes is in the
//! order it happened.

use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;

use super::finish::{self, End};
use super::state;
use super::streaming::Filter;
use super::*;
use crate::providers::agent::{Agent, AgentError, Incoming, launch_of};

/// How long an agent told to stop its turn may take before it is ended.
const STOPPING: Duration = Duration::from_secs(10);
/// How long an agent may take to start and to open its conversation.
const OPENING: Duration = Duration::from_secs(60);
const TEXT_KINDS: [&str; 2] = ["assistant_message", "reasoning"];

type Done = oneshot::Sender<Result<(), String>>;

/// What the worker asks of a session. It is answered once that is under way.
pub enum Order {
    /// `is_last` when no other try follows one that could not open the session.
    Start {
        run: String,
        is_last: bool,
        done: Done,
    },
    /// `over` is let go of when the turn has ended and its end is written.
    Interrupt {
        turn: String,
        over: Option<oneshot::Sender<()>>,
        done: Done,
    },
    Respond {
        request: Value,
        done: Done,
    },
    Stop {
        done: Done,
    },
}

/// A piece of text the agent is writing.
struct Text {
    kind: &'static str,
    native: String,
    text: String,
    since: String,
}

struct Tool {
    call: Value,
    /// The item as it was last written.
    item: Value,
    since: String,
    updates: usize,
}

/// Something the agent waits for an answer to.
struct Asked {
    call: Value,
    method: String,
    options: Value,
}

struct Todo {
    node: Value,
    id: String,
    steps: Vec<Value>,
}

struct Turn {
    run: Value,
    /// The id of the provider's turn, and the agent's own name for it.
    id: String,
    native: String,
    call: u64,
    filter: Filter,
    texts: [usize; 2],
    text: Option<Text>,
    tools: HashMap<String, Tool>,
    todo: Option<Todo>,
    asked: HashMap<String, Asked>,
    /// When the agent is ended if it has not stopped by then.
    stop_by: Option<Instant>,
    accepts_all: bool,
    /// Held by whoever waits for the end of the turn.
    over: Option<oneshot::Sender<()>>,
}

pub struct Session {
    commands: Arc<Commands>,
    id: String,
    instance: String,
    agent: Option<(Agent, mpsc::UnboundedReceiver<Incoming>)>,
    /// The agent's name for the conversation, and the model it uses.
    native: String,
    model: String,
    /// The session as it was when the agent opened it.
    record: Value,
    questions: usize,
    turn: Option<Turn>,
    /// When the agent is let go if it gets nothing to do until then.
    idle_by: Option<Instant>,
}

enum Next {
    Order(Option<Order>),
    Agent(Option<Incoming>),
    Due,
}

fn reference(native: &str, strength: &str) -> Value {
    json!({ "driver": DRIVER, "nativeId": native, "strength": strength })
}

fn told(error: &AgentError) -> String {
    match error {
        AgentError::Refused { message, .. } => message.clone(),
        AgentError::Ended(Some(code)) => format!("The agent ended with exit code {code}."),
        AgentError::Ended(None) => "The agent ended.".to_owned(),
    }
}

/// What an agent said when it was started.
struct Opened {
    native: String,
    model: String,
    capabilities: Value,
}

/// What can be done with an agent: what holds for all, and what it says itself.
fn capabilities(agent: &Value, models: &Value) -> Value {
    let mut capabilities = ledger::DATA.capabilities.clone();
    let mut set = |part: &str, name: &str, can: bool| capabilities[part][name] = can.into();
    let can_load = agent["loadSession"] == true;
    let can_fork = !agent["sessionCapabilities"]["fork"].is_null();
    set(
        "sessions",
        "supportsModelSwitchInSession",
        !models.is_null(),
    );
    set("threads", "canReadThreadSnapshot", can_load);
    set("threads", "canForkThread", can_fork);
    set("tools", "supportsMcpTools", true);
    set(
        "checkpointing",
        "providerCanReadConversationSnapshot",
        can_load,
    );
    capabilities
}

/// What goes along with a prompt, and what is written once it was sent.
struct Told {
    context: String,
    later: Vec<Fact>,
}

/// What a run needs to start.
struct Opening {
    run: Value,
    thread: Value,
    provider_thread: Value,
    scope: Value,
    /// How many turns the conversation had.
    turns: i64,
}

impl Session {
    pub fn start(
        commands: Arc<Commands>,
        id: String,
        instance: String,
    ) -> mpsc::UnboundedSender<Order> {
        let (orders, received) = mpsc::unbounded_channel();
        let session = Self {
            commands,
            id,
            instance,
            agent: None,
            native: String::new(),
            model: String::new(),
            record: Value::Null,
            questions: 0,
            turn: None,
            idle_by: None,
        };
        tokio::spawn(session.work(received));
        orders
    }

    async fn work(mut self, mut orders: mpsc::UnboundedReceiver<Order>) {
        loop {
            let working = self.turn.as_ref().and_then(|turn| {
                let text = turn.filter.next_due().map(|due| {
                    let wait = u64::try_from(due - now_millis()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
                text.into_iter().chain(turn.stop_by).min()
            });
            let due = match self.turn.is_some() {
                true => working,
                false => self.idle_by,
            };
            let next = {
                let sleep = async {
                    match due {
                        Some(due) => tokio::time::sleep_until(due).await,
                        None => std::future::pending().await,
                    }
                };
                let incoming = async {
                    match &mut self.agent {
                        Some((_, incoming)) => incoming.recv().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    incoming = incoming => Next::Agent(incoming),
                    order = orders.recv() => Next::Order(order),
                    () = sleep => Next::Due,
                }
            };
            match next {
                Next::Order(None) => return,
                Next::Order(Some(Order::Stop { done })) => {
                    let _ = done.send(self.stop(&End::of("interrupted")).await);
                    return;
                }
                Next::Order(Some(Order::Start { run, is_last, done })) => {
                    let started = self.begin(&run, is_last).await;
                    let _ = done.send(started);
                }
                Next::Order(Some(Order::Interrupt { turn, over, done })) => {
                    let _ = done.send(self.interrupt(&turn, over).await);
                }
                Next::Order(Some(Order::Respond { request, done })) => {
                    let _ = done.send(self.respond(&request));
                }
                Next::Agent(Some(Incoming::Ended(_)) | None) => {
                    let end =
                        End::failed("transport_error", "The agent ended before its turn did.");
                    if let Err(reason) = self.stop(&end).await {
                        eprintln!("a provider session ended: {reason}");
                    }
                    return;
                }
                Next::Agent(Some(incoming)) => self.hear(incoming).await,
                Next::Due if self.turn.is_none() => {
                    if let Err(reason) = self.stop(&End::of("interrupted")).await {
                        eprintln!("letting an idle agent go: {reason}");
                    }
                    return;
                }
                Next::Due => self.due().await,
            }
        }
    }

    fn agent(&self) -> Option<&Agent> {
        self.agent.as_ref().map(|(agent, _)| agent)
    }

    /// Ends the agent, and what it was doing.
    async fn stop(&mut self, end: &End) -> Result<(), String> {
        self.commands.turns.sessions().remove(&self.id);
        if let Some((agent, _)) = self.agent.take() {
            agent.stop();
        }
        self.end_turn(end).await;
        let (commands, id) = (self.commands.clone(), self.id.clone());
        tokio::task::spawn_blocking(move || commands.end_session(&id))
            .await
            .unwrap_or_else(|panic| Err(panic.to_string()))
    }

    async fn open(&self, run: &str) -> Result<Option<Opening>, String> {
        let run = run.to_owned();
        self.commands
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
                let opening = Opening {
                    run,
                    thread,
                    provider_thread,
                    scope,
                    turns,
                };
                Ok((Plan::default(), Some(opening)))
            })
            .await
    }

    /// Starts the agent, if need be, and has it use the model of a run.
    async fn prepare(&mut self, opening: &Opening) -> Result<(), String> {
        let commands = self.commands.clone();
        let launch = launch_of(&commands.settings(), &self.instance)
            .ok_or("The provider for this thread is disabled or cannot run here.")?;
        let cwd = thread::text(&opening.scope["cwd"]);
        if self.agent.is_none() {
            if !Path::new(cwd).is_dir() {
                return Err(format!("{}{cwd}", ledger::DATA.missing_folder.message));
            }
            let (agent, incoming) = Agent::start(&launch, Path::new(cwd))
                .map_err(|error| format!("The agent could not be started: {error}"))?;
            let opened = async {
                let hello = json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                        "elicitation": { "form": {} },
                    },
                    "clientInfo": { "name": "t3-code", "version": env!("CARGO_PKG_VERSION") },
                });
                let hello = agent.request("initialize", hello).await?;
                let known = &opening.provider_thread["nativeThreadRef"]["nativeId"];
                let mut setup = json!({ "cwd": cwd, "mcpServers": [] });
                let method = match known.is_null() {
                    true => "session/new",
                    false => {
                        setup["sessionId"] = known.clone();
                        "session/load"
                    }
                };
                let answer = agent.request(method, setup).await?;
                let native = answer["sessionId"].as_str().or(known.as_str());
                Ok(Opened {
                    native: native.unwrap_or_default().to_owned(),
                    model: thread::text(&answer["models"]["currentModelId"]).to_owned(),
                    capabilities: capabilities(&hello["agentCapabilities"], &answer["models"]),
                })
            };
            let opened = tokio::time::timeout(OPENING, opened).await;
            let opened: Result<Opened, AgentError> =
                opened.map_err(|_| "The agent took too long to start.".to_owned())?;
            let opened = opened.map_err(|error| told(&error))?;
            (self.native, self.model) = (opened.native, opened.model);
            let at = to_iso(now_millis());
            self.record = json!({
                "id": self.id,
                "driver": DRIVER,
                "providerInstanceId": self.instance,
                "status": "ready",
                "cwd": cwd,
                "model": opening.run["modelSelection"]["model"],
                "capabilities": opened.capabilities,
                "createdAt": at,
                "updatedAt": at,
                "lastError": null,
            });
            self.agent = Some((agent, incoming));
        }
        let wanted = thread::text(&opening.run["modelSelection"]["model"]);
        if self.model != wanted {
            let agent = self.agent().ok_or("The agent ended.")?;
            let choice = json!({ "sessionId": self.native, "modelId": wanted });
            match agent.request("session/set_model", choice).await {
                Ok(_) => self.model = wanted.to_owned(),
                Err(AgentError::Refused { .. }) => {
                    return Err(format!(
                        "The agent did not accept the model \"{wanted}\". Choose another model for this provider, then retry."
                    ));
                }
                Err(error) => return Err(told(&error)),
            }
        }
        Ok(())
    }

    /// `provider-turn.start`.
    async fn begin(&mut self, run: &str, is_last: bool) -> Result<(), String> {
        let Some(opening) = self.open(run).await? else {
            return Ok(());
        };
        let commands = self.commands.clone();
        let (scope, ordinal) = (opening.scope.clone(), opening.run["ordinal"].as_i64());
        let kept = tokio::task::spawn_blocking(move || {
            commands.keep_start(&scope, ordinal.unwrap_or_default());
        });
        kept.await.map_err(|panic| panic.to_string())?;
        let was_open = self.agent.is_some();
        let run = opening.run.clone();
        if let Err(message) = self.prepare(&opening).await {
            if !was_open {
                self.agent = None;
            }
            // A folder that is gone does not come back by itself.
            if !is_last && Path::new(thread::text(&opening.scope["cwd"])).is_dir() {
                return Err(message);
            }
            let thread = thread::text(&run["threadId"]).to_owned();
            self.commands
                .record_aside(move |connection, at| {
                    let run_id = thread::text(&run["id"]);
                    let plan = match finish::current(connection, run_id, &run["activeAttemptId"])? {
                        Some(run) => finish::unopened(connection, &run, &message, at)?,
                        None => Plan::default(),
                    };
                    Ok((plan, ()))
                })
                .await?;
            let commands = self.commands.clone();
            return tokio::task::spawn_blocking(move || commands.start_queued(&thread, false))
                .await
                .unwrap_or_else(|panic| Err(panic.to_string()));
        }
        let native = format!("{}:turn:{}", self.native, opening.turns + 1);
        let id = ids::provider_turn(DRIVER, &ids::scoped(&self.instance, &native));
        let text = self.message(&run).await?;
        let opened = self.opened(&opening, &text, &id, &native).await?;
        let Some((run, besides)) = opened else {
            // It was interrupted meanwhile. An agent nothing was asked of is let go.
            if !was_open {
                self.agent = None;
            }
            return Ok(());
        };
        let agent = self.agent().ok_or("The agent ended.")?;
        let prompt = json!({
            "sessionId": self.native,
            "prompt": [{ "type": "text", "text": handoff::prompt(&besides.context, &text) }],
        });
        let call = agent.send("session/prompt", prompt);
        let mode = self
            .commands
            .settings()
            .get("responseStreamingMode")
            .clone();
        self.turn = Some(Turn {
            accepts_all: opening.thread["runtimeMode"] == "full-access",
            run,
            id,
            native,
            call: *call.as_ref().unwrap_or(&0),
            filter: Filter::new(&mode),
            texts: [0; 2],
            text: None,
            tools: HashMap::new(),
            todo: None,
            asked: HashMap::new(),
            stop_by: None,
            over: None,
        });
        if !besides.later.is_empty() && !self.write(besides.later).await {
            // It was stopped while the prompt was on its way.
            if let Some((agent, _)) = self.agent.take() {
                agent.stop();
            }
            self.turn = None;
            return Ok(());
        }
        if let Err(error) = call {
            self.end_turn(&End::failed("transport_error", &told(&error)))
                .await;
        }
        Ok(())
    }

    async fn message(&self, run: &Value) -> Result<String, String> {
        let id = run["userMessageId"].clone();
        self.commands
            .record_aside(move |connection, _| {
                let message = state::get(connection, "messages", &id)?;
                Ok((Plan::default(), thread::text(&message["text"]).to_owned()))
            })
            .await
    }

    /// Says that the session is open and that the run is under way, unless it
    /// was interrupted before.
    async fn opened(
        &self,
        opening: &Opening,
        text: &str,
        turn: &str,
        native_turn: &str,
    ) -> Result<Option<(Value, Told)>, String> {
        let text = text.to_owned();
        let (run, thread) = (opening.run.clone(), opening.thread.clone());
        let (record, instance) = (self.record.clone(), self.instance.clone());
        let (native, ordinal) = (self.native.clone(), opening.turns + 1);
        let (turn, native_turn) = (turn.to_owned(), native_turn.to_owned());
        self.commands
            .record_aside(move |connection, at| {
                let run_id = thread::text(&run["id"]);
                let found = finish::current(connection, run_id, &run["activeAttemptId"])?;
                let Some(run) = found.filter(|run| run["status"] == "starting") else {
                    return Ok((Plan::default(), None));
                };
                let thread_id = thread::text(&run["threadId"]);
                let mut facts = Vec::new();
                let mut push = |kind, about: &Value, payload| {
                    facts.push(fact(kind, thread_id, about.clone(), payload, at))
                };
                let about = json!({ "driver": DRIVER, "providerInstanceId": instance });
                let session = with(&record, json!({ "updatedAt": at }));
                let live = state::live_sessions(connection, thread_id)?;
                if !live.iter().any(|live| live["id"] == session["id"]) {
                    push("provider-session.attached", &about, session.clone());
                }
                push("provider-session.updated", &about, session);
                let row = state::get(connection, "provider_threads", &run["providerThreadId"])?;
                let is_new = row["nativeThreadRef"].is_null();
                let kept = match is_new {
                    // Said only of a conversation that is gone on with.
                    true => without(without(row.clone(), "pendingBackgroundTasks"), "goal"),
                    false => row.clone(),
                };
                let opened = with(
                    &kept,
                    json!({
                        "nativeThreadRef": reference(&native, "strong"),
                        "status": "active",
                        "lastRunOrdinal": run["ordinal"],
                        "contextUsage": null,
                        "nativeMetadata": { "itemIdentityVersion": 2 },
                        "updatedAt": at,
                    }),
                );
                push("provider-thread.updated", &about, opened.clone());
                let running = json!({ "status": "running", "startedAt": at });
                // One that begins again after it was steered started before.
                let since = match run["startedAt"].is_null() {
                    true => at.into(),
                    false => run["startedAt"].clone(),
                };
                let run = with(&run, json!({ "status": "running", "startedAt": since }));
                push("run.updated", &about_run(&run), run.clone());
                let attempt = state::get(connection, "run_attempts", &run["activeAttemptId"])?;
                let mut attempt = with(&attempt, running.clone());
                attempt["nativeThreadId"] = native.as_str().into();
                attempt["startedModes"] = json!({
                    "runtimeMode": thread["runtimeMode"],
                    "interactionMode": thread["interactionMode"],
                });
                push("run-attempt.updated", &about_run(&run), attempt.clone());
                let node = state::get(connection, "nodes", &run["rootNodeId"])?;
                push("node.updated", &about_run(&run), with(&node, running));
                let told = handoff::of_run(connection, &run, &native, &text, at)?;
                let about_handoff = json!({
                    "runId": run["id"], "providerInstanceId": instance,
                });
                for handoff in told.offered {
                    push("context-handoff.updated", &about_handoff, handoff);
                }
                // What the agent is told besides is known to have arrived only
                // after the prompt went out, and the turn begins with that.
                let mut later = Vec::new();
                let waits = !told.delivered.is_empty();
                let mut push = |kind, about: &Value, payload| {
                    let fact = fact(kind, thread_id, about.clone(), payload, at);
                    match waits {
                        true => later.push(fact),
                        false => facts.push(fact),
                    }
                };
                for handoff in told.delivered {
                    push("context-handoff.updated", &about_handoff, handoff);
                }
                let about = about_node(&run, &run["rootNodeId"]);
                let turn = json!({
                    "id": turn,
                    "providerThreadId": row["id"],
                    "nodeId": run["rootNodeId"],
                    "runAttemptId": attempt["id"],
                    "nativeTurnRef": reference(&native_turn, "weak"),
                    "ordinal": ordinal,
                    "status": "running",
                    "startedAt": at,
                    "completedAt": null,
                });
                push("provider-turn.updated", &about, turn);
                let mut active = opened;
                for (name, default) in
                    [("pendingBackgroundTasks", json!([])), ("goal", Value::Null)]
                {
                    if active.get(name).is_none() {
                        active[name] = default;
                    }
                }
                push("provider-thread.updated", &about, active);
                let plan = Plan {
                    facts,
                    ..Plan::default()
                };
                let told = Told {
                    context: told.context,
                    later,
                };
                Ok((plan, Some((run, told))))
            })
            .await
    }

    /// Writes what happened in the turn, while its run is still at work.
    /// Whether it still was.
    async fn write(&self, facts: Vec<Fact>) -> bool {
        let Some(turn) = self.turn.as_ref().filter(|_| !facts.is_empty()) else {
            return true;
        };
        let run = thread::text(&turn.run["id"]).to_owned();
        let attempt = turn.run["activeAttemptId"].clone();
        let written = self.commands.record_aside(move |connection, _| {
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

    async fn tell(&mut self, facts: Vec<Fact>) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let now = now_millis();
        let facts = facts
            .into_iter()
            .filter_map(|fact| turn.filter.pass(fact, now))
            .collect();
        self.write(facts).await;
    }

    async fn due(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if turn.stop_by.is_some_and(|at| at <= Instant::now()) {
            // It ends with what it was doing, and is started again for the next turn.
            if let Some(agent) = self.agent() {
                agent.stop();
            }
            if let Some(turn) = &mut self.turn {
                turn.stop_by = None;
            }
            return;
        }
        let facts = turn.filter.take_due(now_millis());
        self.write(facts).await;
    }

    async fn end_turn(&mut self, end: &End) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let at = to_iso(now_millis());
        let facts = turn.close_text(&self.instance, &at);
        self.tell(facts).await;
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        let over = turn.over.take();
        let can_resume = self.record["capabilities"]["threads"]["canReadThreadSnapshot"] == true;
        let minutes = match can_resume {
            true => ledger::DATA.idle_minutes.resumable,
            false => ledger::DATA.idle_minutes.other,
        };
        self.idle_by = Some(Instant::now() + Duration::from_secs(minutes * 60));
        let end = End {
            status: end.status,
            failure: end.failure.clone(),
        };
        let run = thread::text(&turn.run["id"]).to_owned();
        let attempt = turn.run["activeAttemptId"].clone();
        let written = self.commands.record_aside(move |connection, at| {
            let plan = match finish::current(connection, &run, &attempt)? {
                Some(run) => finish::plan(connection, &run, &end, at)?,
                None => finish::superseded(connection, &run, &attempt, &end, at)?,
            };
            Ok((plan, ()))
        });
        if let Err(reason) = written.await {
            eprintln!("the end of a turn was not saved: {reason}");
        }
        drop(over);
    }

    /// `provider-turn.interrupt`. A turn that ended meanwhile needs none.
    async fn interrupt(
        &mut self,
        turn_id: &str,
        over: Option<oneshot::Sender<()>>,
    ) -> Result<(), String> {
        let native = self.native.clone();
        let Some((agent, _)) = &self.agent else {
            return Ok(());
        };
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == turn_id) else {
            return Ok(());
        };
        turn.stop_by = Some(Instant::now() + STOPPING);
        turn.over = over.or(turn.over.take());
        for (_, asked) in turn.asked.drain() {
            agent.answer(&asked.call, asked.turned_down());
        }
        agent.notify("session/cancel", json!({ "sessionId": native }));
        Ok(())
    }

    /// `runtime-request.respond`.
    fn respond(&mut self, request: &Value) -> Result<(), String> {
        let id = thread::text(&request["requestId"]);
        let (Some((agent, _)), Some(turn)) = (&self.agent, &mut self.turn) else {
            return Err(format!("Nothing waits for an answer to {id}."));
        };
        let asked = turn
            .asked
            .remove(id)
            .ok_or_else(|| format!("Nothing waits for an answer to {id}."))?;
        let decision = request["decision"].as_str();
        let answer = match asked.method.as_str() {
            "elicitation/create" => match (decision, &request["answers"]) {
                (None | Some("accept"), answers) if !answers.is_null() => {
                    json!({ "action": "accept", "content": answers })
                }
                _ => asked.turned_down(),
            },
            _ => match tools::option_for(&asked.options, decision.unwrap_or("cancel")) {
                Some(option) => chosen(option),
                None => asked.turned_down(),
            },
        };
        agent.answer(&asked.call, answer);
        Ok(())
    }

    async fn hear(&mut self, incoming: Incoming) {
        match incoming {
            Incoming::Notification { method, params } if method == "session/update" => {
                let instance = self.instance.clone();
                let native = self.native.clone();
                let Some(turn) = &mut self.turn else {
                    return;
                };
                let at = to_iso(now_millis());
                let facts = turn.follow(&instance, &native, &params["update"], &at);
                self.tell(facts).await;
            }
            Incoming::Notification { .. } | Incoming::Ended(_) => {}
            Incoming::Request { id, method, params } => self.asked(&id, method, &params).await,
            Incoming::Answer { call, answer } => {
                let Some(turn) = self.turn.as_ref().filter(|turn| turn.call == call) else {
                    return;
                };
                let was_stopped = turn.stop_by.is_some();
                let end = match answer {
                    _ if was_stopped => End::of("interrupted"),
                    Ok(answer) if answer["stopReason"] == "cancelled" => End::of("cancelled"),
                    Ok(_) => End::of("completed"),
                    Err(error) => End::failed("provider_error", &told(&error)),
                };
                self.end_turn(&end).await;
            }
        }
    }

    /// A question of the agent's: whether it may do something, or what to do.
    async fn asked(&mut self, call: &Value, method: String, params: &Value) {
        let Some((agent, _)) = &self.agent else {
            return;
        };
        let is_permission = method == "session/request_permission";
        if !is_permission && method != "elicitation/create" {
            agent.refuse(call, &method);
            return;
        }
        let asked = Asked {
            call: call.clone(),
            method,
            options: params["options"].clone(),
        };
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.stop_by.is_none()) else {
            agent.answer(call, asked.turned_down());
            return;
        };
        if is_permission && turn.accepts_all {
            let options = &asked.options;
            let option = tools::option_for(options, "accept")
                .or_else(|| tools::option_for(options, "acceptForSession"));
            agent.answer(call, option.map_or_else(|| asked.turned_down(), chosen));
            return;
        }
        let at = to_iso(now_millis());
        let (native, kind, what, questions);
        if is_permission {
            let tool = &params["toolCall"];
            native = thread::text(&tool["toolCallId"]).to_owned();
            let known = turn.tools.get(&native).map_or(tool, |tool| &tool.call);
            let command = tool["rawInput"]["command"].as_str();
            let command = command.or(known["rawInput"]["command"].as_str());
            what = command
                .or(tool["title"].as_str())
                .unwrap_or_default()
                .to_owned();
            kind = tools::request_kind(if tool["kind"].is_null() { known } else { tool });
            questions = Vec::new();
        } else {
            native = format!("{}:elicitation:{}", turn.native, self.questions);
            self.questions += 1;
            let Some(found) = tools::questions(params) else {
                agent.answer(call, asked.turned_down());
                return;
            };
            (kind, what, questions) = ("user_input", String::new(), found);
        }
        let request = ids::runtime_request(DRIVER, &turn.id, Some(&native));
        let scoped = ids::scoped(&self.instance, &native);
        let id = |prefix: &str| match is_permission {
            true => ids::of_request(prefix, &request),
            false => ids::of_item(prefix, DRIVER, &scoped),
        };
        let node_kind = match is_permission {
            true => "approval_request",
            false => "user_input_request",
        };
        let node = turn.node(&id("node"), node_kind, reference(&native, "weak"), &at);
        let node = with(
            &node,
            json!({ "status": "waiting", "runtimeRequestId": request }),
        );
        let row = json!({
            "id": request,
            "nodeId": node["id"],
            "providerTurnId": turn.id,
            "nativeRequestRef": reference(&native, "weak"),
            "kind": kind,
            "status": "pending",
            "responseCapability": { "type": "live", "providerSessionId": self.id },
            "createdAt": at,
            "resolvedAt": null,
        });
        let fields = match is_permission {
            true => json!({
                "type": "approval_request",
                "requestId": request,
                "requestKind": kind,
                "prompt": what,
            }),
            false => json!({
                "type": "user_input_request",
                "requestId": request,
                "questions": questions,
            }),
        };
        let item = turn.item(&id("turn-item"), &node, "waiting", &at, fields);
        let about = about_node(&turn.run, &node["id"]);
        let mut facts = turn.close_text(&self.instance, &at);
        for (kind, payload) in [
            ("node.updated", node),
            ("runtime-request.updated", row),
            ("turn-item.updated", item),
        ] {
            facts.push(turn.fact(kind, &about, payload, &at));
        }
        turn.asked.insert(request, asked);
        self.tell(facts).await;
    }
}

fn chosen(option: &str) -> Value {
    json!({ "outcome": { "outcome": "selected", "optionId": option } })
}

impl Asked {
    fn turned_down(&self) -> Value {
        match self.method.as_str() {
            "elicitation/create" => json!({ "action": "cancel" }),
            _ => json!({ "outcome": { "outcome": "cancelled" } }),
        }
    }
}

impl Turn {
    fn fact(&self, kind: &'static str, about: &Value, payload: Value, at: &str) -> Fact {
        fact(
            kind,
            thread::text(&self.run["threadId"]),
            about.clone(),
            payload,
            at,
        )
    }

    fn node(&self, id: &str, kind: &str, native: Value, at: &str) -> Value {
        json!({
            "id": id,
            "threadId": self.run["threadId"],
            "runId": self.run["id"],
            "parentNodeId": self.run["rootNodeId"],
            "rootNodeId": self.run["rootNodeId"],
            "kind": kind,
            "status": "running",
            "countsForRun": kind == "tool_call",
            "providerThreadId": self.run["providerThreadId"],
            "providerTurnId": self.id,
            "nativeItemRef": native,
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": at,
            "completedAt": null,
        })
    }

    fn item(&self, id: &str, node: &Value, status: &str, at: &str, fields: Value) -> Value {
        let item = json!({
            "id": id,
            "threadId": self.run["threadId"],
            "runId": self.run["id"],
            "nodeId": node["id"],
            "providerThreadId": self.run["providerThreadId"],
            "providerTurnId": self.id,
            "nativeItemRef": node["nativeItemRef"],
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": null,
            "startedAt": node["startedAt"],
            "completedAt": node["completedAt"],
            "updatedAt": at,
        });
        with(&item, fields)
    }

    fn follow(&mut self, instance: &str, session: &str, update: &Value, at: &str) -> Vec<Fact> {
        match thread::text(&update["sessionUpdate"]) {
            "agent_message_chunk" => self.say(0, &update["content"], instance, at),
            "agent_thought_chunk" => self.say(1, &update["content"], instance, at),
            "tool_call" | "tool_call_update" => self.use_tool(instance, session, update, at),
            "plan" => {
                let mut facts = self.close_text(instance, at);
                facts.extend(self.plan(instance, &update["entries"], at));
                facts
            }
            _ => Vec::new(),
        }
    }

    /// Takes up a piece of text. Another kind of text ends the one before.
    fn say(&mut self, kind: usize, content: &Value, instance: &str, at: &str) -> Vec<Fact> {
        let piece = match thread::text(&content["type"]) {
            "text" => thread::text(&content["text"]),
            _ => "",
        };
        if piece.is_empty() {
            return Vec::new();
        }
        let is_same = |text: &Text| text.kind == TEXT_KINDS[kind];
        let mut facts = match self.text.as_ref().is_some_and(is_same) {
            true => Vec::new(),
            false => self.close_text(instance, at),
        };
        if self.text.is_none() {
            let name = ["assistant", "reasoning"][kind];
            let native = format!("{}:{name}:{}", self.native, self.texts[kind]);
            self.texts[kind] += 1;
            let text = Text {
                kind: TEXT_KINDS[kind],
                native,
                text: String::new(),
                since: at.to_owned(),
            };
            facts.extend(
                self.write_text(&text, instance, false, at)
                    .into_iter()
                    .next(),
            );
            self.text = Some(text);
        }
        let Some(mut text) = self.text.take() else {
            return facts;
        };
        text.text.push_str(piece);
        facts.extend(
            self.write_text(&text, instance, false, at)
                .into_iter()
                .skip(1),
        );
        self.text = Some(text);
        facts
    }

    /// The node of a text, its message and its item.
    fn write_text(&self, text: &Text, instance: &str, is_done: bool, at: &str) -> Vec<Fact> {
        let scoped = ids::scoped(instance, &text.native);
        let id = |prefix: &str| ids::of_item(prefix, DRIVER, &scoped);
        let native = reference(&text.native, "weak");
        let mut node = self.node(&id("node"), text.kind, native, &text.since);
        let status = if is_done { "completed" } else { "running" };
        if is_done {
            node = with(&node, json!({ "status": status, "completedAt": at }));
        }
        let about = about_node(&self.run, &node["id"]);
        let mut fields = json!({
            "type": text.kind, "text": text.text, "streaming": !is_done,
        });
        let mut facts = vec![self.fact("node.updated", &about, node.clone(), at)];
        if text.kind == TEXT_KINDS[0] {
            fields["messageId"] = id("message").into();
            let message = json!({
                "createdBy": "agent",
                "creationSource": "provider",
                "id": id("message"),
                "threadId": self.run["threadId"],
                "runId": self.run["id"],
                "nodeId": node["id"],
                "role": "assistant",
                "text": text.text,
                "attachments": [],
                "streaming": !is_done,
                "createdAt": text.since,
                "updatedAt": at,
            });
            facts.push(self.fact("message.updated", &about, message, at));
        }
        let item = self.item(&id("turn-item"), &node, status, at, fields);
        facts.push(self.fact("turn-item.updated", &about, item, at));
        facts
    }

    fn close_text(&mut self, instance: &str, at: &str) -> Vec<Fact> {
        let text = self.text.take();
        text.map_or_else(Vec::new, |text| self.write_text(&text, instance, true, at))
    }

    fn use_tool(&mut self, instance: &str, session: &str, update: &Value, at: &str) -> Vec<Fact> {
        let native = thread::text(&update["toolCallId"]).to_owned();
        let known = self.tools.remove(&native);
        let mut facts = match &known {
            Some(_) => Vec::new(),
            None => self.close_text(instance, at),
        };
        let is_new = known.is_none();
        let mut tool = known.unwrap_or_else(|| Tool {
            call: json!({}),
            item: Value::Null,
            since: at.to_owned(),
            updates: 0,
        });
        tools::merge(&mut tool.call, update);
        tool.updates += 1;
        let status = tools::status(&tool.call);
        let scoped = ids::scoped(instance, &format!("{session}:tool:{native}"));
        let id = |prefix: &str| ids::of_item(prefix, DRIVER, &scoped);
        let mut node = self.node(
            &id("node"),
            "tool_call",
            reference(&native, "strong"),
            &tool.since,
        );
        let has_ended = matches!(status, "completed" | "failed");
        if has_ended {
            node = with(&node, json!({ "status": status, "completedAt": at }));
        }
        let item = self.item(
            &id("turn-item"),
            &node,
            status,
            at,
            tools::describe(&tool.call),
        );
        let same = |field: &str| item[field] == tool.item[field];
        let is_told = is_new
            || has_ended
            || tool.updates.is_multiple_of(10)
            || !["status", "title", "output", "diffStr"]
                .into_iter()
                .all(same);
        if is_told {
            let about = about_node(&self.run, &node["id"]);
            facts.push(self.fact("node.updated", &about, node, at));
            facts.push(self.fact("turn-item.updated", &about, item.clone(), at));
            tool.item = item;
        }
        self.tools.insert(native, tool);
        facts
    }

    /// The agent's list of what it is going to do, with how long each took.
    fn plan(&mut self, instance: &str, entries: &Value, at: &str) -> Vec<Fact> {
        let native = format!("{}:plan:legacy", self.native);
        let scoped = ids::scoped(instance, &native);
        let is_new = self.todo.is_none();
        let known = self.todo.take();
        let thread = thread::text(&self.run["threadId"]);
        let (node, id, before) = match known {
            Some(todo) => (todo.node, todo.id, todo.steps),
            None => (
                self.node(
                    &ids::of_item("node", DRIVER, &scoped),
                    "todo_list",
                    reference(&native, "weak"),
                    at,
                ),
                ids::plan(thread, DRIVER, thread::text(&self.run["id"])),
                Vec::new(),
            ),
        };
        let mut steps = Vec::new();
        let mut shown = Vec::new();
        for (place, entry) in entries.as_array().into_iter().flatten().enumerate() {
            let status = match thread::text(&entry["status"]) {
                "in_progress" => "running",
                "completed" => "completed",
                _ => "pending",
            };
            let step = json!({
                "id": format!("acp-step-{}", place + 1),
                "text": entry["content"],
                "status": status,
            });
            shown.push(step.clone());
            steps.push(timed(step, before.get(place), at));
        }
        let is_done = !steps.is_empty() && steps.iter().all(|step| step["status"] == "completed");
        let (status, ended) = match is_done {
            true => ("completed", json!(at)),
            false => ("running", Value::Null),
        };
        let node = with(&node, json!({ "status": status, "completedAt": ended }));
        let about = about_node(&self.run, &node["id"]);
        let plan = json!({
            "id": id,
            "threadId": self.run["threadId"],
            "runId": self.run["id"],
            "nodeId": node["id"],
            "status": if is_done { "completed" } else { "active" },
            "kind": "todo_list",
            "steps": steps,
            "reportedByRunId": self.run["id"],
        });
        let fields = json!({ "type": "todo_list", "planId": id, "steps": shown });
        let item = self.item(
            &ids::of_item("turn-item", DRIVER, &scoped),
            &node,
            status,
            at,
            fields,
        );
        let mut facts = Vec::new();
        if is_new || is_done {
            facts.push(self.fact("node.updated", &about, node.clone(), at));
        }
        facts.push(self.fact("plan.updated", &about, plan, at));
        facts.push(self.fact("turn-item.updated", &about, item, at));
        self.todo = Some(Todo { node, id, steps });
        facts
    }
}

/// A step with when it reached its state, or how long it took.
fn timed(mut step: Value, before: Option<&Value>, at: &str) -> Value {
    let before = before.filter(|before| before["text"] == step["text"]);
    let anchor = before.map(|before| &before["durationAnchorAt"]);
    if step["status"] != "completed" {
        let is_same = before.is_some_and(|before| before["status"] == step["status"]);
        step["durationAnchorAt"] = match (is_same, anchor) {
            (true, Some(anchor)) if !anchor.is_null() => anchor.clone(),
            _ => at.into(),
        };
        return step;
    }
    let Some(before) = before else {
        return step;
    };
    if before["status"] == "completed" {
        if !before["durationMs"].is_null() {
            step["durationMs"] = before["durationMs"].clone();
        }
    } else if before["status"] == "running"
        && let Some(since) = anchor
            .and_then(Value::as_str)
            .and_then(crate::auth::from_iso)
        && let Some(now) = crate::auth::from_iso(at)
    {
        step["durationMs"] = (now - since).max(0).into();
    }
    step
}
