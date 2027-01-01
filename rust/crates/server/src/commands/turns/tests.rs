//! Whole turns, with a shell script as the agent.

use super::*;
use crate::shell::tests::State;

/// Answers as an agent does. Asked to "wait", it asks whether it may first;
/// asked to "crash", it ends, and asked for a "question", it puts one.
const AGENT: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":'"$1"'}}'; }
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      say '{"jsonrpc":"2.0","id":'"$id"',"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}' ;;
    *'"method":"session/new"'*|*'"method":"session/load"'*)
      say '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s","models":{"currentModelId":"m","availableModels":[{"modelId":"m","name":"M"}]}}}' ;;
    *'"method":"session/prompt"'*crash*)
      exit 3 ;;
    *'"method":"session/prompt"'*)
      prompt=$id
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello"}}'
      kind=execute
      case "$line" in *read*) kind=read ;; *edit*) kind=edit ;; esac
      case "$line" in
        *question*)
          say '{"jsonrpc":"2.0","id":900,"method":"elicitation/create","params":{"sessionId":"s","mode":"form","message":"Which?","requestedSchema":{"type":"object","properties":{"colour":{"type":"string","enum":["red","blue"]}}}}}' ;;
        *wait*)
          say '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"t","kind":"'"$kind"'","rawInput":{"command":"ls"}},"options":[{"optionId":"yes","kind":"allow_once","name":"Yes"}]}}' ;;
        *)
          say '{"jsonrpc":"2.0","id":'"$prompt"',"result":{"stopReason":"end_turn"}}' ;;
      esac ;;
    *'"optionId":"yes"'*|*'"action":"accept"'*)
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":" again"}}'
      say '{"jsonrpc":"2.0","id":'"$prompt"',"result":{"stopReason":"end_turn"}}' ;;
    *'"method":"session/cancel"'*)
      say '{"jsonrpc":"2.0","id":'"$prompt"',"result":{"stopReason":"cancelled"}}' ;;
  esac
done
"#;

/// The same as Claude Code says it.
const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
ask() { say '{"type":"control_request","request_id":"ask","request":{"subtype":"can_use_tool","tool_use_id":"t","tool_name":"'"$1"'","input":'"$2"'}}'; }
over() { say '{"type":"result","subtype":"success","is_error":false,"result":"","session_id":"s","usage":{},"modelUsage":{}}'; }
case "$1" in --version) echo "2.1.300 (Claude Code)"; exit ;; esac
while read -r line; do
  case "$line" in
    *'"type":"control_request"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
      say '{"type":"control_response","response":{"subtype":"success","request_id":"'"$id"'","response":{}}}'
      case "$line" in *'"subtype":"interrupt"'*) over ;; esac ;;
    *'"type":"control_response"'*)
      over ;;
    *'"type":"user"'*question*)
      ask AskUserQuestion '{"questions":[{"question":"Which?","header":"Colour","multiSelect":false,"options":[{"label":"red","description":"red"},{"label":"blue","description":"blue"}]}]}' ;;
    *'"type":"user"'*read*) ask Read '{"file_path":"/a"}' ;;
    *'"type":"user"'*edit*) ask Edit '{"file_path":"/a","old_string":"a","new_string":"b"}' ;;
    *'"type":"user"'*wait*) ask Bash '{"command":"ls"}' ;;
    *'"type":"user"'*) over ;;
  esac
done
"#;

fn chosen(driver: &str) -> Value {
    match driver {
        DRIVER => json!({ "instanceId": "devReplay", "model": "m" }),
        _ => json!({ "instanceId": "claudeAgent", "model": "claude-haiku-4-5" }),
    }
}

struct Scene {
    state: State,
    commands: Arc<Commands>,
    sent: std::cell::Cell<usize>,
}

impl Scene {
    fn new() -> Self {
        Self::of(DRIVER)
    }

