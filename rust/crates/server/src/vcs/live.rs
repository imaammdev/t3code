//! Watched folders: their git status, kept current for every client that
//! looks at them.
//!
//! A folder is looked at once however many clients watch it. Its local status
//! is read again when HEAD or the index moves and after each change made here;
//! its remote status on a timer, which backs off while nothing changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::Stream;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use wire_rpc::{Failure, StreamItem};

use super::fetch::Fetches;
use super::git::{Git, GitError, Output, trim};
use super::{is_no_repository, local_status, without_files};
use crate::paths;
use crate::presence::Presence;
use crate::settings::SettingsStore;
use crate::shell::ShellStore;
use crate::watch::look;

/// Private commits the server keeps for its own use.
const CHECKPOINTS: &str = "refs/t3/orchestration-v2/checkpoints";
/// How many folders nobody watches are remembered.
const MAX_CHECKOUTS: usize = 256;
const LOOK_EVERY: Duration = Duration::from_millis(200);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
const MAX_IDLE: Duration = Duration::from_secs(5 * 60);
const FAILURE_DELAY: Duration = Duration::from_secs(30);
const MAX_FAILURE_DELAY: Duration = Duration::from_secs(15 * 60);
const MAX_RETRY: Duration = Duration::from_secs(30);

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Known {
    local: Option<Value>,
    /// Whether the local status was read with the changes since the base.
    with_changes: bool,
    /// The branch the remote status is of, and that status.
    remote: Option<(Value, Value)>,
    branch: Option<Value>,
}

struct Checkout {
    cwd: String,
    known: Mutex<Known>,
    /// Sent while `known` is held, so that a snapshot and what follows fit.
    changes: broadcast::Sender<Value>,
    branches: broadcast::Sender<Value>,
    local_turn: Mutex<()>,
    remote_turn: Mutex<()>,
    asked: AtomicU64,
    /// The last request that the latest local read began after.
    answered: AtomicU64,
    published: AtomicU64,
    /// The refs revision a poll last saw, 0 before the first.
    revision: AtomicU64,
    watching: AtomicUsize,
    detailed: AtomicUsize,
    polling: AtomicUsize,
    /// The folder as each client that wants its remote status calls it.
    polled_as: Mutex<Vec<String>>,
    wants_changes: AtomicUsize,
    watcher: Mutex<Option<JoinHandle<()>>>,
    poller: Mutex<Option<JoinHandle<()>>>,
}

pub struct Statuses {
    state_dir: PathBuf,
    settings: Arc<SettingsStore>,
    shell: Arc<ShellStore>,
    /// Each with when it was last asked for.
    checkouts: Mutex<HashMap<String, (u64, Arc<Checkout>)>>,
    pub(super) fetches: Arc<Fetches>,
    pub presence: Presence,
}

/// Counts one user of a checkout until it is dropped.
struct Counted(Arc<Checkout>, fn(&Checkout) -> &AtomicUsize);

impl Counted {
    fn new(checkout: &Arc<Checkout>, counter: fn(&Checkout) -> &AtomicUsize) -> Self {
        counter(checkout).fetch_add(1, SeqCst);
        Self(checkout.clone(), counter)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        if (self.1)(&self.0).fetch_sub(1, SeqCst) > 1 {
            return;
        }
        let idle = |counter: &AtomicUsize| counter.load(SeqCst) == 0;
        for (counter, task) in [
            (&self.0.watching, &self.0.watcher),
            (&self.0.polling, &self.0.poller),
        ] {
            let mut task = held(task);
            if idle(counter)
                && let Some(task) = task.take()
            {
                task.abort();
            }
        }
    }
}

/// A client that wants a checkout's remote status, under the name it uses.
struct Polled(Counted, String);

impl Polled {
    fn new(checkout: &Arc<Checkout>, cwd: String) -> Self {
        held(&checkout.polled_as).push(cwd.clone());
        Self(Counted::new(checkout, |checkout| &checkout.polling), cwd)
    }
}

impl Drop for Polled {
    fn drop(&mut self) {
        let mut names = held(&self.0.0.polled_as);
        if let Some(at) = names.iter().position(|name| *name == self.1) {
            names.swap_remove(at);
        }
    }
}

fn no_remote() -> Value {
    json!({
        "hasUpstream": false,
        "aheadCount": 0,
        "behindCount": 0,
        "aheadOfDefaultCount": 0,
        "pr": null,
    })
}

