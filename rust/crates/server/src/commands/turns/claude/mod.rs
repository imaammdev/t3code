//! Claude Code at work for one thread.
//!
//! The program stays open between turns and is opened again, with the same
//! conversation, when it was let go or has to be started differently.

mod failures;
mod launch;
mod tools;
mod turn;
mod usage;

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;

use super::finish::{self, End};
use super::opening::Opening;
use super::session::Order;
use super::state;
use super::streaming::Filter;
use super::*;
use crate::contract_data::js_trim;
use crate::providers::abilities;
use crate::providers::claude::catalog::{Catalog, Choice, compare_versions};
use crate::providers::claude::cli::{Cli, Incoming};
use crate::providers::claude::{DATA, DRIVER, Setup, setup_of, transcript};
use launch::{Launch, Policy};
use turn::{Said, Scene, Steer, Turn, reference};
use usage::Ledger;

/// How long the program may take to open a conversation.
const OPENING: Duration = Duration::from_secs(60);
/// How long it may take to answer a call.
const ANSWERING: Duration = Duration::from_secs(10);
/// From this version on it remembers what a conversation used before.
const KEEPS_LEDGER: &str = "2.1.280";

const PLAN_TAKEN: &str = "The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.";
const NO_TURN: &str = "Claude V2 adapter has no active turn for this tool request.";
const UNSAFE_REMOVAL: &str = "Claude Code's removal safety check denied this command; the user did not reject it. The command did not run. Do not bypass the check by splitting the removal, putting it in a script, or using another tool or shell. If the warning below supplies a safe rewrite, use it and let the same check evaluate it. Otherwise continue the rest of the task without the removal and tell the user what you needed to delete and why. Warning: ";

/// The colours a terminal would show a reason in.
static ESCAPES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("\x1b(?:\\[[0-9;?]*[ -/]*[@-~]|\\][^\x07]*\x07|.)").expect("a valid pattern")
});
static REMOVAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^Dangerous rm(?:dir)?\b|\bdangerous removal\b").expect("a valid pattern")
});

struct Live {
    cli: Cli,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    setup: Setup,
    policy: Policy,
    /// The mode it is in by now.
    mode: String,
    choice: Choice,
    title: Value,
}

pub struct Actor {
    commands: Arc<Commands>,
    id: String,
    instance: String,
    live: Option<Live>,
    /// The program's name for the conversation.
    native: String,
    /// The session as it is written.
    record: Value,
    /// What the conversation used so far, and how much its models hold.
    ledger: Option<Ledger>,
    window: Option<u64>,
    version: String,
    turn: Option<Turn>,
    idle_by: Option<Instant>,
}

enum Next {
    Order(Option<Order>),
    Claude(Option<Incoming>),
    Due,
}

/// What a turn needs of the thread before it is under way.
struct Opened {
    run: Value,
    context: String,
    delivered: Vec<Value>,
}

fn said(text: &str) -> Value {
    json!({ "driver": DRIVER, "providerInstanceId": text })
}

