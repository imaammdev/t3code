//! Runs git while someone looks on: each line it prints, and each hook it
//! starts, is told as it happens.

use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::git::{Git, GitError, Output, end, error, failed};

const MAX_KEPT: usize = 16 * 1024 * 1024;
const LOOK_EVERY: Duration = Duration::from_millis(20);

/// What goes on. Whoever listens answers whether git should go on too.
pub enum Heard<'a> {
    Waiting,
    Line(&'static str, &'a str),
    HookStarted(&'a str),
    HookFinished(&'a str, Option<i64>, u64),
}

struct Hook {
    name: String,
    session: String,
    started: Instant,
    /// Run by a git that another hook started.
    nested: bool,
}

/// Reads what git writes about the programs it starts.
struct Trace {
    file: PathBuf,
    read: usize,
    sessions: HashSet<String>,
    running: HashMap<(String, i64), Hook>,
    push_refused: Option<String>,
}

impl Trace {
    fn new() -> Self {
        let name = format!("t3code-git-trace2-{}.json", uuid::Uuid::new_v4());
        Self {
            file: std::env::temp_dir().join(name),
            read: 0,
            sessions: HashSet::new(),
            running: HashMap::new(),
            push_refused: None,
        }
    }

    fn look(&mut self, heard: &mut dyn FnMut(Heard<'_>) -> bool) {
        let bytes = std::fs::read(&self.file).unwrap_or_default();
        let new = bytes.get(self.read..).unwrap_or_default();
        let Some(whole) = new.iter().rposition(|byte| *byte == b'\n') else {
            return;
        };
        self.read += whole + 1;
        for line in new[..=whole].split(|byte| *byte == b'\n') {
            if let Ok(event) = serde_json::from_slice::<Value>(line) {
                self.event(&event, heard);
            }
        }
    }

    fn event(&mut self, event: &Value, heard: &mut dyn FnMut(Heard<'_>) -> bool) {
        let session = event["sid"].as_str().unwrap_or_default().to_owned();
        self.sessions.insert(session.clone());
        let Some(child) = event["child_id"].as_i64() else {
            return;
        };
        let key = (session.clone(), child);
        if event["event"] == "child_start" && event["child_class"] == "hook" {
            let name = event["hook_name"].as_str().unwrap_or_default().trim();
            if name.is_empty() {
                return;
            }
            let below = |other: &String| session.starts_with(&format!("{other}/"));
            let nested = self.sessions.iter().any(below)
                || self.running.values().any(|hook| hook.session != session);
            let hook = Hook {
                name: name.to_owned(),
                session,
                started: Instant::now(),
                nested,
            };
            self.running.insert(key, hook);
            heard(Heard::HookStarted(name));
        } else if event["event"] == "child_exit"
            && let Some(hook) = self.running.remove(&key)
        {
            let code = event["code"].as_i64();
            if hook.name == "pre-push" && !hook.nested && code != Some(0) {
                let status =
                    code.map_or("failed".into(), |code| format!("exited with status {code}"));
                self.push_refused = Some(format!(
                    "The pre-push hook {status}. Push this branch from a terminal to see its output."
                ));
            }
            let took = hook.started.elapsed().as_millis() as u64;
            heard(Heard::HookFinished(&hook.name, code, took));
        }
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Sends each piece of a pipe that ends in a line break, or in the bare return
/// git redraws its progress with.
fn send_lines(pipe: impl Read, name: &'static str, sender: &Sender<(&'static str, Vec<u8>)>) {
    let mut line = Vec::new();
    for byte in BufReader::new(pipe).bytes().map_while(Result::ok) {
        line.push(byte);
        if matches!(byte, b'\n' | b'\r') && sender.send((name, std::mem::take(&mut line))).is_err()
        {
            return;
        }
    }
    let _ = sender.send((name, line));
}

impl Git<'_> {
    /// Runs git, taking any exit but 0 for a failure. `timeout` is for work
    /// that has a limit; a push has none.
    pub(super) fn watched(
        &self,
        operation: &str,
        args: &[&str],
        stdin: Option<&str>,
        timeout: Option<Duration>,
        heard: &mut dyn FnMut(Heard<'_>) -> bool,
    ) -> Result<Output, GitError> {
        let mut trace = Trace::new();
        let mut command = self.command(args);
        command
            .env("GIT_TRACE2_EVENT", &trace.file)
            .stdin(stdin.map_or_else(Stdio::null, |_| Stdio::piped()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|_| error(operation, self.cwd, "Failed to spawn Git process."))?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let ended = std::thread::scope(|scope| {
            let (sender, lines) = channel();
            let errors = sender.clone();
            scope.spawn(move || pipes.1.map(|pipe| send_lines(pipe, "stdout", &sender)));
            scope.spawn(move || pipes.2.map(|pipe| send_lines(pipe, "stderr", &errors)));
            if let (Some(mut pipe), Some(text)) = (pipes.0, stdin) {
                use std::io::Write;
                scope.spawn(move || drop(pipe.write_all(text.as_bytes())));
            }
            let mut goes_on = true;
            loop {
                match lines.recv_timeout(LOOK_EVERY) {
                    Ok((name, line)) => {
                        trace.look(heard);
                        let shown = String::from_utf8_lossy(&line);
                        goes_on &= heard(Heard::Line(name, shown.trim_end_matches(['\n', '\r'])));
                        let kept = if name == "stdout" {
                            &mut stdout
                        } else {
                            &mut stderr
                        };
                        if kept.len() < MAX_KEPT {
                            kept.extend(line);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        trace.look(heard);
                        goes_on &= heard(Heard::Waiting);
                    }
                    Err(RecvTimeoutError::Disconnected) => break true,
                }
                if !goes_on || deadline.is_some_and(|deadline| Instant::now() > deadline) {
                    end(&mut child);
                    break false;
                }
            }
        });
        if !ended {
            return Err(error(operation, self.cwd, "Git command timed out."));
        }
        let status = child.wait().ok().and_then(|status| status.code());
        trace.look(heard);
        let output = Output {
            code: status.unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            truncated: false,
        };
        if output.ok() {
            return Ok(output);
        }
        let mut failure = failed(operation, self.cwd, args, &output, None);
        if let Some(detail) = trace.push_refused.take().filter(|_| args[0] == "push") {
            failure.error["reason"] = "push_hook_failed".into();
            failure.error["detail"] = detail.into();
        }
        Err(failure)
    }
}
