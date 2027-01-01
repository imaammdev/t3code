//! Carries out what deleting a thread leaves to do: its schedules, files and
//! terminal logs go, and then its content.
//!
//! Work is claimed, retried and settled in the outbox as the original does it,
//! so either server can finish what the other began. The purge writes over the
//! log and the projections directly and tells no stream.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Component;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use regex::Regex;
use sha2::{Digest, Sha256};

use super::*;

#[derive(Deserialize)]
struct Step {
    #[serde(flatten)]
    query: Query,
    /// Whether it is run until it removes less than a batch.
    drains: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Purge {
    of_thread: Query,
    left_over: Query,
    steps: Vec<Step>,
    batch: usize,
}

#[derive(Deserialize)]
struct Outbox {
    claim: Query,
    next: Query,
    requeue: Query,
    succeed: Query,
    fail: Query,
    retry: Query,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attachments {
    id_pattern: String,
    extensions: Vec<String>,
    text_suffixes: HashMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    purge: Purge,
    outbox: Outbox,
    scheduled_tasks: Vec<Query>,
    attachments: Attachments,
}

static DATA: LazyLock<Data> =
    LazyLock::new(|| serde_json::from_str(contract::CLEANUP_JSON).expect("contract data"));
static ATTACHMENT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&DATA.attachments.id_pattern).expect("contract data"));

pub(super) const MAX_ATTEMPTS: i64 = 5;
const MAX_RETRY_DELAY: EpochMillis = 30_000;
/// How long after starting, and after each pass, content left behind by an
/// interrupted or older purge is looked for.
const FIRST_SWEEP: Duration = Duration::from_secs(60);
const SWEEP_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How long to wait when the outbox could not be read or written.
const AFTER_FAILURE: EpochMillis = 30_000;

pub(super) fn worker() -> Value {
    format!("orchestration-v2:{}", std::process::id()).into()
}

/// Work a server left unfinished when it ended is started again.
pub(super) fn requeue(connection: &Connection, now: EpochMillis) -> Result<(), rusqlite::Error> {
    let bound = [("now", &to_iso(now).into())];
    run(connection, &DATA.outbox.requeue, &bound).map(|_| ())
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The names of the logs of a thread's terminals: the legacy one, and what the
/// others begin with.
fn terminal_logs(thread: &str) -> (Option<String>, [String; 2]) {
    let mut safe = String::new();
    for letter in thread.chars() {
        match letter {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => safe.push(letter),
            // One for each half that JavaScript sees.
            _ => safe.push_str(&"_".repeat(letter.len_utf16())),
        }
    }
    let is_ambiguous = safe.to_lowercase().starts_with("terminal_");
    let hashed = URL_SAFE_NO_PAD.encode(Sha256::digest(thread));
    (
        (!is_ambiguous).then(|| format!("{safe}.log")),
        [
            format!("terminal_{}", URL_SAFE_NO_PAD.encode(thread)),
            format!("terminal_sha256.{hashed}"),
        ],
    )
}

/// The file an attachment id names. An id that could name one anywhere else
/// names none.
fn attachment(directory: &Path, id: &str) -> Option<PathBuf> {
    let mut parts = Path::new(id).components();
    let is_plain = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(name)), None) if name == id
    );
    if !is_plain || id.contains(['/', '\\', '.', '\0']) {
        return None;
    }
    let extension = ATTACHMENT_ID.captures(id).and_then(|found| found.get(3));
    let extensions = match extension {
        Some(extension) => &[format!(".{}", extension.as_str().to_lowercase())][..],
        None => &DATA.attachments.extensions,
    };
    extensions
        .iter()
        .map(|extension| directory.join(format!("{id}{extension}")))
        .find(|path| path.exists())
}

/// A stored file, with the text extracted from it by any release.
fn with_extracted_text(path: &Path) -> Vec<PathBuf> {
    let name = path.to_string_lossy();
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy().to_lowercase()));
    let versions = extension.and_then(|extension| DATA.attachments.text_suffixes.get(&extension));
    let mut paths = vec![path.to_owned()];
    match versions {
        Some(suffixes) => {
            paths.extend(
                suffixes
                    .iter()
                    .map(|suffix| format!("{name}{suffix}").into()),
            );
        }
        None => paths.push(format!("{name}.txt").into()),
    }
    paths
}

impl Commands {
    /// Uses the state database if this server owns it. The lock is let go after
    /// each use, so a long purge holds no command up for long.
    pub(super) fn owned<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<Option<T>, rusqlite::Error> {
        let mut slot = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.as_mut()
            .map(|writer| work(&mut writer.database))
            .transpose()
    }

