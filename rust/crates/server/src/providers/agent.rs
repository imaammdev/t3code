//! A program that speaks the Agent Client Protocol on its standard input and
//! output: one JSON-RPC message per line, with calls in both directions.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::settings::Settings;

/// How to start an agent.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub command: String,
    pub args: Vec<String>,
    /// Added to this server's own environment.
    pub env: Vec<(String, String)>,
}

impl Launch {
    /// A provider instance's program, when it names one of its own.
    pub fn local(instance: &Value) -> Option<Self> {
        let config = &instance["config"];
        if config["source"] != "local" {
            return None;
        }
        let args = config["commandArgs"].as_array().into_iter().flatten();
        let env = instance["environment"].as_array().into_iter().flatten();
        Some(Self {
            command: config["commandPath"].as_str().unwrap_or("").trim().into(),
            args: args.filter_map(Value::as_str).map(str::to_owned).collect(),
            env: env
                .filter_map(|variable| {
                    let text = |key: &str| variable[key].as_str().map(str::to_owned);
                    Some((text("name")?, text("value")?))
                })
                .collect(),
        })
    }

    /// Whether this is the development agent that plays recorded turns, the
    /// only one this server runs.
    pub fn is_replay(&self) -> bool {
        let script = self.args.first().map(Path::new);
        script.and_then(Path::file_name) == Some("dev-replay-agent.ts".as_ref())
    }

    /// Whether the program is there to be run.
    pub fn is_runnable(&self) -> bool {
        if self.command.contains('/') {
            return is_executable(Path::new(&self.command));
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        !self.command.is_empty()
            && std::env::split_paths(&path).any(|folder| is_executable(&folder.join(&self.command)))
    }
}

/// The launch of one instance in the settings in force, when it can run here.
pub fn launch_of(settings: &Settings, instance_id: &str) -> Option<Launch> {
    let instance = &settings.get("providerInstances")[instance_id];
    let runs = instance["driver"] == "acpRegistry" && crate::settings::is_enabled(instance);
    Launch::local(instance).filter(|launch| runs && launch.is_replay())
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

/// Why an agent did not answer.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentError {
    /// It answered with an error.
    Refused { code: i64, message: String },
    /// It ended, with this exit code.
    Ended(Option<i32>),
}

/// What an agent sends, in the order it sent it.
#[derive(Debug)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The answer to a call made with [`Agent::send`].
    Answer {
        call: u64,
        answer: Result<Value, AgentError>,
    },
    Ended(Option<i32>),
}

enum Waiting {
    Caller(oneshot::Sender<Result<Value, AgentError>>),
    InOrder,
}

#[derive(Default)]
struct Calls {
    last: u64,
    waiting: HashMap<u64, Waiting>,
    /// Set once the agent has ended.
    ended: Option<Option<i32>>,
}

pub struct Agent {
    lines: mpsc::UnboundedSender<Value>,
    calls: Arc<Mutex<Calls>>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Agent {
    /// Starts the program in a folder. It ends when this handle is dropped.
    pub fn start(
        launch: &Launch,
        cwd: &Path,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<Incoming>)> {
        let mut child = Command::new(&launch.command)
            .args(&launch.args)
            .envs(launch.env.iter().map(|(name, value)| (name, value)))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().expect("a piped input");
        let output = child.stdout.take().expect("a piped output");
        let (lines, mut outgoing) = mpsc::unbounded_channel::<Value>();
        let (incoming, received) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let calls = Arc::new(Mutex::new(Calls::default()));
        tokio::spawn(async move {
            while let Some(message) = outgoing.recv().await {
                let line = format!("{message}\n");
                if input.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        tokio::spawn(read(
            child,
            BufReader::new(output),
            stopped,
            calls.clone(),
            incoming,
        ));
        let agent = Self {
            lines,
            calls,
            stop: Mutex::new(Some(stop)),
        };
        Ok((agent, received))
    }

    fn call(&self, method: &str, params: Value, waiting: Waiting) -> Result<u64, AgentError> {
        let mut calls = lock(&self.calls);
        if let Some(code) = calls.ended {
            return Err(AgentError::Ended(code));
        }
        calls.last += 1;
        let id = calls.last;
        calls.waiting.insert(id, waiting);
        let _ = self
            .lines
            .send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        Ok(id)
    }

    /// Calls the agent and waits for its answer.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, AgentError> {
        let (answer, answered) = oneshot::channel();
        self.call(method, params, Waiting::Caller(answer))?;
        answered.await.unwrap_or(Err(AgentError::Ended(None)))
    }

    /// Calls the agent; the answer comes in order with what it sends before it.
    pub fn send(&self, method: &str, params: Value) -> Result<u64, AgentError> {
        self.call(method, params, Waiting::InOrder)
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self
            .lines
            .send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    pub fn answer(&self, id: &Value, result: Value) {
        let _ = self
            .lines
            .send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    pub fn refuse(&self, id: &Value, method: &str) {
        let error = json!({ "code": -32601, "message": format!("Method not found: {method}") });
        let _ = self
            .lines
            .send(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
    }

    pub fn has_ended(&self) -> bool {
        lock(&self.calls).ended.is_some()
    }

    pub fn stop(&self) {
        lock(&self.stop).take();
    }
}

async fn read(
    mut child: Child,
    output: BufReader<tokio::process::ChildStdout>,
    mut stopped: oneshot::Receiver<()>,
    calls: Arc<Mutex<Calls>>,
    incoming: mpsc::UnboundedSender<Incoming>,
) {
    let mut lines = output.lines();
    loop {
        let line = tokio::select! {
            // Told to stop, or nothing holds the agent any more.
            _ = &mut stopped => break,
            line = lines.next_line() => line,
        };
        let Ok(Some(line)) = line else { break };
        let Ok(mut message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(method) = message["method"].as_str().map(str::to_owned) {
            let params = message["params"].take();
            let id = message.get("id").filter(|id| !id.is_null()).cloned();
            let _ = incoming.send(match id {
                Some(id) => Incoming::Request { id, method, params },
                None => Incoming::Notification { method, params },
            });
            continue;
        }
        let Some(call) = message["id"].as_u64() else {
            continue;
        };
        let answer = match message.get("error") {
            Some(error) => Err(AgentError::Refused {
                code: error["code"].as_i64().unwrap_or_default(),
                message: error["message"].as_str().unwrap_or_default().to_owned(),
            }),
            None => Ok(message["result"].take()),
        };
        let waiting = lock(&calls).waiting.remove(&call);
        match waiting {
            Some(Waiting::Caller(caller)) => drop(caller.send(answer)),
            Some(Waiting::InOrder) => drop(incoming.send(Incoming::Answer { call, answer })),
            None => {}
        }
    }
    let _ = child.start_kill();
    let code = child.wait().await.ok().and_then(|status| status.code());
    let waiting = {
        let mut calls = lock(&calls);
        calls.ended = Some(code);
        std::mem::take(&mut calls.waiting)
    };
    for (call, waiting) in waiting {
        let answer = Err(AgentError::Ended(code));
        match waiting {
            Waiting::Caller(caller) => drop(caller.send(answer)),
            Waiting::InOrder => drop(incoming.send(Incoming::Answer { call, answer })),
        }
    }
    let _ = incoming.send(Incoming::Ended(code));
}