impl Actor {
    pub fn start(
        commands: Arc<Commands>,
        id: String,
        instance: String,
    ) -> mpsc::UnboundedSender<Order> {
        let (orders, received) = mpsc::unbounded_channel();
        let actor = Self {
            commands,
            id,
            instance,
            live: None,
            native: String::new(),
            record: Value::Null,
            ledger: None,
            window: None,
            version: String::new(),
            turn: None,
            idle_by: None,
        };
        tokio::spawn(actor.work(received));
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
                    match &mut self.live {
                        Some(live) => live.incoming.recv().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    incoming = incoming => Next::Claude(incoming),
                    order = orders.recv() => Next::Order(order),
                    () = sleep => Next::Due,
                }
            };
            match next {
                Next::Order(None) => return,
                Next::Order(Some(Order::Stop { done })) => {
                    let _ = done.send(self.stop().await);
                    return;
                }
                Next::Order(Some(Order::Start { run, done, .. })) => {
                    let _ = done.send(self.begin(&run).await);
                }
                Next::Order(Some(Order::Interrupt { turn, over, done })) => {
                    self.interrupt(&turn, over);
                    let _ = done.send(Ok(()));
                }
                Next::Order(Some(Order::Respond { request, done })) => {
                    let _ = done.send(self.respond(&request));
                }
                Next::Order(Some(Order::Steer { request, done })) => {
                    let _ = done.send(self.steer(&request).await);
                }
                Next::Claude(Some(incoming)) => self.hear(incoming).await,
                Next::Claude(None) => self.ended(None, "").await,
                Next::Due if self.turn.is_none() => {
                    if let Err(reason) = self.stop().await {
                        eprintln!("letting an idle agent go: {reason}");
                    }
                    return;
                }
                Next::Due => self.due().await,
            }
        }
    }

    /// Ends the program, and what it was doing.
    async fn stop(&mut self) -> Result<(), String> {
        self.commands.turns.sessions().remove(&self.id);
        self.live = None;
        self.end_turn(End::of("interrupted")).await;
        let (commands, id) = (self.commands.clone(), self.id.clone());
        tokio::task::spawn_blocking(move || commands.end_session(&id))
            .await
            .unwrap_or_else(|panic| Err(panic.to_string()))
    }

    // ---- Writing

    async fn write(&self, facts: Vec<Fact>) -> bool {
        match &self.turn {
            Some(turn) => self.commands.write_turn(&turn.run, facts).await,
            None => true,
        }
    }

    async fn tell(&mut self, facts: Vec<Fact>) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let now = now_millis();
        let facts = (facts.into_iter())
            .filter_map(|fact| turn.filter.pass(fact, now))
            .collect();
        self.write(facts).await;
    }

    /// The session, with what it is doing until it can take a message.
    fn session_fact(&self, thread: &str, phase: Option<&str>, at: &str) -> Fact {
        let mut record = with(&self.record, json!({ "updatedAt": at }));
        if let Some(phase) = phase {
            record["startupPhase"] = phase.into();
        }
        fact(
            "provider-session.updated",
            thread,
            said(&self.instance),
            record,
            at,
        )
    }

    async fn phase(&self, run: &Value, phase: Option<&str>) -> bool {
        let at = to_iso(now_millis());
        let fact = self.session_fact(thread::text(&run["threadId"]), phase, &at);
        self.commands.write_turn(run, vec![fact]).await
    }

    async fn due(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if turn.stop_by.is_some_and(|at| at <= Instant::now()) {
            // It did not stop by itself, so it is ended and opened again later.
            self.live = None;
            self.end_turn(End::of("interrupted")).await;
            return;
        }
        let facts = turn.filter.take_due(now_millis());
        self.write(facts).await;
    }

    async fn end_turn(&mut self, end: End) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let (facts, end) = turn.cut_short(end, &to_iso(now_millis()));
        self.settle(facts, end).await;
    }

    async fn settle(&mut self, facts: Vec<Fact>, end: End) {
        self.tell(facts).await;
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        // Without a last count the next one cannot be told from this turn's.
        self.ledger = turn.now.take();
        self.window = turn.window.or(self.window);
        let over = turn.over.take();
        if turn.stop_by.is_some() {
            self.live = None;
        }
        if self.live.is_none() {
            self.phase(&turn.run, Some("launch")).await;
        }
        let minutes = ledger::DATA.idle_minutes.resumable;
        self.idle_by = Some(Instant::now() + Duration::from_secs(minutes * 60));
        self.commands.write_end(&turn.run, end).await;
        drop(over);
        if turn.stop_by.is_none() {
            for item in turn.unread {
                let model = &turn.run["modelSelection"];
                if let Err(reason) = self.commands.send_again(&item, model).await {
                    eprintln!("a message nobody read was not sent again: {reason}");
                }
            }
        }
    }

    // ---- Starting

    fn catalog(&self, setup: &Setup) -> Catalog {
        Catalog::new(&setup.custom_models)
    }

    /// `provider-turn.start`.
    async fn begin(&mut self, run: &str) -> Result<(), String> {
        let Some(opening) = self.commands.opening(run).await? else {
            return Ok(());
        };
        let run = opening.run.clone();
        let cwd = thread::text(&opening.scope["cwd"]).to_owned();
        let setup = setup_of(&self.commands.settings(), &self.instance);
        let Some(setup) = setup.filter(Setup::is_installed) else {
            let message = "The provider for this thread is disabled or cannot run here.";
            return self.commands.give_up(run, message.to_owned()).await;
        };
        if !Path::new(&cwd).is_dir() {
            let message = format!("{}{cwd}", ledger::DATA.missing_folder.message);
            return self.commands.give_up(run, message).await;
        }
        let known = opening.provider_thread["nativeThreadRef"]["nativeId"].as_str();
        let is_lost = match known {
            Some(known) => self.is_lost(known, &setup, &cwd, &run).await?,
            None => false,
        };
        let resumes = known.is_some() && opening.turns > 0 && !is_lost;
        let native = match known {
            Some(known) if resumes => known.to_owned(),
            _ => Uuid::new_v4().to_string(),
        };
        if native != self.native {
            self.live = None;
            self.native = native;
            (self.ledger, self.window) = (None, None);
        }
        let catalog = self.catalog(&setup);
        let choice = catalog.compile(&run["modelSelection"]);
        let policy = Policy::of(&opening.thread, &setup.launch_args);
        let can_stay = self.live.as_ref().is_some_and(|live| {
            live.setup == setup
                && live.policy == policy
                && (live.choice == choice
                    || (launch::can_switch(&live.choice, &choice)
                        && (live.choice.model == choice.model || live.mode == policy.mode)))
        });
        if !can_stay {
            self.live = None;
        }
        let text = self.commands.words_of(&run).await?;
        let window = catalog
            .context_window(&run["modelSelection"])
            .or(self.window);
        let Some(opened) = self.opened(&opening, &cwd, &text, window, is_lost).await? else {
            return Ok(());
        };
        let run = opened.run;
        let ready = match self.live.is_some() {
            true => self.switch(&opening, &choice, &policy).await,
            false => Err(String::new()),
        };
        if ready.is_err() {
            self.live = None;
            if resumes {
                self.phase(&run, Some("resume")).await;
            }
            let files = self.commands.state_dir.join("attachments");
            let (files, native) = (files.to_string_lossy().into_owned(), self.native.clone());
            let launch = Launch {
                setup: &setup,
                policy: &policy,
                choice: &choice,
                cwd: &cwd,
                attachments: &files,
                native: &native,
                resumes,
            };
            match self.open(&launch, &opening).await {
                Ok(live) => self.live = Some(live),
                Err(failure) => {
                    if resumes && failures::is_lost(&failure) {
                        self.commands.turns.lost().insert(native);
                    }
                    self.phase(&run, Some("launch")).await;
                    self.idle_by = Some(Instant::now() + OPENING);
                    let mut end = End::of("failed");
                    end.failure = Some(failure);
                    self.commands.write_end(&run, end).await;
                    return Ok(());
                }
            }
            self.phase(&run, None).await;
        }
        let prompt = Uuid::new_v4().to_string();
        let words = handoff::prompt(&opened.context, &launch::worded(&text, None));
        let words = launch::worded(&words, choice.prompt_effort.as_deref());
        let doc = self
            .under_way(&run, &opening, opened.delivered, &words)
            .await?;
        let Some(doc) = doc else {
            // It was stopped meanwhile, and the program was asked nothing yet.
            self.idle_by = Some(Instant::now() + OPENING);
            return Ok(());
        };
        let mode = self
            .commands
            .settings()
            .get("responseStreamingMode")
            .clone();
        let mut turn = Turn::new(run, doc, prompt.clone(), Filter::new(&mode));
        turn.window = window;
        turn.before = self.ledger.clone();
        self.turn = Some(turn);
        if let Some(live) = &self.live {
            live.cli.send(json!({
                "type": "user",
                "message": { "role": "user", "content": words },
                "parent_tool_use_id": null,
                "uuid": prompt,
            }));
        }
        Ok(())
    }

    /// Whether a conversation cannot be gone on with, so that another has to
    /// take its place.
    async fn is_lost(
        &self,
        known: &str,
        setup: &Setup,
        cwd: &str,
        run: &Value,
    ) -> Result<bool, String> {
        let (place, native) = (run["providerThreadId"].clone(), known.to_owned());
        let unsure = self.commands.record_aside(move |connection, _| {
            let unsure = handoff::is_unsure(connection, &place, &native)?;
            Ok((Plan::default(), unsure))
        });
        if unsure.await? || self.commands.turns.lost().contains(known) {
            return Ok(true);
        }
        // What this session had open, the program is asked for.
        if known == self.native {
            return Ok(false);
        }
        let (setup, cwd, known) = (setup.clone(), cwd.to_owned(), known.to_owned());
        tokio::task::spawn_blocking(move || transcript::is_missing(&setup, &cwd, &known))
            .await
            .map_err(|panic| panic.to_string())
    }

    /// Has the open program take up what this turn asks for.
    async fn switch(
        &mut self,
        opening: &Opening,
        choice: &Choice,
        policy: &Policy,
    ) -> Result<(), String> {
        let native = self.native.clone();
        let live = self.live.as_mut().ok_or("The program has ended.")?;
        if live.choice != *choice {
            if live.choice.model != choice.model {
                let request = json!({ "subtype": "set_model", "model": choice.model });
                live.cli.call_within(ANSWERING, request).await?;
            }
            let settings = launch::flag_settings(choice);
            let request = json!({ "subtype": "apply_flag_settings", "settings": settings });
            live.cli.call_within(ANSWERING, request).await?;
            live.choice = choice.clone();
        }
        // Claude stays in plan mode when its plan is not taken up there.
        if live.mode == "plan" && policy.mode != "plan" {
            let ask = |mode: &str| json!({ "subtype": "set_permission_mode", "mode": mode });
            let asked = live.cli.call_within(ANSWERING, ask(&policy.mode)).await;
            live.mode = match asked {
                Ok(_) => policy.mode.clone(),
                Err(_) if policy.mode == "bypassPermissions" => {
                    live.cli.call_within(ANSWERING, ask("default")).await?;
                    "default".to_owned()
                }
                Err(reason) => return Err(reason),
            };
        }
        let title = &opening.thread["title"];
        if live.title != *title {
            live.title = title.clone();
            live.cli.tell(json!({
                "subtype": "rename_session", "title": title, "source": "host",
                "session_id": native,
            }));
        }
        Ok(())
    }

    async fn open(&mut self, launch: &Launch<'_>, opening: &Opening) -> Result<Live, Value> {
        let thread = thread::text(&opening.run["threadId"]);
        let cwd = Path::new(launch.cwd);
        let started = Cli::start(launch.setup, &launch.args(), &launch.env(thread), cwd);
        let (cli, mut incoming) = started.map_err(|error| {
            let message = format!("Claude Code could not be started: {error}");
            End::failed("transport_error", &message)
                .failure
                .unwrap_or_default()
        })?;
        let title = opening.thread["title"].clone();
        let hello = cli.call_within(OPENING, launch.hello(&title)).await;
        if let Err(reason) = hello {
            // What it said before it ended tells more than that it did.
            let mut told = None;
            while let Ok(Some(heard)) =
                tokio::time::timeout(Duration::from_secs(1), incoming.recv()).await
            {
                match heard {
                    Incoming::Ended { code, complaint } => {
                        told = told.or_else(|| Some(failures::of_exit(code, &complaint)));
                        break;
                    }
                    Incoming::Message(message) if message["type"] == "result" => {
                        told = Some(failures::of_result(&message));
                    }
                    _ => {}
                }
            }
            return Err(told.unwrap_or_else(|| {
                End::failed("provider_error", &reason)
                    .failure
                    .unwrap_or_default()
            }));
        }
        let keeps = compare_versions(&self.version, KEEPS_LEDGER).is_ge();
        self.ledger = match launch.resumes {
            false => Some(Ledger::new()),
            true => self.ledger.take().filter(|_| keeps),
        };
        Ok(Live {
            cli,
            incoming,
            setup: launch.setup.clone(),
            mode: launch.policy.mode.clone(),
            policy: launch.policy.clone(),
            choice: launch.choice.clone(),
            title,
        })
    }

    /// Says that the run is under way, unless it was interrupted before.
    async fn opened(
        &mut self,
        opening: &Opening,
        cwd: &str,
        text: &str,
        window: Option<u64>,
        is_lost: bool,
    ) -> Result<Option<Opened>, String> {
        let at = to_iso(now_millis());
        if self.record.is_null() {
            self.record = json!({
                "id": self.id,
                "driver": DRIVER,
                "providerInstanceId": self.instance,
                "status": "ready",
                "cwd": cwd,
                "model": opening.run["modelSelection"]["model"],
                "capabilities": abilities::ported(&DATA["capabilities"]),
                "createdAt": at,
                "updatedAt": at,
                "lastError": null,
            });
        }
        let (run, app_thread) = (opening.run.clone(), opening.thread.clone());
        let phase = self.live.is_none().then_some("launch");
        let session = self.session_fact(thread::text(&run["threadId"]), phase, &at);
        let (instance, native) = (self.instance.clone(), self.native.clone());
        let (text, window) = (text.to_owned(), window);
        let opened = self.commands.record_aside(move |connection, at| {
            let run_id = thread::text(&run["id"]);
            let found = finish::current(connection, run_id, &run["activeAttemptId"])?;
            let Some(run) = found.filter(|run| run["status"] == "starting") else {
                return Ok((Plan::default(), None));
            };
            let thread_id = thread::text(&run["threadId"]);
            let about = said(&instance);
            let mut facts = Vec::new();
            let mut push = |kind, about: &Value, payload| {
                facts.push(fact(kind, thread_id, about.clone(), payload, at));
            };
            let live = state::live_sessions(connection, thread_id)?;
            if !live.iter().any(|live| live["id"] == session.payload["id"]) {
                push("provider-session.attached", &about, session.payload.clone());
            }
            let mut row = state::get(connection, "provider_threads", &run["providerThreadId"])?;
            let mut recovery = None;
            if is_lost {
                if row["status"] != "error" {
                    let given_up = json!({ "status": "error", "updatedAt": at });
                    push("provider-thread.updated", &about, with(&row, given_up));
                }
                row = without(without(row, "pendingBackgroundTasks"), "goal");
                recovery = handoff::recovery(connection, &run, at)?;
            }
            let about_handoff = json!({ "runId": run["id"], "providerInstanceId": instance });
            if let Some(recovery) = &recovery {
                let (handoff, transfer) = (&recovery.handoff, &recovery.transfer);
                push("context-handoff.updated", &about_handoff, handoff.clone());
                push("context-transfer.updated", &about_handoff, transfer.clone());
            }
            push("provider-session.updated", &about, session.payload);
            let used = used_before(connection, &row, &native, &run, window)?;
            let mut metadata = json!({ "title": app_thread["title"] });
            if let Some(budget) = row["nativeMetadata"].get("claudeAttachmentBudget")
                && row["nativeThreadRef"]["nativeId"] == *native
            {
                metadata["claudeAttachmentBudget"] = budget.clone();
            }
            let active = json!({
                "nativeThreadRef": reference(&native, "strong"),
                "status": "active",
                "lastRunOrdinal": run["ordinal"],
                "contextUsage": used,
                "nativeMetadata": metadata,
                "updatedAt": at,
            });
            push("provider-thread.updated", &about, with(&row, active));
            if let Some(recovery) = &recovery {
                push("turn-item.updated", &about_handoff, recovery.item.clone());
            }
            let running = json!({ "status": "running", "startedAt": at });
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
                "runtimeMode": app_thread["runtimeMode"],
                "interactionMode": app_thread["interactionMode"],
            });
            push("run-attempt.updated", &about_run(&run), attempt);
            let node = state::get(connection, "nodes", &run["rootNodeId"])?;
            push("node.updated", &about_run(&run), with(&node, running));
            let conversation = match is_lost {
                true => handoff::Conversation::New(recovery.as_ref().map(|made| &made.handoff)),
                false => handoff::Conversation::Known,
            };
            let told = handoff::of_run(connection, &run, &native, &text, at, &conversation)?;
            for handoff in told.offered {
                push("context-handoff.updated", &about_handoff, handoff);
            }
            let plan = Plan {
                facts,
                ..Plan::default()
            };
            let opened = Opened {
                run,
                context: told.context,
                delivered: told.delivered,
            };
            Ok((plan, Some(opened)))
        });
        opened.await
    }

    /// Says that the turn has begun. Nothing when its run was stopped.
    async fn under_way(
        &self,
        run: &Value,
        opening: &Opening,
        delivered: Vec<Value>,
        words: &str,
    ) -> Result<Option<Value>, String> {
        let native = format!("turn:{}", thread::text(&run["activeAttemptId"]));
        let bytes = Value::from(words).to_string().len() as u64;
        let (run, ordinal, instance) = (run.clone(), opening.ordinal, self.instance.clone());
        let begun = self.commands.record_aside(move |connection, at| {
            let run_id = thread::text(&run["id"]);
            if finish::current(connection, run_id, &run["activeAttemptId"])?.is_none() {
                return Ok((Plan::default(), None));
            }
            let thread_id = thread::text(&run["threadId"]);
            let about = json!({ "runId": run["id"], "providerInstanceId": instance });
            let mut facts: Vec<Fact> = delivered
                .into_iter()
                .map(|handoff| {
                    fact(
                        "context-handoff.updated",
                        thread_id,
                        about.clone(),
                        handoff,
                        at,
                    )
                })
                .collect();
            let about = about_node(DRIVER, &run, &run["rootNodeId"]);
            let turn = json!({
                "id": ids::provider_turn(DRIVER, &native),
                "providerThreadId": run["providerThreadId"],
                "nodeId": run["rootNodeId"],
                "runAttemptId": run["activeAttemptId"],
                "nativeTurnRef": reference(&native, "weak"),
                "ordinal": ordinal,
                "status": "running",
                "startedAt": at,
                "completedAt": null,
            });
            let kind = "provider-turn.updated";
            facts.push(fact(kind, thread_id, about.clone(), turn.clone(), at));
            let row = state::get(connection, "provider_threads", &run["providerThreadId"])?;
            let row = spent(&row, bytes, at);
            facts.push(fact("provider-thread.updated", thread_id, about, row, at));
            let plan = Plan {
                facts,
                ..Plan::default()
            };
            Ok((plan, Some(turn)))
        });
        begun.await
    }

    // ---- While a turn is under way

    /// `provider-turn.interrupt`. A turn that ended meanwhile needs none.
    fn interrupt(&mut self, turn_id: &str, over: Option<oneshot::Sender<()>>) {
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == turn_id) else {
            return;
        };
        turn.stop_by = Some(Instant::now() + ANSWERING);
        turn.over = over.or(turn.over.take());
        turn.asked.clear();
        if let Some(live) = &self.live {
            live.cli.tell(json!({ "subtype": "interrupt" }));
        }
    }

    /// `provider-turn.steer`. A turn that ended meanwhile leaves the message
    /// to the next one.
    async fn steer(&mut self, request: &Value) -> Result<(), String> {
        let text = self
            .commands
            .message_text(request["messageId"].clone())
            .await?;
        let item = ids::message_item(thread::text(&request["messageId"]));
        let item = self.commands.record_aside(move |connection, _| {
            Ok((
                Plan::default(),
                state::find(connection, "turn_items", &item.into())?,
            ))
        });
        let item = item.await?;
        let is_open =
            |turn: &&mut Turn| request["providerTurnId"] == *turn.id && turn.stop_by.is_none();
        let (Some(live), Some(turn)) = (&mut self.live, self.turn.as_mut().filter(is_open)) else {
            return self.commands.unread(request).await;
        };
        let catalog = Catalog::new(&live.setup.custom_models);
        let choice = catalog.compile(&request["modelSelection"]);
        if live.choice != choice && launch::can_switch(&live.choice, &choice) {
            if live.choice.model != choice.model {
                live.cli
                    .tell(json!({ "subtype": "set_model", "model": choice.model }));
            }
            let settings = launch::flag_settings(&choice);
            live.cli
                .tell(json!({ "subtype": "apply_flag_settings", "settings": settings }));
            live.choice = choice.clone();
        }
        let words = launch::worded(&text, choice.prompt_effort.as_deref());
        let uuid = Uuid::new_v4().to_string();
        let mut message = json!({
            "type": "user",
            "message": { "role": "user", "content": words },
            "parent_tool_use_id": null,
            "priority": "next",
        });
        if handoff::is_command(&words) {
            message["client_composed"] = true.into();
        }
        message["uuid"] = uuid.as_str().into();
        live.cli.send(message);
        turn.steers.push(Steer {
            uuid,
            item: item.unwrap_or_default(),
            is_read: false,
        });
        let bytes = Value::from(words).to_string().len() as u64;
        self.grow(move |row, at| spent(row, bytes, at)).await;
        Ok(())
    }

    /// Keeps count of what the conversation holds.
    async fn grow(&self, change: impl FnOnce(&Value, &str) -> Value + Send + 'static) {
        let Some(turn) = &self.turn else {
            return;
        };
        let run = turn.run.clone();
        let grown = self.commands.record_aside(move |connection, at| {
            let row = state::get(connection, "provider_threads", &run["providerThreadId"])?;
            let about = about_node(DRIVER, &run, &run["rootNodeId"]);
            let thread = thread::text(&run["threadId"]);
            let fact = fact(
                "provider-thread.updated",
                thread,
                about,
                change(&row, at),
                at,
            );
            let plan = Plan {
                facts: vec![fact],
                ..Plan::default()
            };
            Ok((plan, ()))
        });
        if let Err(reason) = grown.await {
            eprintln!("what an agent did was not saved: {reason}");
        }
    }

    /// `runtime-request.respond`.
    fn respond(&mut self, request: &Value) -> Result<(), String> {
        let id = thread::text(&request["requestId"]);
        let none = || format!("Nothing waits for an answer to {id}.");
        let (Some(live), Some(turn)) = (&self.live, &mut self.turn) else {
            return Err(none());
        };
        let asked = turn.asked.remove(id).ok_or_else(none)?;
        live.cli
            .answer(&asked.call, answer(&asked.request, request));
        Ok(())
    }

    /// The program is gone.
    async fn ended(&mut self, code: Option<i32>, complaint: &str) {
        self.live = None;
        let Some(turn) = &self.turn else {
            return;
        };
        let end = match turn.stop_by.is_some() {
            true => End::of("interrupted"),
            false => End {
                failure: Some(failures::of_exit(code, complaint)),
                ..End::of("failed")
            },
        };
        self.end_turn(end).await;
    }

    async fn hear(&mut self, incoming: Incoming) {
        let at = to_iso(now_millis());
        match incoming {
            Incoming::Ended { code, complaint } => self.ended(code, &complaint).await,
            Incoming::Ask { id, request } => self.asked(&id, &request).await,
            Incoming::Dropped { id } => {
                if let Some(turn) = &mut self.turn {
                    let facts = turn.dropped(&id, &at);
                    self.tell(facts).await;
                }
            }
            Incoming::Message(message) => {
                self.learn(&message).await;
                let cut = &message["compact_metadata"];
                if message["subtype"] == "compact_boundary" {
                    let keeps_some = cut.get("preserved_segment").is_some()
                        || cut.get("preserved_messages").is_some();
                    self.grow(move |row, at| match keeps_some {
                        true => spent(row, 0, at),
                        false => emptied(row, at),
                    })
                    .await;
                }
                let Some(live) = &self.live else {
                    return;
                };
                let catalog = self.catalog(&live.setup);
                let scene = Scene {
                    catalog: &catalog,
                    compact_at: live
                        .setup
                        .compact_at
                        .as_ref()
                        .and_then(|at| at.parse().ok()),
                };
                let Some(turn) = &mut self.turn else {
                    return;
                };
                match turn.hear(&message, &scene, &at) {
                    Said::Facts(facts) => self.tell(facts).await,
                    Said::End(facts, end) => self.settle(facts, *end).await,
                }
            }
        }
    }

    /// What the program says of itself.
    async fn learn(&mut self, message: &Value) {
        if message["type"] != "system" {
            return;
        }
        if let (Some(mode), Some(live)) = (message["permissionMode"].as_str(), &mut self.live) {
            live.mode = mode.to_owned();
        }
        if message["subtype"] != "init" {
            return;
        }
        if let Some(version) = message["claude_code_version"].as_str() {
            self.version = version.to_owned();
        }
        let Some(native) = message["session_id"]
            .as_str()
            .filter(|id| *id != self.native)
        else {
            return;
        };
        self.native = native.to_owned();
        let (Some(turn), native) = (&self.turn, native.to_owned()) else {
            return;
        };
        let run = turn.run.clone();
        let renamed = self.commands.record_aside(move |connection, at| {
            let row = state::get(connection, "provider_threads", &run["providerThreadId"])?;
            let about = about_node(DRIVER, &run, &run["rootNodeId"]);
            let fields = json!({
                "nativeThreadRef": reference(&native, "strong"), "updatedAt": at,
            });
            let thread = thread::text(&run["threadId"]);
            let fact = fact(
                "provider-thread.updated",
                thread,
                about,
                with(&row, fields),
                at,
            );
            let plan = Plan {
                facts: vec![fact],
                ..Plan::default()
            };
            Ok((plan, ()))
        });
        if let Err(reason) = renamed.await {
            eprintln!("what an agent did was not saved: {reason}");
        }
    }

    /// Something the program asks for.
    async fn asked(&mut self, call: &str, request: &Value) {
        let Some(live) = &self.live else {
            return;
        };
        match thread::text(&request["subtype"]) {
            "can_use_tool" => self.may_use(call, request).await,
            "hook_callback" => live.cli.answer(call, json!({})),
            "elicitation" => live.cli.answer(call, json!({ "action": "cancel" })),
            "request_user_dialog" => live.cli.answer(
                call,
                match request["dialog_kind"] == "resume_return" {
                    true => json!({ "behavior": "completed", "result": "continue" }),
                    false => json!({ "behavior": "cancelled" }),
                },
            ),
            kind => {
                let error = format!("Unsupported control request subtype: {kind}");
                live.cli.refuse(call, &error);
            }
        }
    }

    async fn may_use(&mut self, call: &str, request: &Value) {
        let at = to_iso(now_millis());
        let Some(live) = &self.live else {
            return;
        };
        let (tool, input) = (thread::text(&request["tool_name"]), &request["input"]);
        let deny = |message: &str| {
            json!({
                "behavior": "deny", "message": message, "toolUseID": request["tool_use_id"],
            })
        };
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.stop_by.is_none()) else {
            live.cli.answer(call, deny(NO_TURN));
            return;
        };
        let mut facts = turn.asks_about(request, &at);
        if tool == "AskUserQuestion" {
            let shown = json!({ "questions": tools::questions(input) });
            facts.extend(turn.ask(call, &self.id, request, ("user_input", shown), &at));
            self.tell(facts).await;
            return;
        }
        if tool == "ExitPlanMode" {
            let plan = js_trim(thread::text(&input["plan"]));
            if !plan.is_empty() {
                let id = thread::text(&request["tool_use_id"]);
                facts.extend(turn.propose(id, plan, &at));
            }
            live.cli.answer(call, deny(PLAN_TAKEN));
            self.tell(facts).await;
            return;
        }
        let is_bypass = live.policy.mode == "bypassPermissions";
        let reason = ESCAPES.replace_all(thread::text(&request["decision_reason"]), "");
        let reason = js_trim(&reason).to_owned();
        let has_rule = !request["matched_ask_rule"].is_null();
        let is_removal = REMOVAL.is_match(&reason)
            || reason == "This shell -c script runs rm and could not be checked"
            || reason == "A permission rule denies a command in this shell -c script";
        if tool == "Bash" && is_bypass && !has_rule && is_removal {
            live.cli
                .answer(call, deny(&format!("{UNSAFE_REMOVAL}{reason}")));
            self.tell(facts).await;
            return;
        }
        let words = ["title", "description", "decision_reason"];
        let prompt = tools::first(input, &["command"])
            .and_then(|_| input["command"].as_str().map(str::to_owned))
            .or_else(|| {
                words
                    .iter()
                    .find_map(|word| request[*word].as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| tools::Call::new(tool, input.clone()).summary());
        let kind = tools::kinds(tool).1;
        let mut shown = json!({ "requestKind": kind, "prompt": prompt });
        if !reason.is_empty() && reason != prompt {
            shown["reason"] = reason.into();
        }
        if is_bypass {
            shown["fullAccessOverride"] = if has_rule {
                "ask_rule"
            } else {
                "provider_check"
            }
            .into();
        }
        if request["suppress_always_allow_rule"] == true {
            shown["options"] = json!([
                { "decision": "decline", "label": "Decline" },
                { "decision": "accept", "label": "Approve" },
            ]);
        }
        facts.extend(turn.ask(call, &self.id, request, (kind, shown), &at));
        self.tell(facts).await;
    }
}

