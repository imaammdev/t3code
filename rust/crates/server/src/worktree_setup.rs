//! How far the folder of each new chat is, for the clients that show it, and
//! who waits for that folder.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use wire_rpc::StreamItem;

use crate::auth::{now_millis, to_iso};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Data {
    stages: Vec<String>,
    detail_length: usize,
    error_length: usize,
    retention_seconds: u64,
    pub temporary_branch: String,
    pub temporary_prefix: String,
    #[cfg(test)]
    pub flattened: Vec<(String, String)>,
    /// How a failure to prepare a folder is filed.
    pub failure_code: String,
    pub fetch: Fetch,
    /// What the item that shows the preparation is called.
    pub preparation: String,
}

/// How long a fetch may take, and what its end says when asking again helps.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fetch {
    pub minutes: u64,
    pub slow_bytes: String,
    pub slow_seconds: String,
    pub dropped: Vec<String>,
}

pub static DATA: LazyLock<Data> =
    LazyLock::new(|| serde_json::from_str(contract::LAUNCH_JSON).expect("contract data"));

/// How long someone who stops a setup waits for what it leaves to be removed.
const CLEANED_UP: Duration = Duration::from_secs(300);

const CHECK: &str = "check-project";

/// A text cut to a length, counted as JavaScript does.
fn clamp(text: &str, most: usize) -> String {
    if text.encode_utf16().count() <= most {
        return text.to_owned();
    }
    let mut left = most - 1;
    let kept = text.chars().take_while(|letter| {
        let fits = letter.len_utf16() <= left;
        left = left.saturating_sub(letter.len_utf16());
        fits
    });
    format!("{}…", kept.collect::<String>())
}

/// One try at preparing the folder of a thread.
pub struct Attempt {
    /// The run that waits for the folder, if one does.
    run: Option<String>,
    pub stop: AtomicBool,
    /// Whether a client may still stop it.
    stoppable: AtomicBool,
    over: AtomicBool,
}

impl Attempt {
    pub fn new(run: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            run: run.map(str::to_owned),
            stop: AtomicBool::new(false),
            stoppable: AtomicBool::new(true),
            over: AtomicBool::new(false),
        })
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }
}

struct Entry {
    shown: watch::Sender<Option<Value>>,
    sequence: i64,
    attempt: Option<Arc<Attempt>>,
    holds: usize,
    failure: Option<String>,
    /// How often the thread was stopped, for those who wait to try again.
    stops: u64,
    waiting: usize,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            shown: watch::Sender::new(None),
            sequence: -1,
            attempt: None,
            holds: 0,
            failure: None,
            stops: 0,
            waiting: 0,
        }
    }
}

impl Entry {
    fn is_idle(&self) -> bool {
        self.shown.borrow().is_none()
            && self.shown.receiver_count() == 0
            && self.attempt.is_none()
            && self.holds == 0
            && self.failure.is_none()
            && self.waiting == 0
    }

    fn change(&mut self, change: impl FnOnce(&mut Value)) -> bool {
        let shown = self.shown.borrow().clone();
        let Some(mut shown) = shown else {
            return false;
        };
        change(&mut shown);
        self.sequence += 1;
        shown["sequence"] = self.sequence.into();
        self.shown.send_replace(Some(shown));
        true
    }
}

fn stage(id: &str) -> Value {
    json!({
        "id": id,
        "status": "pending",
        "startedAt": null,
        "endedAt": null,
        "percent": null,
        "detail": null,
        "tail": [],
    })
}

#[derive(Default)]
pub struct Setups {
    threads: Mutex<HashMap<String, Entry>>,
    changed: Condvar,
}

/// Keeps others from using a thread's folder until it is dropped.
pub struct Hold {
    setups: Arc<Setups>,
    thread: String,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut threads = self.setups.threads();
        if let Some(entry) = threads.get_mut(&self.thread) {
            entry.holds -= 1;
        }
        tidy(&mut threads, &self.thread);
        self.setups.changed.notify_all();
    }
}

fn tidy(threads: &mut HashMap<String, Entry>, thread: &str) {
    if threads.get(thread).is_some_and(Entry::is_idle) {
        threads.remove(thread);
    }
}

/// What a setup starts with.
pub struct Begun<'a> {
    pub branch: Value,
    pub base: Value,
    pub stages: &'a [&'a str],
    /// When the project was first looked at, where that took its time.
    pub checked_since: Option<&'a str>,
}