fn merged(local: &Value, remote: Option<&Value>) -> Value {
    let mut status = local.as_object().cloned().unwrap_or_default();
    let remote = remote.filter(|remote| !remote.is_null()).cloned();
    let remote = remote.unwrap_or_else(no_remote);
    status.extend(remote.as_object().cloned().unwrap_or_default());
    status.into()
}

impl Checkout {
    fn publish_local(&self, local: Value, with_changes: bool) -> Value {
        let mut known = held(&self.known);
        let changed = known.local.as_ref() != Some(&local);
        self.publish_branch(&mut known, &local["refName"], &local["isRepo"]);
        let left = (known.remote.as_ref()).is_some_and(|(branch, _)| *branch != local["refName"]);
        if left {
            known.remote = None;
            self.send(json!({ "_tag": "remoteUpdated", "remote": null }));
        }
        known.local = Some(local.clone());
        known.with_changes = with_changes;
        if changed {
            self.send(json!({ "_tag": "localUpdated", "local": local.clone() }));
        }
        local
    }

    fn publish_branch(&self, known: &mut Known, name: &Value, is_repo: &Value) {
        let branch = json!({ "refName": name, "isRepo": is_repo });
        if known.branch.as_ref() != Some(&branch) {
            known.branch = Some(branch.clone());
            self.published.fetch_add(1, SeqCst);
            let _ = self.branches.send(branch);
        }
    }

    fn publish_remote(&self, branch: Value, remote: Value) {
        let mut known = held(&self.known);
        let is_current = known
            .local
            .as_ref()
            .is_some_and(|local| local["refName"] == branch);
        let next = is_current.then_some((branch, remote));
        if known.remote == next {
            return;
        }
        let shown = next
            .as_ref()
            .map_or(Value::Null, |(_, remote)| remote.clone());
        let before = known.remote.as_ref().map(|(_, remote)| remote);
        let changed = before != next.as_ref().map(|(_, remote)| remote);
        known.remote = next;
        if changed {
            self.send(json!({ "_tag": "remoteUpdated", "remote": shown }));
        }
    }

    fn send(&self, event: Value) {
        self.published.fetch_add(1, SeqCst);
        let _ = self.changes.send(event);
    }

    fn status(&self) -> Value {
        let known = held(&self.known);
        let local = known.local.clone().unwrap_or_else(super::no_repository);
        merged(&local, known.remote.as_ref().map(|(_, remote)| remote))
    }
}

