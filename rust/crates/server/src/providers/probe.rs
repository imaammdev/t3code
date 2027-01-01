//! Asks a local agent what it offers by opening a session it never prompts.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::{Instant, timeout, timeout_at};

use super::agent::{Agent, AgentError, Incoming, Launch};
use super::snapshot::PROVIDERS;
use crate::contract_data::js_trim;

const MAX_ID: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct Probed {
    pub version: Option<String>,
    pub hears: bool,
    pub can_log_out: bool,
    pub can_configure: bool,
    pub native_sessions: Value,
    pub models: Vec<Value>,
    pub slash_commands: Vec<Value>,
    pub skills: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProbeFailure {
    NoSession,
    NoSignIn,
    TooSlow,
}

pub fn limit(name: &str) -> Duration {
    Duration::from_millis(PROVIDERS["limits"][name].as_u64().expect("contract data"))
}

impl ProbeFailure {
    pub fn message(&self) -> String {
        let texts = &PROVIDERS["failures"];
        let seconds = limit("probeTimeout").as_secs().to_string();
        match self {
            Self::NoSession => &texts["noSession"],
            Self::NoSignIn => &texts["noSignIn"],
            Self::TooSlow => &texts["tooSlow"],
        }
        .as_str()
        .expect("contract data")
        .replace("$seconds", &seconds)
    }
}

impl From<AgentError> for ProbeFailure {
    fn from(error: AgentError) -> Self {
        let AgentError::Refused { code, message } = error else {
            return Self::NoSession;
        };
        let message = message.to_lowercase();
        let words: HashSet<&str> = message
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .collect();
        let is_named = ["credential", "credentials", "login", "authentication"]
            .iter()
            .chain(&["authenticate", "authenticated", "authenticates"])
            .chain(&["authenticating"])
            .any(|word| words.contains(word));
        let is_named = is_named || message.contains("log in") || message.contains("log-in");
        match code == -32000 || is_named {
            true => Self::NoSignIn,
            false => Self::NoSession,
        }
    }
}

/// An id as the agent wrote it, unless it is empty or far too long.
fn id_of(value: &Value) -> Option<&str> {
    let id = js_trim(value.as_str()?);
    (!id.is_empty() && id.encode_utf16().count() <= MAX_ID).then_some(id)
}

/// What an agent's answers to `initialize` and `session/new` say it offers.
pub fn read(initialized: &Value, session: &Value) -> Probed {
    let able = &initialized["agentCapabilities"];
    let sessions = &able["sessionCapabilities"];
    let current = &session["models"]["currentModelId"];
    let mut seen = HashSet::new();
    let offered = session["models"]["availableModels"].as_array();
    let models: Vec<Value> = offered
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let id = id_of(&model["modelId"]).filter(|id| seen.insert(id.to_owned()))?;
            let name = js_trim(model["name"].as_str().unwrap_or(""));
            let name = if name.is_empty() { id } else { name };
            let mut offered = json!({ "slug": id, "name": name, "isCustom": false });
            if *current == id {
                offered["isDefault"] = true.into();
            }
            offered["capabilities"] = json!({ "optionDescriptors": [] });
            Some(offered)
        })
        .collect();
    let version = js_trim(initialized["agentInfo"]["version"].as_str().unwrap_or(""));
    Probed {
        version: (!version.is_empty()).then(|| version.to_owned()),
        hears: able["promptCapabilities"]["audio"] == true,
        can_log_out: !able["auth"]["logout"].is_null(),
        can_configure: !able["providers"].is_null(),
        native_sessions: json!({
            "canList": !sessions["list"].is_null(),
            "canLoad": able["loadSession"] == true,
            "canResume": !sessions["resume"].is_null(),
            "canDelete": !sessions["delete"].is_null(),
        }),
        models,
        slash_commands: Vec::new(),
        skills: Vec::new(),
    }
}

fn commands_of(update: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    let commands = update["availableCommands"].as_array();
    commands
        .into_iter()
        .flatten()
        .filter_map(|command| {
            let name = id_of(&command["name"])?;
            seen.insert(name.to_lowercase()).then(|| {
                let mut kept = json!({ "name": name });
                let description = js_trim(command["description"].as_str().unwrap_or(""));
                if !description.is_empty() {
                    kept["description"] = description.into();
                }
                let hint = js_trim(command["input"]["hint"].as_str().unwrap_or(""));
                if !hint.is_empty() {
                    kept["input"] = json!({ "hint": hint });
                }
                kept
            })
        })
        .collect()
}

pub async fn probe(launch: &Launch, cwd: &Path) -> Result<Probed, ProbeFailure> {
    timeout(limit("probeTimeout"), ask(launch, cwd))
        .await
        .unwrap_or(Err(ProbeFailure::TooSlow))
}

async fn ask(launch: &Launch, cwd: &Path) -> Result<Probed, ProbeFailure> {
    let mut launch = launch.clone();
    // Some agents would otherwise keep the empty session.
    launch.env.push(("KILO_DB".into(), ":memory:".into()));
    let (agent, mut incoming) = Agent::start(&launch, cwd).map_err(|_| ProbeFailure::NoSession)?;
    let initialized = agent
        .request(
            "initialize",
            json!({
                "protocolVersion": 2,
                "clientCapabilities": {
                    "auth": { "terminal": false },
                    "elicitation": { "url": {} },
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                },
                "clientInfo": { "name": "t3-code-provider-test", "version": "0.0.0" },
            }),
        )
        .await?;
    let session = agent
        .request(
            "session/new",
            json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] }),
        )
        .await?;
    let mut probed = read(&initialized, &session);
    // An agent names its commands a moment later, or never.
    let until = Instant::now() + limit("commandGrace");
    while let Ok(Some(message)) = timeout_at(until, incoming.recv()).await {
        match message {
            Incoming::Notification { method, params }
                if method == "session/update"
                    && params["update"]["sessionUpdate"] == "available_commands_update" =>
            {
                probed.slash_commands = commands_of(&params["update"]);
                break;
            }
            Incoming::Request { id, method, .. } if method == "elicitation/create" => {
                agent.answer(&id, json!({ "action": "decline" }));
            }
            Incoming::Request { id, method, .. } => agent.refuse(&id, &method),
            Incoming::Ended(_) => break,
            _ => {}
        }
    }
    let sessions = &initialized["agentCapabilities"]["sessionCapabilities"];
    if !sessions["delete"].is_null() {
        let gone = agent.request(
            "session/delete",
            json!({ "sessionId": session["sessionId"] }),
        );
        let _ = timeout(Duration::from_secs(2), gone).await;
    }
    Ok(probed)
}
