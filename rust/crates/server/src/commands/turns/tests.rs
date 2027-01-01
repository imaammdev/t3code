//! Whole turns, with a shell script as the agent.

use super::*;
use crate::shell::tests::State;

/// Answers as an agent does. Asked to "wait", it asks whether it may first;
/// asked to "crash", it ends.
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
      case "$line" in
        *wait*)
          say '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"t","kind":"execute","rawInput":{"command":"ls"}},"options":[{"optionId":"yes","kind":"allow_once","name":"Yes"}]}}' ;;
        *)
          say '{"jsonrpc":"2.0","id":'"$prompt"',"result":{"stopReason":"end_turn"}}' ;;
      esac ;;
    *'"optionId":"yes"'*)
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":" again"}}'
      say '{"jsonrpc":"2.0","id":'"$prompt"',"result":{"stopReason":"end_turn"}}' ;;
    *'"method":"session/cancel"'*)
      say '{"jsonrpc":"2.0","id":'"$prompt"',"result":{"stopReason":"cancelled"}}' ;;
  esac
done
"#;

struct Scene {
    state: State,
    commands: Arc<Commands>,
    sent: std::cell::Cell<usize>,
}

impl Scene {
    fn new() -> Self {
        let state = State::new();
        let folder = state.directory.path().canonicalize().unwrap();
        // What only the replay agent's own name lets run.
        let script = folder.join("dev-replay-agent.ts");
        std::fs::write(&script, AGENT).unwrap();
        let config = json!({
            "source": "local", "commandPath": "/bin/sh", "commandArgs": [script],
        });
        let replay = json!({ "driver": "acpRegistry", "config": config });
        let settings = json!({ "providerInstances": { "devReplay": replay } });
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
            "modelSelection": { "instanceId": "devReplay", "model": "m" },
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
        let message = json!({
            "createdBy": "user",
            "creationSource": "web",
            "messageId": format!("m-{text}"),
            "text": text,
            "attachments": [],
            "dispatchMode": { "type": "start_immediately" },
            "deliveryIntent": "auto",
        });
        self.send("message.dispatch", message).unwrap();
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