impl Commands {
    /// Gives a message for a turn that has ended a turn of its own.
    pub(super) async fn unread(self: &Arc<Self>, request: &Value) -> Result<(), String> {
        let id = ids::message_item(thread::text(&request["messageId"]));
        let item = self.record_aside(move |connection, _| {
            let item = state::find(connection, "turn_items", &id.into())?;
            Ok((
                Plan::default(),
                item.filter(|item| item["status"] == "pending"),
            ))
        });
        match item.await? {
            Some(item) => self.send_again(&item, &request["modelSelection"]).await,
            None => Ok(()),
        }
    }

    async fn send_again(self: &Arc<Self>, item: &Value, model: &Value) -> Result<(), String> {
        let (run, message) = (
            thread::text(&item["runId"]),
            thread::text(&item["messageId"]),
        );
        let payload = json!({
            "type": "message.dispatch",
            "commandId": format!("command:unread-steer:{run}:{message}"),
            "threadId": item["threadId"],
            "messageId": message,
            "modelSelection": model,
            "text": item["text"],
            "attachments": [],
            "dispatchMode": { "type": "queue_after_active" },
            "createdBy": item["createdBy"],
            "creationSource": item["creationSource"],
        });
        self.aside(move |commands| match commands.dispatch(&payload) {
            Ok(_) => Ok(()),
            Err(failure) => Err(format!("{failure:?}")),
        })
        .await
    }
}