impl Setups {
    fn threads(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn begin(&self, thread: &str, attempt: &Arc<Attempt>, begun: Begun<'_>) {
        let now = to_iso(now_millis());
        let order = DATA.stages.iter().map(String::as_str);
        let mut stages: Vec<Value> = order
            .filter(|id| begun.stages.contains(id))
            .map(stage)
            .collect();
        if let Some(since) = begun.checked_since {
            let mut check = stage(CHECK);
            check["status"] = "done".into();
            check["startedAt"] = since.into();
            check["endedAt"] = now.as_str().into();
            stages.insert(0, check);
        }
        let mut threads = self.threads();
        let entry = threads.entry(thread.to_owned()).or_default();
        entry.sequence += 1;
        entry.attempt = Some(attempt.clone());
        entry.shown.send_replace(Some(json!({
            "threadId": thread,
            "phase": "running",
            "startedAt": begun.checked_since.unwrap_or(&now),
            "endedAt": null,
            "branch": begun.branch,
            "baseRef": begun.base,
            "worktreePath": null,
            "setupScript": null,
            "stages": stages,
            "error": null,
            "sequence": entry.sequence,
            "attemptId": uuid::Uuid::new_v4().to_string(),
        })));
    }

    pub fn update(&self, thread: &str, change: impl FnOnce(&mut Value)) {
        if let Some(entry) = self.threads().get_mut(thread) {
            entry.change(change);
        }
    }

    fn stage(&self, thread: &str, id: &str, change: impl FnOnce(&mut Value)) {
        self.update(thread, |shown| {
            let mut stages = shown["stages"].as_array_mut().into_iter().flatten();
            if let Some(stage) = stages.find(|stage| stage["id"] == id) {
                change(stage);
            }
        });
    }

    /// Where a stage is now. `detail` is left as it was unless given.
    pub fn status(&self, thread: &str, id: &str, status: &str, detail: Option<&str>) {
        let now = to_iso(now_millis());
        self.stage(thread, id, |stage| {
            set_status(stage, status, &now);
            if let Some(detail) = detail {
                stage["detail"] = clamp(detail, DATA.detail_length).into();
            }
        });
    }

    pub fn detail(&self, thread: &str, id: &str, detail: &str) {
        self.stage(thread, id, |stage| {
            stage["detail"] = clamp(detail, DATA.detail_length).into();
        });
    }

    pub fn percent(&self, thread: &str, id: &str, percent: u64) {
        self.stage(thread, id, |stage| stage["percent"] = percent.into());
    }

    /// Ends what is shown of a setup. Clients see the end for a while.
    pub fn finish(self: &Arc<Self>, thread: &str, phase: &str, error: Option<&str>) {
        let now = to_iso(now_millis());
        let ended = match phase {
            "done" => "done",
            "cancelled" => "skipped",
            _ => "failed",
        };
        let sequence = {
            let mut threads = self.threads();
            let Some(entry) = threads.get_mut(thread) else {
                return;
            };
            let is_shown = entry.change(|shown| {
                shown["phase"] = phase.into();
                shown["endedAt"] = now.as_str().into();
                shown["error"] = error.map(|error| clamp(error, DATA.error_length)).into();
                for stage in shown["stages"].as_array_mut().into_iter().flatten() {
                    if stage["status"] == "running" {
                        stage["status"] = ended.into();
                        stage["endedAt"] = now.as_str().into();
                    }
                }
            });
            if !is_shown {
                return;
            }
            entry.sequence
        };
        let (setups, thread) = (self.clone(), thread.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(DATA.retention_seconds)).await;
            let mut threads = setups.threads();
            if let Some(entry) = threads.get_mut(&thread)
                && entry.sequence == sequence
            {
                entry.shown.send_replace(None);
                entry.sequence = -1;
            }
            tidy(&mut threads, &thread);
        });
    }

    /// From here on a client can no longer stop it.
    pub fn keep_going(&self, attempt: &Attempt) {
        let _threads = self.threads();
        attempt.stoppable.store(false, Relaxed);
    }

    /// Everything the attempt leaves behind is removed.
    pub fn over(&self, thread: &str, attempt: &Arc<Attempt>) {
        let mut threads = self.threads();
        attempt.over.store(true, Relaxed);
        if let Some(entry) = threads.get_mut(thread)
            && (entry.attempt.as_ref()).is_some_and(|known| Arc::ptr_eq(known, attempt))
        {
            entry.attempt = None;
        }
        tidy(&mut threads, thread);
        self.changed.notify_all();
    }

    /// Stops a setup and waits until what it made is gone. Answers whether
    /// there was one to stop.
    pub fn cancel(&self, thread: &str) -> bool {
        let threads = self.threads();
        let attempt = threads.get(thread).and_then(|entry| {
            let is_running =
                (entry.shown.borrow().as_ref()).is_some_and(|shown| shown["phase"] == "running");
            entry.attempt.clone().filter(|attempt| {
                is_running && attempt.stoppable.load(Relaxed) && !attempt.over.load(Relaxed)
            })
        });
        let Some(attempt) = attempt else {
            return false;
        };
        attempt.stop.store(true, Relaxed);
        let waited = self
            .changed
            .wait_timeout_while(threads, CLEANED_UP, |_| !attempt.over.load(Relaxed));
        drop(waited);
        true
    }

    /// The run a thread's folder is being prepared for.
    pub fn run_of(&self, thread: &str) -> Option<String> {
        self.threads().get(thread)?.attempt.as_ref()?.run.clone()
    }

    /// Stops a setup whose run is over, without waiting for it.
    pub fn give_up(&self, thread: &str) {
        if let Some(attempt) = (self.threads().get(thread)).and_then(|entry| entry.attempt.as_ref())
        {
            attempt.stop.store(true, Relaxed);
        }
    }

    pub fn hold(self: &Arc<Self>, thread: &str) -> Hold {
        let mut threads = self.threads();
        let entry = threads.entry(thread.to_owned()).or_default();
        entry.holds += 1;
        entry.failure = None;
        Hold {
            setups: self.clone(),
            thread: thread.to_owned(),
        }
    }

    pub fn is_held(&self, thread: &str) -> bool {
        (self.threads().get(thread)).is_some_and(|entry| entry.holds > 0)
    }

    /// Waits until nobody prepares the thread's folder any more.
    pub fn released(&self, thread: &str) {
        let held = |threads: &mut HashMap<String, Entry>| {
            threads.get(thread).is_some_and(|entry| entry.holds > 0)
        };
        drop(self.changed.wait_while(self.threads(), held));
    }

    /// The same for someone who wants to try again. Answers whether the thread
    /// was stopped meanwhile.
    pub fn released_or_stopped(&self, thread: &str) -> bool {
        let mut threads = self.threads();
        let entry = threads.entry(thread.to_owned()).or_default();
        entry.waiting += 1;
        let stops = entry.stops;
        let mut threads = self
            .changed
            .wait_while(threads, |threads| {
                (threads.get(thread)).is_some_and(|entry| entry.holds > 0 && entry.stops == stops)
            })
            .unwrap_or_else(PoisonError::into_inner);
        let was_stopped = threads.get_mut(thread).is_some_and(|entry| {
            entry.waiting -= 1;
            entry.stops != stops
        });
        tidy(&mut threads, thread);
        was_stopped
    }

    /// Tells those who wait to try again that the thread was stopped.
    pub fn stop_retries(&self, thread: &str) {
        if let Some(entry) = self.threads().get_mut(thread) {
            entry.stops += 1;
        }
        self.changed.notify_all();
    }

    /// Keeps why a thread without a run has no folder.
    pub fn fail(&self, thread: &str, detail: String) {
        self.threads().entry(thread.to_owned()).or_default().failure = Some(detail);
    }

    pub fn failure(&self, thread: &str) -> Option<String> {
        self.threads().get(thread)?.failure.clone()
    }

    pub fn clear_failure(&self, thread: &str) {
        let mut threads = self.threads();
        if let Some(entry) = threads.get_mut(thread) {
            entry.failure = None;
        }
        tidy(&mut threads, thread);
    }

    /// `subscribeWorktreeSetup`: the setup as it is, then as it goes on. A slow
    /// client skips what came between.
    pub fn stream(
        self: &Arc<Self>,
        thread: &str,
        with_check: bool,
    ) -> impl Stream<Item = StreamItem> + Send + use<> {
        let mut shown = {
            let mut threads = self.threads();
            let entry = threads.entry(thread.to_owned()).or_default();
            entry.shown.subscribe()
        };
        shown.mark_changed();
        let watching = Watching {
            setups: self.clone(),
            thread: thread.to_owned(),
            shown: Some(shown),
        };
        futures::stream::unfold(watching, move |mut watching| async move {
            let shown = watching.shown.as_mut()?;
            shown.changed().await.ok()?;
            let mut item = shown.borrow_and_update().clone().unwrap_or_default();
            if !with_check
                && let Some(stages) = item.get_mut("stages").and_then(Value::as_array_mut)
                && stages.first().is_some_and(|stage| stage["id"] == CHECK)
            {
                stages.remove(0);
            }
            Some((Ok(item), watching))
        })
    }
}

