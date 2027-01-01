//! The `claude` program as the agent SDK runs it: one JSON message per line
//! both ways, among them calls in both directions that carry an id.

use std::collections::HashMap;
use std::io::PipeWriter;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use super::Setup;

/// Stops everything the program started once this server lets go of the pipe,
/// also when it does so by crashing.
const WATCH: &str = r#"{ trap '' TERM; PATH=/usr/bin:/bin${PATH:+:$PATH}; read -r _ <&3; kill -TERM 0; sleep 5; kill -KILL 0; } </dev/null >/dev/null 2>&1 &
exec "$@" 3<&-"#;

/// How long the program may take to end by itself once its input ends.
const GRACE: Duration = Duration::from_secs(2);
/// How much of what it last complained about is kept.
const COMPLAINT: usize = 2048;

/// The version of the SDK whose ways this follows.
const SDK_VERSION: &str = "0.3.326";

/// What the program sends, in the order it sent it.
#[derive(Debug)]
pub enum Incoming {
    Message(Value),
    /// A call that waits for [`Cli::answer`].
    Ask {
        id: String,
        request: Value,
    },
    /// A call that no longer waits.
    Dropped {
        id: String,
    },
    Ended {
        code: Option<i32>,
        complaint: String,
    },
}

type Waiting = HashMap<String, oneshot::Sender<Result<Value, String>>>;

struct Calls {
    waiting: Waiting,
    has_ended: bool,
}

pub struct Cli {
    /// Gone once the input ended.
    lines: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    calls: Arc<Mutex<Calls>>,
    watch: Arc<Mutex<Option<PipeWriter>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Thirteen letters and digits, like the ids the SDK makes.
fn new_id() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    id[..13].to_owned()
}

/// Scripts are run by Node, everything else by itself.
fn is_script(program: &str) -> bool {
    let extension = Path::new(program).extension().and_then(|end| end.to_str());
    matches!(extension, Some("js" | "mjs" | "ts" | "tsx" | "jsx"))
}

impl Cli {
    /// Starts the program in a folder. It ends when this handle is dropped.
    pub fn start(
        setup: &Setup,
        args: &[String],
        env: &[(&str, String)],
        cwd: &Path,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<Incoming>)> {
        let (held, watch) = std::io::pipe()?;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", WATCH, "t3-claude"]);
        if is_script(&setup.program) {
            command.arg("node");
        }
        command.arg(&setup.program).args(args);
        setup.dress(&mut command);
        command
            .env_remove("NODE_OPTIONS")
            .env_remove("DEBUG")
            .env("CLAUDE_AGENT_SDK_VERSION", SDK_VERSION)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let fd = held.as_raw_fd();
        // SAFETY: `dup2` and `fcntl` may be called between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let moved = match fd {
                    3 => libc::fcntl(3, libc::F_SETFD, 0),
                    fd => libc::dup2(fd, 3),
                };
                match moved {
                    -1 => Err(std::io::Error::last_os_error()),
                    _ => Ok(()),
                }
            });
        }
        let mut child = command.spawn()?;
        drop(held);
        let mut input = child.stdin.take().expect("a piped input");
        let (lines, mut outgoing) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Some(message) = outgoing.recv().await {
                let line = format!("{message}\n");
                if input.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        let (incoming, received) = mpsc::unbounded_channel();
        let cli = Self {
            lines: Mutex::new(Some(lines)),
            calls: Arc::new(Mutex::new(Calls {
                waiting: HashMap::new(),
                has_ended: false,
            })),
            watch: Arc::new(Mutex::new(Some(watch))),
        };
        tokio::spawn(read(child, cli.calls.clone(), cli.watch.clone(), incoming));
        Ok((cli, received))
    }

    /// Sends a message as it is.
    pub fn send(&self, message: Value) {
        if let Some(lines) = &*lock(&self.lines) {
            let _ = lines.send(message);
        }
    }

    /// Calls the program and waits for its answer.
    pub async fn call(&self, request: Value) -> Result<Value, String> {
        let (answer, answered) = oneshot::channel();
        let id = new_id();
        {
            let mut calls = lock(&self.calls);
            if calls.has_ended {
                return Err("Query closed before response received".to_owned());
            }
            calls.waiting.insert(id.clone(), answer);
        }
        self.send(json!({ "request_id": id, "type": "control_request", "request": request }));
        (answered.await).unwrap_or_else(|_| Err("Query closed before response received".into()))
    }

    pub async fn call_within(&self, limit: Duration, request: Value) -> Result<Value, String> {
        let answer = tokio::time::timeout(limit, self.call(request)).await;
        answer.unwrap_or_else(|_| Err("The program did not answer in time.".to_owned()))
    }

    /// Calls the program without waiting for what it answers.
    pub fn tell(&self, request: Value) {
        self.send(json!({ "request_id": new_id(), "type": "control_request", "request": request }));
    }

    pub fn answer(&self, id: &str, response: Value) {
        self.respond(json!({ "subtype": "success", "request_id": id, "response": response }));
    }

    pub fn refuse(&self, id: &str, error: &str) {
        self.respond(json!({ "subtype": "error", "request_id": id, "error": error }));
    }

    fn respond(&self, response: Value) {
        self.send(json!({ "type": "control_response", "response": response }));
    }

    /// Ends the program: by the end of its input, and by force when it stays.
    pub fn close(&self) {
        if lock(&self.lines).take().is_none() {
            return;
        }
        let watch = self.watch.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                tokio::time::sleep(GRACE).await;
                lock(&watch).take();
            });
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        self.close();
    }
}

async fn read(
    mut child: Child,
    calls: Arc<Mutex<Calls>>,
    watch: Arc<Mutex<Option<PipeWriter>>>,
    incoming: mpsc::UnboundedSender<Incoming>,
) {
    let output = child.stdout.take().expect("a piped output");
    let mut errors = child.stderr.take().expect("a piped output");
    let complaints = tokio::spawn(async move {
        let (mut kept, mut part) = (Vec::new(), [0; 4096]);
        while let Ok(length @ 1..) = errors.read(&mut part).await {
            kept.extend_from_slice(&part[..length]);
            kept.drain(..kept.len().saturating_sub(COMPLAINT));
        }
        String::from_utf8_lossy(&kept).into_owned()
    });
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(mut message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let heard = match message["type"].as_str().unwrap_or_default() {
            "control_response" => {
                let mut response = message["response"].take();
                let waiting = lock(&calls).waiting.remove(&text(&response["request_id"]));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(match response["subtype"] == "success" {
                        true => Ok(response["response"].take()),
                        false => Err(text(&response["error"])),
                    });
                }
                continue;
            }
            "control_request" => Incoming::Ask {
                id: text(&message["request_id"]),
                request: message["request"].take(),
            },
            "control_cancel_request" => Incoming::Dropped {
                id: text(&message["request_id"]),
            },
            "keep_alive" | "transcript_mirror" => continue,
            _ => Incoming::Message(message),
        };
        let _ = incoming.send(heard);
    }
    let code = child.wait().await.ok().and_then(|status| status.code());
    // What it started itself has no one to work for any more.
    lock(&watch).take();
    let complaint = tokio::time::timeout(Duration::from_millis(200), complaints).await;
    let complaint = complaint.ok().and_then(Result::ok).unwrap_or_default();
    {
        let mut calls = lock(&calls);
        calls.has_ended = true;
        calls.waiting.clear();
    }
    let _ = incoming.send(Incoming::Ended { code, complaint });
}