/// A conversation with more sent in it.
fn spent(row: &Value, bytes: u64, at: &str) -> Value {
    let mut metadata = row["nativeMetadata"].clone();
    let before = &metadata["claudeAttachmentBudget"];
    let count = |name: &str| before[name].as_u64().unwrap_or_default();
    metadata["claudeAttachmentBudget"] = json!({
        "bytesUsed": count("bytesUsed") + bytes, "pagesUsed": count("pagesUsed"),
    });
    let mut row = with(row, json!({ "nativeMetadata": metadata, "updatedAt": at }));
    for (name, default) in [("pendingBackgroundTasks", json!([])), ("goal", Value::Null)] {
        if row.get(name).is_none() {
            row[name] = default;
        }
    }
    row
}

/// A conversation that was cut down to a summary.
fn emptied(row: &Value, at: &str) -> Value {
    let mut row = row.clone();
    row["nativeMetadata"]["claudeAttachmentBudget"] = json!({ "bytesUsed": 0, "pagesUsed": 0 });
    spent(&row, 0, at)
}

/// How full the conversation was after its last turn.
fn used_before(
    connection: &Connection,
    row: &Value,
    native: &str,
    run: &Value,
    window: Option<u64>,
) -> Result<Value, Refusal> {
    if row["nativeThreadRef"]["nativeId"] != *native {
        return Ok(Value::Null);
    }
    let thread = thread::text(&run["threadId"]);
    let turns = state::of_thread(connection, "provider_turns", thread, "ORDER BY ordinal")?;
    let last = (turns.iter())
        .filter(|turn| turn["providerThreadId"] == row["id"] && turn["tokenUsage"].is_object())
        .max_by(|one, other| {
            let at = |turn: &Value| thread::text(&turn["tokenUsage"]["updatedAt"]).to_owned();
            at(one).cmp(&at(other))
        });
    let Some(last) = last else {
        return Ok(Value::Null);
    };
    let attempt = state::find(connection, "run_attempts", &last["runAttemptId"])?;
    let before = match attempt {
        Some(attempt) => state::find(connection, "runs", &attempt["runId"])?,
        None => None,
    };
    let is_same = before.is_some_and(|before| before["modelSelection"] == run["modelSelection"]);
    let held = match is_same {
        true => last["tokenUsage"]["maxTokens"].as_u64(),
        false => window,
    };
    let mut used = json!({ "usedTokens": last["tokenUsage"]["usedTokens"] });
    if let Some(held) = held.filter(|held| *held > 0) {
        used["maxTokens"] = held.into();
    }
    Ok(used)
}