/// A client that follows a thread's setup, whose place goes with it.
struct Watching {
    setups: Arc<Setups>,
    thread: String,
    shown: Option<watch::Receiver<Option<Value>>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.shown = None;
        tidy(&mut self.setups.threads(), &self.thread);
    }
}

fn set_status(stage: &mut Value, status: &str, now: &str) {
    stage["status"] = status.into();
    if stage["startedAt"].is_null() && status != "pending" {
        stage["startedAt"] = now.into();
    }
    if matches!(status, "running" | "pending") {
        stage["endedAt"] = Value::Null;
    } else if stage["endedAt"].is_null() {
        stage["endedAt"] = now.into();
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    fn begun() -> Begun<'static> {
        Begun {
            branch: Value::Null,
            base: "main".into(),
            stages: &["agent", "checkout"],
            checked_since: Some("2020-01-01T00:00:00.000Z"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clients_see_the_latest_state_and_then_nothing() {
        let setups = Arc::new(Setups::default());
        let mut plain = Box::pin(setups.stream("t", false));
        let mut full = Box::pin(setups.stream("t", true));
        assert_eq!(plain.next().await.unwrap().unwrap(), Value::Null);
        let attempt = Attempt::new(None);
        setups.begin("t", &attempt, begun());
        setups.status("t", "checkout", "running", None);
        setups.percent("t", "checkout", 40);
        let shown = plain.next().await.unwrap().unwrap();
        assert_eq!(shown["sequence"], 2);
        assert_eq!(shown["stages"][0]["id"], "checkout");
        assert_eq!(shown["stages"][0]["percent"], 40);
        assert_eq!(shown["stages"][1]["status"], "pending");
        let shown = full.next().await.unwrap().unwrap();
        assert_eq!(shown["stages"][0]["id"], CHECK);
        setups.finish("t", "failed", Some("no"));
        let shown = plain.next().await.unwrap().unwrap();
        assert_eq!(shown["stages"][0]["status"], "failed");
        assert_eq!(
            (&shown["phase"], &shown["error"]),
            (&"failed".into(), &"no".into())
        );
        setups.over("t", &attempt);
        assert_eq!(plain.next().await.unwrap().unwrap(), Value::Null);
        drop((plain, full));
        assert!(setups.threads().is_empty());
    }

    #[tokio::test]
    async fn a_setup_is_stopped_only_while_it_may_be() {
        let setups = Arc::new(Setups::default());
        assert!(!setups.cancel("t"));
        let attempt = Attempt::new(Some("run"));
        setups.begin("t", &attempt, begun());
        let (others, stopped) = (setups.clone(), attempt.clone());
        let ending = std::thread::spawn(move || {
            while !stopped.is_stopped() {
                std::thread::yield_now();
            }
            others.over("t", &stopped);
        });
        assert!(setups.cancel("t"));
        ending.join().unwrap();
        let attempt = Attempt::new(Some("run"));
        setups.begin("t", &attempt, begun());
        assert_eq!(setups.run_of("t").as_deref(), Some("run"));
        setups.keep_going(&attempt);
        assert!(!setups.cancel("t"));
    }

    #[test]
    fn holds_are_counted_and_waiting_ends_with_the_last_or_a_stop() {
        let setups = Arc::new(Setups::default());
        setups.fail("t", "why".into());
        let first = setups.hold("t");
        assert_eq!(setups.failure("t"), None);
        let second = setups.hold("t");
        drop(first);
        assert!(setups.is_held("t"));
        let others = setups.clone();
        let waiting = std::thread::spawn(move || others.released_or_stopped("t"));
        while setups.threads()["t"].waiting == 0 {
            std::thread::yield_now();
        }
        setups.stop_retries("t");
        assert!(waiting.join().unwrap());
        drop(second);
        setups.released("t");
        assert!(!setups.is_held("t"));
        assert!(setups.threads().is_empty());
    }

    #[test]
    fn long_texts_are_cut_with_a_mark() {
        assert_eq!(clamp("abcd", 4), "abcd");
        assert_eq!(clamp("abcde", 4), "abc…");
        assert_eq!(clamp("🚀🚀🚀", 4), "🚀…");
    }
}