    fn of(driver: &str) -> Self {
        let state = State::new();
        let folder = state.directory.path().canonicalize().unwrap();
        // What only the replay agent's own name lets run.
        let script = folder.join("dev-replay-agent.ts");
        std::fs::write(&script, AGENT).unwrap();
        let config = json!({
            "source": "local", "commandPath": "/bin/sh", "commandArgs": [script],
        });
        let replay = json!({ "driver": "acpRegistry", "config": config });
        let program = folder.join("claude");
        std::fs::write(&program, CLAUDE).unwrap();
        let can_run = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, can_run).unwrap();
        let config = json!({ "binaryPath": program, "homePath": folder.join("claude-home") });
        let claude = json!({ "driver": providers::claude::DRIVER, "config": config });
        let instances = json!({ "devReplay": replay, "claudeAgent": claude });
        let settings = json!({ "providerInstances": instances });
        std::fs::write(folder.join("settings.json"), settings.to_string()).unwrap();
        let work = folder.join("work");
        std::fs::create_dir(&work).unwrap();
        let commands = state.commands();
        let project = json!({
            "type": "project.create",
            "commandId": "project",
            "projectId": "p-turns",
            "title": "Turns",
            "workspaceRoot": work,
        });
        commands.mutate_project(&project).unwrap();
        let scene = Self {
            state,
            commands,
            sent: std::cell::Cell::new(0),
        };
        let thread = json!({
            "createdBy": "user",
            "creationSource": "web",
            "projectId": "p-turns",
            "title": "New thread",
            "modelSelection": chosen(driver),
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "branch": null,
            "worktreePath": null,
        });
        scene.send("thread.create", thread).unwrap();
        scene
    }

    /// The workers of a server at work.
    fn work(&self) -> [tokio::task::JoinHandle<()>; 2] {
        let commands = || self.commands.clone();
        [
            tokio::spawn(commands().run_turns_forever()),
            tokio::spawn(commands().clean_up_forever()),
        ]
    }

    fn send(&self, kind: &str, more: Value) -> Result<Value, Failure> {
        let sent = self.sent.get() + 1;
        self.sent.set(sent);
        let about = json!({ "type": kind, "commandId": format!("c{sent}"), "threadId": "t-turns" });
        self.commands.dispatch(&with(&about, more))
    }

    fn say(&self, text: &str) {
        self.tell(text, json!({ "type": "start_immediately" }), json!({}))
            .unwrap();
    }

    fn tell(&self, text: &str, mode: Value, more: Value) -> Result<Value, Failure> {
        let message = json!({
            "createdBy": "user",
            "creationSource": "web",
            "messageId": format!("m-{text}"),
            "text": text,
            "attachments": [],
            "dispatchMode": mode,
            "deliveryIntent": "auto",
        });
        self.send("message.dispatch", with(&message, more))
    }

    fn rows(&self, table: &str) -> Vec<Value> {
        state::of_thread(&self.state.database, table, "t-turns", "ORDER BY rowid").unwrap()
    }

    fn texts(&self) -> Vec<(String, String)> {
        let text = |value: &Value| thread::text(value).to_owned();
        let messages = self.rows("messages");
        messages
            .iter()
            .map(|message| (text(&message["role"]), text(&message["text"])))
            .collect()
    }

    fn statuses(&self) -> Vec<String> {
        let runs = state::runs(&self.state.database, "t-turns").unwrap();
        let statuses = runs
            .iter()
            .map(|run| thread::text(&run["status"]).to_owned());
        statuses.collect()
    }

    async fn until(&self, what: &str, holds: impl Fn(&Self) -> bool) {
        for _ in 0..1_000 {
            if holds(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never saw {what}: runs are {:?}", self.statuses());
    }

    async fn until_over(&self, statuses: &[&str]) {
        self.until("the turns over", |scene| scene.statuses() == statuses)
            .await;
    }

    async fn until_asked(&self) -> Value {
        let waits = |request: &Value| request["status"] == "pending";
        self.until("a request", |scene| {
            scene.rows("runtime_requests").iter().any(waits)
        })
        .await;
        let requests = self.rows("runtime_requests");
        requests.into_iter().find(waits).unwrap()["id"].clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_is_answered_and_the_next_waits_its_turn() {
    let scene = Scene::new();
    scene.work();
    scene.say("wait");
    let request = scene.until_asked().await;
    scene.say("second");
    assert_eq!(scene.statuses(), ["running", "queued"]);
    let answer = json!({ "requestId": request, "decision": "accept" });
    scene.send("runtime-request.respond", answer).unwrap();
    scene.until_over(&["completed", "completed"]).await;
    let pair = |role: &str, text: &str| (role.to_owned(), text.to_owned());
    let said = [
        pair("user", "wait"),
        pair("assistant", "Hello"),
        pair("user", "second"),
        pair("assistant", " again"),
        pair("assistant", "Hello"),
    ];
    assert_eq!(scene.texts(), said);
    // One agent served both.
    assert_eq!(scene.rows("provider_sessions").len(), 1);
    assert_eq!(scene.rows("provider_sessions")[0]["status"], "ready");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_turn_cancels_what_it_asked_and_holds_the_queue() {
    let scene = Scene::new();
    scene.work();
    scene.say("wait");
    scene.until_asked().await;
    scene.say("second");
    scene.send("thread.stop", json!({})).unwrap();
    scene.until_over(&["interrupted", "queued"]).await;
    assert_eq!(scene.rows("runtime_requests")[0]["status"], "cancelled");
    let runs = state::runs(&scene.state.database, "t-turns").unwrap();
    assert_eq!(runs[1]["queueHeld"], true);
    scene.send("queue.resume", json!({})).unwrap();
    scene.until_over(&["interrupted", "completed"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_ends_fails_its_turn_and_another_takes_over() {
    let scene = Scene::new();
    scene.work();
    scene.say("crash");
    scene.until_over(&["failed"]).await;
    let closed = |scene: &Scene| scene.rows("provider_sessions")[0]["status"] == "stopped";
    scene.until("the session closed", closed).await;
    let items = scene.rows("turn_items");
    let error = items.iter().find(|item| item["type"] == "error").unwrap();
    assert_eq!(error["failure"]["class"], "provider_error");
    scene.say("second");
    scene.until_over(&["failed", "completed"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_server_ends_what_the_last_left_at_work() {
    let scene = Scene::new();
    let workers = scene.work();
    scene.say("wait");
    scene.until_asked().await;
    workers.iter().for_each(tokio::task::JoinHandle::abort);
    scene.commands.recover().unwrap();
    assert_eq!(scene.statuses(), ["interrupted"]);
    assert_eq!(scene.rows("runtime_requests")[0]["status"], "cancelled");
    assert_eq!(scene.rows("provider_sessions")[0]["status"], "stopped");
}

/// What a client may do because an agent is said to be able to. None where the
/// ability only describes the agent, and no command stands behind it.
async fn put_to_use(scene: &Scene, driver: &str, ability: &str) -> Option<Result<Value, Failure>> {
    let run = || scene.rows("runs")[0]["id"].clone();
    let asks = |text: &'static str| async move {
        scene.say(text);
        scene.until_asked().await
    };
    let about = json!({});
    Some(match ability {
        "sessions.supportsModelSwitchInSession" => {
            let chosen = json!({ "modelSelection": chosen(driver) });
            scene.send("thread.model-selection.set", chosen)
        }
        "sessions.supportsRuntimeModeSwitchInSession" => {
            let mode = json!({ "runtimeMode": "full-access" });
            scene.send("thread.runtime-mode.set", mode)
        }
        "sessions.supportsProviderSwitchingViaHandoff" => scene.send("provider.switch", about),
        // The scene began with one.
        "threads.canCreateEmptyThread" => Ok(Value::Null),
        "threads.canForkThread"
        | "threads.canForkFromTurn"
        | "threads.canForkWhileSourceRunning"
        | "context.supportsFullThreadHandoff" => scene.send("thread.fork", about),
        "context.supportsDeltaHandoff" => scene.send("thread.merge_back", about),
        "threads.canRollbackThread"
        | "checkpointing.providerCanRollbackConversation"
        | "checkpointing.providerRollbackReturnsSnapshot" => {
            scene.send("checkpoint.rollback", about)
        }
        "turns.supportsInterrupt" => {
            asks("wait").await;
            scene.send("run.interrupt", json!({ "runId": run() }))
        }
        "turns.supportsNativeResume" => {
            scene.say("first");
            scene.until_over(&["completed"]).await;
            let more = json!({ "manualContinuationOfRunId": run() });
            scene.tell("on", json!({ "type": "start_immediately" }), more)
        }
        "turns.supportsActiveSteering" | "turns.activeSteeringDuringCompaction" => {
            asks("wait").await;
            let mode = json!({ "type": "steer_active", "targetRunId": run() });
            scene.tell("more", mode, about)
        }
        "turns.supportsSteeringByInterruptRestart" => {
            asks("wait").await;
            let mode = json!({ "type": "restart_active", "targetRunId": run() });
            scene.tell("more", mode, about)
        }
        "turns.supportsQueuedMessages" => {
            asks("wait").await;
            scene.tell("next", json!({ "type": "queue_after_active" }), about)
        }
        "approvals.supportsCommandApproval"
        | "approvals.supportsFileReadApproval"
        | "approvals.supportsFileChangeApproval" => {
            let request = match ability {
                "approvals.supportsFileReadApproval" => asks("wait to read").await,
                "approvals.supportsFileChangeApproval" => asks("wait to edit").await,
                _ => asks("wait").await,
            };
            let answer = json!({ "requestId": request, "decision": "accept" });
            let answered = scene.send("runtime-request.respond", answer);
            scene.until_over(&["completed"]).await;
            answered
        }
        "planning.supportsStructuredQuestions" => {
            let request = asks("question").await;
            let id = scene
                .rows("turn_items")
                .iter()
                .find_map(|item| item["questions"][0]["id"].as_str().map(str::to_owned));
            let answers = json!({ id.unwrap(): "red" });
            let answer = json!({ "requestId": request, "answers": answers });
            let answered = scene.send("runtime-request.respond", answer);
            scene.until_over(&["completed"]).await;
            answered
        }
        "subagents.supportsSubagents" => scene.send("subagent.stop", about),
        "context.canGenerateSummaries" => {
            scene.tell("/compact", json!({ "type": "start_immediately" }), about)
        }
        "sessions.supportsMultipleProviderThreadsPerSession"
        | "threads.canReadThreadSnapshot"
        | "threads.exposesNativeThreadId"
        | "turns.emitsTurnStarted"
        | "turns.emitsTurnCompleted"
        | "streaming.streamsAssistantText"
        | "streaming.streamsReasoning"
        | "streaming.streamsToolOutput"
        | "streaming.emitsMessageCompleted"
        | "tools.exposesToolItemIds"
        | "tools.emitsToolStarted"
        | "tools.emitsToolCompleted"
        | "tools.emitsToolOutput"
        | "tools.supportsMcpTools"
        | "tools.supportsDynamicToolCallbacks"
        | "tools.supportsBackgroundWait"
        | "approvals.approvalsHaveNativeRequestIds"
        | "approvals.approvalCallbacksAreLiveOnly"
        | "approvals.approvalsCanOriginateFromSubagents"
        | "planning.emitsPlanUpdated"
        | "planning.emitsTodoList"
        | "planning.emitsProposedPlan"
        | "subagents.emitsSubagentLifecycle"
        | "context.acceptsSystemContext"
        | "context.acceptsDeveloperContext"
        | "context.acceptsSyntheticUserContext"
        | "context.canConsumeHandoffSummaries"
        | "checkpointing.appCanCheckpointFilesystem"
        | "checkpointing.providerCanReadConversationSnapshot"
        | "checkpointing.supportsNestedCheckpointScopes" => return None,
        other => panic!("say here what command {other} stands for, or that none does"),
    })
}

/// Every ability an agent is said to have can be put to use, and every one it
/// is not said to have here, though the original says so, is refused.
#[tokio::test(flavor = "multi_thread")]
async fn agents_are_said_to_do_only_what_can_be_asked_of_them() {
    let claude = (
        providers::claude::DRIVER,
        &providers::claude::DATA["capabilities"],
    );
    for (driver, all) in [(DRIVER, &ledger::DATA.capabilities), claude] {
        let scene = Scene::of(driver);
        scene.work();
        scene.say("first");
        scene.until_over(&["completed"]).await;
        let said = scene.rows("provider_sessions")[0]["capabilities"].clone();
        for (part, names) in all.as_object().unwrap() {
            for (name, can) in names.as_object().unwrap() {
                let is_said = said[part][name] == true;
                if *can != true && !is_said {
                    continue;
                }
                let ability = format!("{part}.{name}");
                let scene = Scene::of(driver);
                scene.work();
                let Some(answer) = put_to_use(&scene, driver, &ability).await else {
                    continue;
                };
                match (is_said, answer) {
                    (true, answer) => assert!(answer.is_ok(), "{driver} {ability}: {answer:?}"),
                    (false, Err(Failure::Die(reason))) => {
                        let reason = reason.to_string();
                        let is_unported =
                            reason.contains("not ported") || reason.contains("cannot do this yet");
                        assert!(is_unported, "{driver} {ability}: {reason}");
                    }
                    (false, answer) => panic!("{driver} {ability} is withheld: {answer:?}"),
                }
            }
        }
    }
}