    pub(super) fn with_owned<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<T, String> {
        self.owned(work)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "this server does not own the state directory".to_owned())
    }

    /// Removes the content of a deleted thread, or of every one that has any.
    fn purge(&self, thread: Option<&str>) -> Result<usize, String> {
        let deleted = Value::from(thread);
        let found = self.with_owned(|connection| match thread {
            Some(_) => run(connection, &DATA.purge.of_thread, &[("threadId", &deleted)]),
            None => run(connection, &DATA.purge.left_over, &[]),
        })?;
        let now = Value::from(to_iso(now_millis()));
        let mut purged = 0;
        for row in found {
            let thread = &row["thread_id"];
            let mark = Value::from(format!("expired-output:{}", thread::text(thread)));
            let bound = [("threadId", thread), ("now", &now), ("outputMark", &mark)];
            for step in &DATA.purge.steps {
                loop {
                    let removed =
                        self.with_owned(|connection| run(connection, &step.query, &bound))?;
                    if !step.drains {
                        break;
                    }
                    purged += removed.len();
                    if removed.len() < DATA.purge.batch {
                        break;
                    }
                }
            }
        }
        Ok(purged)
    }

    fn carry_out(&self, kind: &str, thread: &str, request: &Value) -> Result<(), String> {
        match kind {
            "scheduled-tasks.cleanup" => self.with_owned(|connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                for statement in &DATA.scheduled_tasks {
                    run(&transaction, statement, &[("threadId", &thread.into())])?;
                }
                transaction.commit()
            }),
            "terminal.cleanup" => {
                let logs = self.state_dir.join("logs/terminals");
                let (legacy, starts) = terminal_logs(thread);
                for entry in fs::read_dir(&logs).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let is_its = legacy.as_deref() == Some(&name)
                        || starts.iter().any(|start| {
                            name.strip_prefix(start.as_str())
                                .is_some_and(|rest| rest == ".log" || rest.starts_with('_'))
                        });
                    if is_its && let Err(error) = remove(&entry.path()) {
                        eprintln!("a terminal log of a deleted thread stays: {error}");
                    }
                }
                Ok(())
            }
            // Previews, devices and provider sessions are held in memory, and
            // this server has none to close or to tell.
            "preview.cleanup" | "provider-session.apply-thread-title" => Ok(()),
            "attachment.cleanup" => {
                let directory = self.state_dir.join("attachments");
                let ids = request["attachmentIds"].as_array().into_iter().flatten();
                for path in ids.filter_map(|id| attachment(&directory, thread::text(id))) {
                    for path in with_extracted_text(&path) {
                        remove(&path).map_err(|error| error.to_string())?;
                    }
                }
                Ok(())
            }
            "checkpoint.capture" => self.checkpoint(thread, request),
            "thread-content.purge" => self.purge(Some(thread)).map(|_| ()),
            kind => Err(format!("The Rust server cannot do {kind}.")),
        }
    }

    /// Carries out the work that is due, and answers when more will be.
    fn clean_up(&self) -> Result<Option<EpochMillis>, String> {
        let worker = worker();
        loop {
            let now = Value::from(to_iso(now_millis()));
            let bound = [("worker", &worker), ("now", &now)];
            let Some(claimed) = self
                .owned(|connection| run(connection, &DATA.outbox.claim, &bound))
                .map_err(|error| error.to_string())?
            else {
                return Ok(None);
            };
            let Some(effect) = claimed.first() else {
                break;
            };
            let kind = thread::text(&effect["effect_type"]);
            let request = effect["payload_json"].as_str().unwrap_or_default();
            let done = match serde_json::from_str(request) {
                Ok(request) => self.carry_out(kind, thread::text(&effect["thread_id"]), &request),
                Err(error) => Err(error.to_string()),
            };
            self.settle(effect, &worker, done)?;
            // Work of the same thread waits for this to be done.
            self.turns.wake.notify_one();
        }
        let next = self.with_owned(|connection| run(connection, &DATA.outbox.next, &[]))?;
        Ok(next
            .first()
            .and_then(|row| crate::auth::from_iso(thread::text(&row["available_at"]))))
    }

    pub(super) fn settle(
        &self,
        effect: &Object,
        worker: &Value,
        done: Result<(), String>,
    ) -> Result<(), String> {
        let attempts = effect["attempt_count"].as_i64().unwrap_or(MAX_ATTEMPTS);
        let now = now_millis();
        let delay = 100 << (attempts - 1).clamp(0, 20);
        let retry_at = Value::from(to_iso(now + MAX_RETRY_DELAY.min(delay)));
        let now = Value::from(to_iso(now));
        let error = Value::from(done.as_ref().err().map(String::as_str));
        let bound = [
            ("effectId", &effect["effect_id"]),
            ("worker", worker),
            ("now", &now),
            ("availableAt", &retry_at),
            ("error", &error),
        ];
        let statement = match done {
            Ok(()) => &DATA.outbox.succeed,
            Err(_) if attempts >= MAX_ATTEMPTS => &DATA.outbox.fail,
            Err(_) => &DATA.outbox.retry,
        };
        self.with_owned(|connection| run(connection, statement, &bound))
            .map(|_| ())
    }

    /// Cleans up after each command that leaves work, and sweeps now and then.
    pub async fn clean_up_forever(self: Arc<Self>) {
        let mut sweep = tokio::time::Instant::now() + FIRST_SWEEP;
        loop {
            let commands = self.clone();
            let is_due = tokio::time::Instant::now() >= sweep;
            if is_due {
                sweep = tokio::time::Instant::now() + SWEEP_EVERY;
            }
            let pass = tokio::task::spawn_blocking(move || {
                if is_due {
                    commands.purge(None)?;
                }
                commands.clean_up()
            });
            let next = match pass.await.unwrap_or_else(|panic| Err(panic.to_string())) {
                Ok(next) => next,
                Err(reason) => {
                    eprintln!("cleaning up after deleted threads: {reason}");
                    Some(now_millis() + AFTER_FAILURE)
                }
            };
            let wait = next.map_or(SWEEP_EVERY, |at| {
                Duration::from_millis(u64::try_from(at - now_millis()).unwrap_or(0).max(100))
            });
            tokio::select! {
                () = self.work.notified() => {}
                () = tokio::time::sleep(wait) => {}
                () = tokio::time::sleep_until(sweep) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