impl Statuses {
    pub fn new(state_dir: &Path, settings: Arc<SettingsStore>, shell: Arc<ShellStore>) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            settings,
            shell,
            checkouts: Mutex::default(),
            fetches: Arc::default(),
            presence: Presence::default(),
        }
    }

    fn git<'a>(&'a self, cwd: &'a str) -> Git<'a> {
        Git {
            cwd,
            ceiling: self.state_dir.parent(),
        }
    }

    fn checkout(&self, cwd: &str) -> Arc<Checkout> {
        let cwd = paths::real(cwd).unwrap_or_else(|_| cwd.to_owned());
        let mut checkouts = held(&self.checkouts);
        let now = 1 + checkouts.values().map(|(used, _)| *used).max().unwrap_or(0);
        if let Some((used, checkout)) = checkouts.get_mut(&cwd) {
            *used = now;
            return checkout.clone();
        }
        if checkouts.len() >= MAX_CHECKOUTS {
            let idle = checkouts
                .iter()
                .filter(|(_, (_, checkout))| Arc::strong_count(checkout) == 1);
            let oldest = idle.min_by_key(|(_, (used, _))| *used);
            if let Some(oldest) = oldest.map(|(cwd, _)| cwd.clone()) {
                checkouts.remove(&oldest);
            }
        }
        let checkout = Arc::new(Checkout {
            cwd: cwd.clone(),
            known: Mutex::default(),
            changes: broadcast::channel(64).0,
            branches: broadcast::channel(64).0,
            local_turn: Mutex::default(),
            remote_turn: Mutex::default(),
            asked: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            published: AtomicU64::new(0),
            revision: AtomicU64::new(0),
            watching: AtomicUsize::new(0),
            detailed: AtomicUsize::new(0),
            polling: AtomicUsize::new(0),
            polled_as: Mutex::default(),
            wants_changes: AtomicUsize::new(0),
            watcher: Mutex::default(),
            poller: Mutex::default(),
        });
        checkouts.insert(cwd, (now, checkout.clone()));
        checkout
    }

    /// Reads the local status and tells every watcher what changed. Requests
    /// that wait for one read share the next.
    fn refresh_local(&self, checkout: &Checkout) -> Result<Value, GitError> {
        let ticket = checkout.asked.fetch_add(1, SeqCst) + 1;
        let _turn = held(&checkout.local_turn);
        let wants_changes = || checkout.wants_changes.load(SeqCst) > 0;
        if checkout.answered.load(SeqCst) >= ticket {
            let known = held(&checkout.known);
            if let Some(local) = &known.local
                && (known.with_changes || !wants_changes())
            {
                return Ok(local.clone());
            }
        }
        let started = checkout.asked.load(SeqCst);
        let mut with_changes = wants_changes();
        let mut local = local_status(&self.state_dir, &checkout.cwd, with_changes)?;
        if !with_changes && wants_changes() {
            with_changes = true;
            local = local_status(&self.state_dir, &checkout.cwd, true)?;
        }
        checkout.answered.store(started, SeqCst);
        Ok(checkout.publish_local(local, with_changes))
    }

    /// Fetches the remote a branch follows, unless that was just done.
    fn fetch_followed(&self, git: &Git<'_>, head: &str) -> Result<(), GitError> {
        const OPERATION: &str = "GitVcsDriver.statusDetailsRemote.branch";
        let format = "--format=%(upstream:remotename)";
        let followed = git.run(OPERATION, &["for-each-ref", format, head])?;
        let remote = trim(&followed.stdout);
        if followed.ok()
            && !remote.is_empty()
            && remote != "."
            && let Some(common_dir) = git.common_dir()?
        {
            self.fetches.refresh(&common_dir, remote);
        }
        Ok(())
    }

    /// As above for the checked-out branch, before it is acted on.
    pub fn fetch_for_action(&self, cwd: &str) {
        let git = self.git(cwd);
        if let Ok(Some(branch)) = git.current_branch() {
            let _ = self.fetch_followed(&git, &format!("refs/heads/{branch}"));
        }
    }

    /// The local status as it is known, unless it may be out of date: nobody
    /// watched until now, or another branch is checked out.
    fn known_local(&self, checkout: &Checkout, first: bool) -> Result<Value, GitError> {
        let local = {
            let known = held(&checkout.known);
            let wants_changes = checkout.wants_changes.load(SeqCst) > 0;
            let usable = !first && (known.with_changes || !wants_changes);
            known.local.clone().filter(|_| usable)
        };
        if let Some(local) = local {
            let branch = self.git(&checkout.cwd).current_branch().unwrap_or(None);
            if Value::from(branch) == local["refName"] {
                return Ok(local);
            }
        }
        self.refresh_local(checkout)
    }

    /// The branch, and how it stands to what it follows. `null` where there is
    /// no repository.
    fn read_remote(&self, cwd: &str, fetch: bool) -> Result<(Value, Value), GitError> {
        const OPERATION: &str = "GitVcsDriver.statusDetailsRemote.branch";
        let git = self.git(cwd);
        let args = ["rev-parse", "--symbolic-full-name", "HEAD"];
        let found = match git.run(OPERATION, &args) {
            Err(error) if error.missing_folder => return Ok((Value::Null, Value::Null)),
            found => found?,
        };
        if !found.ok() && is_no_repository(&found.stderr) {
            return Ok((Value::Null, Value::Null));
        }
        let mut head = trim(&found.stdout).to_owned();
        if !found.ok() {
            head = String::new();
        }
        let branch = match head.strip_prefix("refs/heads/") {
            Some(name) => Some(name.to_owned()),
            None => git.current_branch()?,
        };
        if fetch && head.starts_with("refs/") {
            self.fetch_followed(&git, &head)?;
        }
        let on_branch = branch.as_deref().filter(|_| !head.is_empty());
        let followed =
            on_branch.map_or("@{upstream}".into(), |name| format!("{name}@{{upstream}}"));
        let args = ["rev-parse", "--symbolic-full-name", &followed];
        let upstream = git.run("GitVcsDriver.readCurrentUpstreamRef", &args)?;
        let has_upstream = upstream.ok() && !trim(&upstream.stdout).is_empty();
        let (mut ahead, mut behind) = (0, 0);
        if has_upstream {
            let from = on_branch.map_or("HEAD", |_| &head);
            let range = format!("{from}...{followed}");
            let counted = git.run(
                "GitVcsDriver.statusDetailsRemote.divergence",
                &["rev-list", "--left-right", "--count", &range],
            )?;
            let mut counts = counted.stdout.split_whitespace().map(str::parse::<u64>);
            if let (true, Some(Ok(left)), Some(Ok(right))) =
                (counted.ok(), counts.next(), counts.next())
            {
                (ahead, behind) = (left, right);
            }
        } else if let Some(branch) = &branch {
            ahead = ahead_of_base(&git, branch, on_branch.map_or("HEAD", |_| &head));
        }
        let remotes = git.remotes().unwrap_or_default();
        let default = match remotes.is_empty() {
            true => None,
            false => git.default_branch(&remotes).unwrap_or(None),
        };
        let is_default = |name: &str| match &default {
            Some(default) => name == default,
            None => matches!(name, "main" | "master"),
        };
        let ahead_of_default = match branch.as_deref().filter(|name| !is_default(name)) {
            Some(_) if !has_upstream => ahead,
            Some(name) => ahead_of_base(&git, name, "HEAD"),
            None => 0,
        };
        let remote = json!({
            "hasUpstream": has_upstream,
            "aheadCount": ahead,
            "behindCount": behind,
            "aheadOfDefaultCount": ahead_of_default,
            // Only the remote's host could tell, and it is not asked.
            "pr": null,
        });
        Ok((branch.into(), remote))
    }

    fn fetch_interval(&self) -> Duration {
        self.settings.get_or_careful().git_fetch_interval()
    }

    /// Reads the remote status again. A poll also reads the local one when a
    /// ref moved since it last did, as a base may have.
    fn refresh_remote(
        &self,
        checkout: &Checkout,
        fetch: bool,
        polled: Option<&mut Option<String>>,
    ) -> Result<(), GitError> {
        let _turn = held(&checkout.remote_turn);
        let (branch, mut remote) = self.read_remote(&checkout.cwd, fetch)?;
        let git = self.git(&checkout.cwd);
        let common_dir = git.common_dir().unwrap_or(None);
        if let (Some(common_dir), true) = (&common_dir, polled.is_some()) {
            // Tells an open branch list when to load again.
            let revision = self.fetches.revision(common_dir);
            checkout.revision.store(revision, SeqCst);
        }
        let revision = checkout.revision.load(SeqCst);
        if let Some(fields) = remote.as_object_mut().filter(|_| revision > 0) {
            fields.insert("refsRevision".into(), revision.into());
        }
        if fetch && self.pull_automatically(checkout, &branch, &remote)? {
            return Ok(());
        }
        let known = |checkout: &Checkout| {
            let known = held(&checkout.known);
            known.local.as_ref().map(|local| local["refName"].clone())
        };
        let mut reread = known(checkout).as_ref() != Some(&branch);
        if let Some(seen) = polled {
            let refs = self.refs(&checkout.cwd);
            reread |= refs.is_none() || *seen != refs;
            *seen = refs;
        }
        if reread {
            self.refresh_local(checkout)?;
        }
        checkout.publish_remote(branch, remote);
        Ok(())
    }

    /// Whether a project that asks for it was pulled, which only happens to a
    /// clean default branch that is behind.
    fn pull_automatically(
        &self,
        checkout: &Checkout,
        branch: &Value,
        remote: &Value,
    ) -> Result<bool, GitError> {
        let count = |name: &str| remote[name].as_u64().unwrap_or(0);
        if branch.is_null()
            || remote["hasUpstream"] != true
            || count("aheadCount") > 0
            || count("behindCount") == 0
            || !self.pulls_automatically(&checkout.cwd)
        {
            return Ok(false);
        }
        let local = self.refresh_local(checkout)?;
        if local["isDefaultRef"] != true
            || local["hasWorkingTreeChanges"] == true
            || local["refName"] != *branch
        {
            return Ok(false);
        }
        if let Err(error) = self.git(&checkout.cwd).pull() {
            eprintln!("Automatic project pull failed: {}", error.error["detail"]);
        }
        self.refresh_local(checkout)?;
        let (branch, remote) = self.read_remote(&checkout.cwd, false)?;
        checkout.publish_remote(branch, remote);
        Ok(true)
    }

    fn pulls_automatically(&self, cwd: &str) -> bool {
        let projects = self.shell.project_rows().unwrap_or_default();
        let project = projects.iter().find(|project| {
            let root = project["workspaceRoot"].as_str().unwrap_or_default();
            root == cwd || paths::real(root).is_ok_and(|root| root == cwd)
        });
        let Some(id) = project.and_then(|project| project["id"].as_str()) else {
            return false;
        };
        let settings = self.settings.get_or_careful();
        let own = &settings.get("projectSettingsOverrides")[id]["defaultAutoPull"];
        match own.is_null() {
            true => settings.get("defaultAutoPull") == true,
            false => own == true,
        }
    }

    /// Every ref and what it points at, for telling whether any moved.
    fn refs(&self, cwd: &str) -> Option<String> {
        const OPERATION: &str = "GitVcsDriver.readBranchPickerRefs";
        let git = self.git(cwd);
        let exclude = format!("--exclude={CHECKPOINTS}/**");
        let args = [
            "for-each-ref",
            "--include-root-refs",
            "--format=%(objectname) %(refname)",
            &exclude,
            "HEAD",
            "refs/",
        ];
        let usable = |found: &Output| {
            found.ok() && !found.stdout.is_empty() && found.stderr.trim().is_empty()
        };
        let mut found = git.run(OPERATION, &args).ok()?;
        if !usable(&found) {
            // Older versions of git know no `--include-root-refs`.
            found = git.run(OPERATION, &["show-ref", "--head"]).ok()?;
            if !usable(&found) {
                return None;
            }
            let kept = found.stdout.split_inclusive('\n');
            let private = format!(" {CHECKPOINTS}/");
            found.stdout = kept.filter(|line| !line.contains(&private)).collect();
        }
        let head = git
            .run(OPERATION, &["symbolic-ref", "--quiet", "HEAD"])
            .ok()?;
        if !head.ok() && head.code != 1 {
            return None;
        }
        let common_dir = git.common_dir().ok()??;
        let shallow = std::fs::read_to_string(format!("{common_dir}/shallow")).unwrap_or_default();
        Some(format!("{}\0{}\0{shallow}", found.stdout, head.stdout))
    }

    fn refs_digest(&self, cwd: &str) -> Option<String> {
        let refs = self.refs(cwd)?;
        let git = self.git(cwd);
        let common_dir = git.common_dir().ok()??;
        let mut worktrees: Vec<String> = super::refs::occupied(&git, &common_dir)
            .into_iter()
            .map(|(branch, path)| json!([branch, path]).to_string())
            .collect();
        worktrees.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let digest = Sha256::digest(format!("{refs}\0{}", worktrees.join("\n")));
        Some(hex::encode(digest)[..32].to_owned())
    }

    /// `vcs.refreshStatus`.
    pub fn refresh(&self, cwd: &str, local_only: bool) -> Result<Value, GitError> {
        let checkout = self.checkout(cwd);
        let _changes = Counted::new(&checkout, |checkout| &checkout.wants_changes);
        self.refresh_local(&checkout)?;
        if !local_only {
            self.refresh_remote(&checkout, !self.fetch_interval().is_zero(), None)?;
        }
        let mut status = checkout.status();
        if let Some(digest) = self.refs_digest(&checkout.cwd) {
            status["refsDigest"] = digest.into();
        }
        Ok(status)
    }

    /// Notes that refs were changed here.
    pub fn refs_moved(&self, cwd: &str) {
        if let Ok(Some(common_dir)) = self.git(cwd).common_dir() {
            self.fetches.bump(&common_dir);
        }
    }

    /// Brings watchers up to date after a change made here. What fails leaves
    /// the change made, so it is only noted.
    pub fn changed(&self, cwd: &str) {
        if let Err(error) = self.refresh(cwd, false) {
            eprintln!("{cwd}: {}", error.error["detail"]);
        }
    }

    pub fn changed_locally(&self, cwd: &str) {
        let checkout = self.checkout(cwd);
        if let Err(error) = self.refresh_local(&checkout) {
            eprintln!("{cwd}: {}", error.error["detail"]);
        }
    }

    /// As `changed`, returning once the new branch is out; the remote half
    /// follows.
    pub fn checked_out(self: &Arc<Self>, cwd: &str) {
        self.changed_locally(cwd);
        let (statuses, cwd) = (self.clone(), cwd.to_owned());
        std::thread::spawn(move || {
            let checkout = statuses.checkout(&cwd);
            let fetch = !statuses.fetch_interval().is_zero();
            if let Err(error) = statuses.refresh_remote(&checkout, fetch, None) {
                eprintln!("{cwd}: {}", error.error["detail"]);
            }
        });
    }

    /// `vcs.refreshBranch`: reads only which branch is checked out.
    pub fn refresh_branch(&self, cwd: &str) -> Result<Value, GitError> {
        let checkout = self.checkout(cwd);
        self.read_branch(&checkout)
    }

    fn read_branch(&self, checkout: &Checkout) -> Result<Value, GitError> {
        let git = self.git(&checkout.cwd);
        let branch = match git.current_branch() {
            Err(error) if error.missing_folder => None,
            branch => branch?,
        };
        let is_repo = branch.is_some() || git.root().unwrap_or(None).is_some();
        let mut known = held(&checkout.known);
        checkout.publish_branch(&mut known, &branch.into(), &is_repo.into());
        Ok(known.branch.clone().unwrap_or_default())
    }

    /// The files that git changes when HEAD moves or something is staged.
    fn head_files(&self, cwd: &str) -> Option<Vec<PathBuf>> {
        let git = self.git(cwd);
        let args = ["rev-parse", "--absolute-git-dir"];
        let found = git.run("GitVcsDriver.headPath", &args).ok()?;
        let folder = PathBuf::from(trim(&found.stdout));
        if !found.ok() || !folder.is_absolute() {
            return None;
        }
        let common = PathBuf::from(git.common_dir().ok()??);
        Some(vec![
            folder.join("HEAD"),
            folder.join("index"),
            // Every move of the branch under HEAD is logged.
            folder.join("logs/HEAD"),
            folder.join("reftable/tables.list"),
            common.join("reftable/tables.list"),
        ])
    }

    /// Reads the status again whenever the checkout moves, made here or not.
    async fn follow_head(
        self: Arc<Self>,
        checkout: Arc<Checkout>,
        ready: Arc<tokio::sync::Notify>,
    ) {
        let find = |statuses: Arc<Self>, cwd: String| async move {
            let found = tokio::task::spawn_blocking(move || statuses.head_files(&cwd));
            found.await.unwrap_or(None)
        };
        let dot_git = Path::new(&checkout.cwd).join(".git");
        let mut files = find(self.clone(), checkout.cwd.clone()).await;
        let state = |files: &Option<Vec<PathBuf>>| {
            (files.iter().flatten().map(|file| look(file))).collect::<Vec<_>>()
        };
        let mut seen = state(&files);
        ready.notify_one();
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if files.is_none() {
                if !dot_git.exists() {
                    continue;
                }
                files = find(self.clone(), checkout.cwd.clone()).await;
                if files.is_none() {
                    continue;
                }
            } else {
                let now = state(&files);
                if now == seen {
                    continue;
                }
                if now.iter().all(Option::is_none) {
                    files = None;
                }
            }
            seen = state(&files);
            let mut pause = Duration::from_secs(1);
            loop {
                let (statuses, moved) = (self.clone(), checkout.clone());
                let read = tokio::task::spawn_blocking(move || statuses.head_moved(&moved));
                match read.await {
                    Ok(Err(_)) => tokio::time::sleep(pause).await,
                    _ => break,
                }
                pause = (pause * 2).min(MAX_RETRY);
            }
        }
    }

    fn head_moved(&self, checkout: &Checkout) -> Result<(), GitError> {
        self.read_branch(checkout)?;
        if checkout.detailed.load(SeqCst) == 0 {
            return Ok(());
        }
        let had_remote = held(&checkout.known).remote.is_some();
        self.refresh_local(checkout)?;
        match had_remote {
            true => self.refresh_remote(checkout, false, None),
            false => Ok(()),
        }
    }

    /// Whether a client looks at a checkout, so that asking its remote pays.
    fn is_seen(&self, checkout: &Checkout) -> bool {
        let rules = self.settings.get_or_careful().watching();
        let names = held(&checkout.polled_as);
        (names.iter()).any(|cwd| self.presence.watches_status(cwd, &rules))
    }

    async fn poll(self: Arc<Self>, checkout: Arc<Checkout>) {
        let known = held(&checkout.known).remote.is_some();
        let mut first = !known;
        let mut refs = None;
        let (mut idle, mut ticks, mut failures) = (0u32, 0u32, 0u32);
        let mut published = 0;
        if known {
            let interval = self.fetch_interval();
            let wait = if interval.is_zero() {
                DEFAULT_INTERVAL
            } else {
                interval
            };
            tokio::time::sleep(wait).await;
        }
        loop {
            let configured = self.fetch_interval();
            let interval = if configured.is_zero() {
                DEFAULT_INTERVAL
            } else {
                configured
            };
            ticks += 1;
            let most = (MAX_IDLE.as_millis() / interval.as_millis().max(1)).max(1);
            let wait_for = 2u128.saturating_pow(idle).min(most);
            let still = checkout.published.load(SeqCst) == published;
            if !first && (configured.is_zero() || (still && u128::from(ticks) < wait_for)) {
                tokio::time::sleep(interval).await;
                continue;
            }
            if !first && !self.is_seen(&checkout) {
                tokio::time::sleep(interval).await;
                continue;
            }
            let (statuses, polled) = (self.clone(), checkout.clone());
            let mut seen = refs.take();
            let read = tokio::task::spawn_blocking(move || {
                let fetch = !configured.is_zero();
                let read = statuses.refresh_remote(&polled, fetch, Some(&mut seen));
                (read.map_err(|error| error.error), seen)
            });
            ticks = 0;
            let now = checkout.published.load(SeqCst);
            match read.await {
                Ok((Ok(()), seen)) => {
                    refs = seen;
                    first = false;
                    failures = 0;
                    let now = checkout.published.load(SeqCst);
                    idle = if now == published {
                        (idle + 1).min(30)
                    } else {
                        0
                    };
                    published = now;
                    tokio::time::sleep(interval).await;
                }
                failed => {
                    if let Ok((Err(error), _)) = failed {
                        eprintln!("{}: {}", checkout.cwd, error["detail"]);
                    }
                    (idle, published) = (0, now);
                    let backoff = FAILURE_DELAY * 2u32.saturating_pow(failures.min(8));
                    failures += 1;
                    tokio::time::sleep(backoff.min(MAX_FAILURE_DELAY).max(interval)).await;
                }
            }
        }
    }

    async fn watch(self: &Arc<Self>, checkout: &Arc<Checkout>) -> Counted {
        let watched = Counted::new(checkout, |checkout| &checkout.watching);
        let ready = Arc::new(tokio::sync::Notify::new());
        let started = {
            let mut watcher = held(&checkout.watcher);
            let start = watcher.is_none();
            if start {
                let follow = self.clone().follow_head(checkout.clone(), ready.clone());
                *watcher = Some(tokio::spawn(follow));
            }
            start
        };
        if started {
            ready.notified().await;
        }
        watched
    }

    /// `subscribeVcsStatus`: the status now, then each change.
    pub fn subscribe(
        self: &Arc<Self>,
        sent: Result<Value, Failure>,
    ) -> impl Stream<Item = StreamItem> + Send + use<> {
        let statuses = self.clone();
        async_stream(move |out| async move {
            let sent = sent.map_err(Ended::Failed)?;
            let cwd = sent["cwd"].as_str().unwrap_or_default().to_owned();
            let with_remote = sent["includeRemote"] != false;
            let omit_files = sent["omitWorkingTreeFiles"] == true;
            let shown = move |mut event: Value| {
                if omit_files && let Some(local) = event.get_mut("local") {
                    *local = without_files(local);
                }
                event
            };
            let (found, asked) = (statuses.clone(), cwd.clone());
            let checkout = blocking(move || Ok(found.checkout(&asked))).await?;
            let first = checkout.detailed.load(SeqCst) == 0;
            let _detailed = Counted::new(&checkout, |checkout| &checkout.detailed);
            let _changes =
                with_remote.then(|| Counted::new(&checkout, |checkout| &checkout.wants_changes));
            let _watched = statuses.watch(&checkout).await;
            let (reader, read) = (statuses.clone(), checkout.clone());
            blocking(move || reader.known_local(&read, first)).await?;
            let (mut changes, snapshot) = {
                let known = held(&checkout.known);
                let remote = known.remote.as_ref().map(|(_, remote)| remote.clone());
                let snapshot =
                    json!({ "_tag": "snapshot", "local": known.local, "remote": remote });
                (checkout.changes.subscribe(), snapshot)
            };
            out.send(shown(snapshot)).await?;
            let _polled = with_remote.then(|| {
                let polled = Polled::new(&checkout, cwd);
                let mut poller = held(&checkout.poller);
                if poller.is_none() {
                    *poller = Some(tokio::spawn(statuses.clone().poll(checkout.clone())));
                }
                drop(poller);
                polled
            });
            loop {
                match changes.recv().await {
                    Ok(event) => out.send(shown(event)).await?,
                    // Too far behind: the state is sent whole, the remote half
                    // cleared first so that no two branches are mixed.
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (local, remote) = {
                            let known = held(&checkout.known);
                            changes = changes.resubscribe();
                            let remote = known.remote.as_ref().map(|(_, remote)| remote.clone());
                            (known.local.clone(), remote)
                        };
                        out.send(json!({ "_tag": "remoteUpdated", "remote": null }))
                            .await?;
                        out.send(shown(json!({ "_tag": "localUpdated", "local": local })))
                            .await?;
                        if let Some(remote) = remote.filter(|remote| !remote.is_null()) {
                            out.send(json!({ "_tag": "remoteUpdated", "remote": remote }))
                                .await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Err(Ended::Gone),
                }
            }
        })
    }

    /// `subscribeVcsBranch`: the branch now, then each one checked out.
    pub fn subscribe_branch(
        self: &Arc<Self>,
        sent: Result<Value, Failure>,
    ) -> impl Stream<Item = StreamItem> + Send + use<> {
        let statuses = self.clone();
        async_stream(move |out| async move {
            let sent = sent.map_err(Ended::Failed)?;
            let cwd = sent["cwd"].as_str().unwrap_or_default().to_owned();
            let found = statuses.clone();
            let checkout = blocking(move || Ok(found.checkout(&cwd))).await?;
            let _watched = statuses.watch(&checkout).await;
            let mut changes = checkout.branches.subscribe();
            let (reader, read) = (statuses.clone(), checkout.clone());
            let mut last = blocking(move || reader.read_branch(&read)).await?;
            out.send(last.clone()).await?;
            loop {
                let next = match changes.recv().await {
                    Ok(next) => next,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        held(&checkout.known).branch.clone().unwrap_or_default()
                    }
                    Err(broadcast::error::RecvError::Closed) => return Err(Ended::Gone),
                };
                if next != last {
                    last = next.clone();
                    out.send(next).await?;
                }
            }
        })
    }
}