/// What the program is told of the user's answer.
fn answer(request: &Value, given: &Value) -> Value {
    let (id, input) = (&request["tool_use_id"], &request["input"]);
    let decision = given["decision"].as_str();
    if request["tool_name"] == "AskUserQuestion" {
        let answers = match decision {
            None | Some("accept" | "acceptForSession") => tools::answers(&given["answers"]),
            _ => json!({}),
        };
        return json!({
            "behavior": "allow",
            "updatedInput": { "questions": input["questions"], "answers": answers },
            "toolUseID": id,
        });
    }
    let for_session = decision == Some("acceptForSession");
    if for_session || decision == Some("accept") {
        let mut told = json!({
            "behavior": "allow",
            "updatedInput": input,
            "toolUseID": id,
            "decisionClassification": if for_session { "user_permanent" } else { "user_temporary" },
        });
        if for_session {
            let offered = request["permission_suggestions"].as_array();
            let granted = match offered.filter(|offered| !offered.is_empty()) {
                Some(offered) => offered
                    .iter()
                    .map(|rule| with(rule, json!({ "destination": "session" })))
                    .collect(),
                None => vec![json!({
                    "type": "addRules",
                    "rules": [{ "toolName": request["tool_name"] }],
                    "behavior": "allow",
                    "destination": "session",
                })],
            };
            told["updatedPermissions"] = granted.into();
        }
        return told;
    }
    let declines = decision == Some("decline");
    let said = given["feedback"]
        .as_str()
        .map(js_trim)
        .filter(|said| !said.is_empty());
    let message = match said {
        Some(said) if declines => format!("The user declined this tool call and said:\n{said}"),
        _ if declines => "User declined tool execution.".to_owned(),
        _ => "User cancelled tool execution.".to_owned(),
    };
    let mut told = json!({
        "behavior": "deny",
        "message": message,
        "toolUseID": id,
        "decisionClassification": "user_reject",
    });
    if !declines {
        told["interrupt"] = true.into();
    }
    told
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_told_as_the_program_takes_them() {
        let request = json!({
            "tool_name": "Bash", "tool_use_id": "t", "input": { "command": "ls" },
            "permission_suggestions": [{ "type": "setMode", "destination": "projectSettings" }],
        });
        let told = answer(&request, &json!({ "decision": "acceptForSession" }));
        let granted = json!([{ "type": "setMode", "destination": "session" }]);
        assert_eq!(told["updatedPermissions"], granted);
        let told = answer(
            &request,
            &json!({ "decision": "decline", "feedback": " no " }),
        );
        assert_eq!(
            told["message"],
            "The user declined this tool call and said:\nno"
        );
        assert!(told.get("interrupt").is_none());
        let told = answer(&request, &json!({ "decision": "cancel" }));
        assert_eq!(told["interrupt"], true);
    }
}