pub(super) fn ahead_of_base(git: &Git<'_>, branch: &str, head: &str) -> u64 {
    let Ok(Some(base)) = git.base_of(branch, false) else {
        return 0;
    };
    let range = format!("{}..{head}", base.reference);
    let args = ["rev-list", "--count", "--end-of-options", &range];
    let counted = git.run("GitVcsDriver.computeAheadCountAgainstBase", &args);
    let counted = counted.ok().filter(|counted| counted.ok());
    counted
        .and_then(|counted| counted.stdout.trim().parse().ok())
        .unwrap_or(0)
}

/// Why a subscription ends.
enum Ended {
    Gone,
    Failed(Failure),
}

impl From<GitError> for Ended {
    fn from(error: GitError) -> Self {
        Self::Failed(Failure::Fail(error.error))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, GitError> + Send + 'static,
) -> Result<T, Ended> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done.map_err(Ended::from),
        Err(_) => Err(Ended::Gone),
    }
}

/// Where a subscription puts its items.
struct Out(tokio::sync::mpsc::Sender<StreamItem>);

impl Out {
    async fn send(&self, item: Value) -> Result<(), Ended> {
        self.0.send(Ok(item)).await.map_err(|_| Ended::Gone)
    }
}

/// Runs a subscription for as long as its stream is listened to.
fn async_stream<Fut>(
    run: impl FnOnce(Arc<Out>) -> Fut + Send + 'static,
) -> impl Stream<Item = StreamItem> + Send
where
    Fut: Future<Output = Result<(), Ended>> + Send + 'static,
{
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let last = sender.clone();
    let running = run(Arc::new(Out(sender)));
    let task = futures::stream::once(async move {
        if let Err(Ended::Failed(error)) = running.await {
            let _ = last.send(Err(error)).await;
        }
        drop(last);
        None
    });
    let items = futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (Some(item), receiver))
    });
    use futures::StreamExt;
    futures::stream::select(task, items).filter_map(std::future::ready)
}
