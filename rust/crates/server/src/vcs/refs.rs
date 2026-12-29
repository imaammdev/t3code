//! `vcs.listRefs`, and making, switching and pulling branches.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use icu_normalizer::DecomposingNormalizerBorrowed;
use serde_json::{Map, Value, json};

use super::compare_names;
use super::container::worktree_records;
use super::git::{
    Git, GitError, Input, Output, Rule, error, failed, reason, reason_detail, told, trim,
};
use crate::paths::resolve;

const DEFAULT_LIMIT: usize = 100;
/// A checkout or a pull that is ended midway leaves half of the files changed.
pub(super) const UNLIMITED: Duration = Duration::from_secs(24 * 60 * 60);
const CONFIG_LOCK_RETRIES: usize = 10;
const CONFIG_LOCK_PAUSE: Duration = Duration::from_millis(50);

/// The error of a command that was refused before git ran.
pub fn unrun(operation: &str, command: &str, cwd: &str, detail: &str) -> GitError {
    let mut refused = error(operation, cwd, detail);
    refused.error["command"] = command.into();
    refused
}

fn like_an_option(operation: &str, cwd: &str, name: &str) -> Result<(), GitError> {
    match name != "-" && name.starts_with('-') {
        true => Err(error(operation, cwd, "Ref names cannot start with '-'.")),
        false => Ok(()),
    }
}

fn a_revision(operation: &str, cwd: &str, name: &str) -> Result<(), GitError> {
    match name.contains("@{") {
        true => Err(unrun(
            operation,
            "git branch",
            cwd,
            "Branch names cannot contain '@{'.",
        )),
        false => Ok(()),
    }
}

/// A remote's name and its branch, from `<remote>/<branch>`. Longer names win,
/// as a remote's name may hold a slash.
pub fn split_remote<'a>(name: &'a str, remotes: &[String]) -> Option<(String, &'a str)> {
    let mut remotes: Vec<&String> = remotes.iter().collect();
    remotes.sort_by_key(|name| std::cmp::Reverse(name.encode_utf16().count()));
    let name = trim(name);
    let (remote, branch) = remotes.into_iter().find_map(|remote| {
        let branch = name.strip_prefix(remote.as_str())?.strip_prefix('/')?;
        Some((remote.clone(), branch))
    })?;
    (!branch.is_empty()).then_some((remote, branch))
}

/// Which worktree has each branch, or rebases or bisects it.
pub(super) fn occupied(git: &Git<'_>, common_dir: &str) -> HashMap<String, String> {
    let records = worktree_records(git, "GitVcsDriver.readWorktreeBranchPaths");
    let mut held = Vec::new();
    for record in records.unwrap_or_default() {
        let has = |name: &str| {
            let with_reason = format!("{name} ");
            (record.iter()).any(|line| line == name || line.starts_with(&with_reason))
        };
        let Some(path) = record
            .iter()
            .find_map(|line| line.strip_prefix("worktree "))
        else {
            continue;
        };
        if has("prunable") {
            continue;
        }
        let branch = record
            .iter()
            .find_map(|line| line.strip_prefix("branch refs/heads/"))
            .map(str::to_owned)
            .or_else(|| has("detached").then(|| operation_branch(path)).flatten());
        held.extend(branch.map(|branch| (branch, resolve(path, ""))));
    }
    let existing = held
        .into_iter()
        // Without core.worktree git names a separate git folder as a checkout.
        .filter(|(_, path)| path != common_dir && Path::new(path).exists());
    existing.collect()
}

/// The branch a detached checkout is in the middle of rebasing or bisecting.
fn operation_branch(worktree: &str) -> Option<String> {
    let read = |path: String| {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        trim(&text).to_owned()
    };
    let named = format!("{worktree}/.git");
    let folder = match read(named.clone()).strip_prefix("gitdir: ") {
        Some(target) => resolve(worktree, target),
        None => named,
    };
    let rebased = ["rebase-merge", "rebase-apply"].iter().find_map(|state| {
        let name = read(format!("{folder}/{state}/head-name"));
        name.strip_prefix("refs/heads/").map(str::to_owned)
    });
    rebased.or_else(|| Some(read(format!("{folder}/BISECT_START"))).filter(|name| !name.is_empty()))
}

fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}')
}

/// Whether a ref's name holds what was typed, with or without its accents.
fn matcher(query: &str) -> impl Fn(&str) -> bool {
    let fold = |text: &str| text.to_lowercase().replace('ς', "σ");
    let decompose = |text: &str| {
        DecomposingNormalizerBorrowed::new_nfd()
            .normalize(text)
            .into_owned()
    };
    let plain = move |text: &str| {
        let text = decompose(text);
        fold(&text.chars().filter(|c| !is_mark(*c)).collect::<String>())
    };
    let literal = fold(query);
    let decomposed = fold(&decompose(query));
    let unaccented = plain(query);
    move |name| {
        if name.is_ascii() {
            return name.to_lowercase().contains(&unaccented);
        }
        fold(name).contains(&literal)
            || fold(&decompose(name)).contains(&decomposed)
            || plain(name).contains(&unaccented)
    }
}

struct Listed {
    name: String,
    remote: Option<String>,
    is_remote: bool,
    is_default: bool,
    current: bool,
    worktree: Option<String>,
    upstream: String,
    date: i64,
}

impl Listed {
    fn to_json(&self) -> Value {
        let mut shown = Map::new();
        shown.insert("name".into(), self.name.as_str().into());
        shown.insert("isRemote".into(), self.is_remote.into());
        if let Some(remote) = &self.remote {
            shown.insert("remoteName".into(), remote.as_str().into());
        }
        if !self.upstream.is_empty() {
            shown.insert("upstreamRef".into(), self.upstream.as_str().into());
        }
        shown.insert("current".into(), self.current.into());
        shown.insert("isDefault".into(), self.is_default.into());
        shown.insert("worktreePath".into(), self.worktree.as_deref().into());
        shown.into()
    }
}

pub fn no_refs() -> Value {
    json!({
        "refs": [],
        "isRepo": false,
        "hasPrimaryRemote": false,
        "nextCursor": null,
        "totalCount": 0,
    })
}

impl Git<'_> {
    /// A folder git tells of in full, without a link on the way.
    fn folder(&self, flag: &str) -> Result<Option<String>, GitError> {
        const OPERATION: &str = "GitVcsDriver.resolveRepositoryPaths";
        let found = self.run(OPERATION, &["rev-parse", "--path-format=absolute", flag])?;
        let line = found.stdout.strip_suffix('\n').unwrap_or(&found.stdout);
        Ok((found.ok() && line.starts_with('/')).then(|| resolve(line, "")))
    }

    /// Where every worktree of the repository keeps its refs.
    pub fn common_dir(&self) -> Result<Option<String>, GitError> {
        self.folder("--git-common-dir")
    }

    pub fn root(&self) -> Result<Option<String>, GitError> {
        self.folder("--show-toplevel")
    }

    /// The checked-out branch, even before it has a commit.
    pub fn current_branch(&self) -> Result<Option<String>, GitError> {
        let args = ["symbolic-ref", "--quiet", "HEAD"];
        let found = self.run("GitVcsDriver.listRefs.currentBranch", &args)?;
        let name = trim(&found.stdout).strip_prefix("refs/heads/");
        Ok(name
            .filter(|name| found.ok() && !name.is_empty())
            .map(str::to_owned))
    }

    /// A branch in full: git refuses a name that a tag shares.
    pub fn qualified(&self, name: &str) -> Result<String, GitError> {
        Ok(match !name.starts_with("refs/") && self.has_branch(name)? {
            true => format!("refs/heads/{name}"),
            false => name.to_owned(),
        })
    }

    /// Runs a write of the shared config again while another git holds it.
    pub fn write_config(&self, operation: &str, args: &[&str]) -> Result<Output, GitError> {
        let mut tries = 0;
        loop {
            match self.check(operation, args) {
                Err(error)
                    if error.error["reason"] == "config_locked" && tries < CONFIG_LOCK_RETRIES =>
                {
                    tries += 1;
                    std::thread::sleep(CONFIG_LOCK_PAUSE);
                }
                done => return done,
            }
        }
    }

    pub fn list_refs(&self, sent: &Value) -> Result<Value, GitError> {
        let Some(common_dir) = self.common_dir()? else {
            return Ok(no_refs());
        };
        let root = self.root()?;
        let current = self.current_branch().unwrap_or(None);
        let held = occupied(self, &common_dir);
        let format = "--format=%(refname)%09%(committerdate:unix)%09%(symref)%09%(upstream)";
        let args = ["for-each-ref", format, "refs/heads", "refs/remotes"];
        let detail = "Git ref snapshot enumeration failed.";
        let operation = "GitVcsDriver.listRefs.snapshotRefs";
        let found = self.check_with(operation, &args, Input::default(), Some(detail))?;
        let remotes = self.remotes().unwrap_or_default();
        let default = self.default_branch(&remotes).unwrap_or(None);
        let default_remote = match remotes.first() {
            Some(first) if !remotes.iter().any(|name| name == "origin") => first,
            _ => "origin",
        };
        let is_default = |name: &str| default.as_deref() == Some(name);

        let (mut locals, mut others) = (Vec::new(), Vec::new());
        for line in found.stdout.split('\n').filter(|line| !line.is_empty()) {
            let fields: Vec<&str> = line.split('\t').collect();
            let field = |at: usize| fields.get(at).copied().unwrap_or_default();
            if !field(2).is_empty() {
                continue;
            }
            let date = field(1).parse().unwrap_or(0);
            if let Some(name) = field(0).strip_prefix("refs/heads/") {
                locals.push(Listed {
                    name: name.to_owned(),
                    remote: None,
                    is_remote: false,
                    is_default: is_default(name),
                    current: current.as_deref() == Some(name),
                    worktree: held.get(name).cloned(),
                    upstream: field(3).to_owned(),
                    date,
                });
            } else if let Some(name) = field(0).strip_prefix("refs/remotes/") {
                let split = split_remote(name, &remotes);
                others.push(Listed {
                    name: name.to_owned(),
                    is_default: split.as_ref().is_some_and(|(remote, branch)| {
                        remote == default_remote && is_default(branch)
                    }),
                    remote: split.map(|(remote, _)| remote),
                    is_remote: true,
                    current: false,
                    worktree: None,
                    upstream: String::new(),
                    date,
                });
            }
        }
        for list in [&mut locals, &mut others] {
            list.sort_by(|a, b| {
                (b.date.cmp(&a.date)).then_with(|| compare_names(&a.name, &b.name))
            });
        }
        let busy = match (&current, &root) {
            (None, Some(root)) => operation_branch(root),
            _ => None,
        };
        if let Some(root) = &root {
            for local in &mut locals {
                if local.current || busy.as_ref() == Some(&local.name) {
                    local.worktree = Some(root.clone());
                } else if local.worktree.as_ref() == Some(root) {
                    local.worktree = None;
                }
            }
        }

        let only = sent["refKind"].as_str();
        let everything = sent["includeMatchingRemoteRefs"] == true;
        let names: HashSet<&str> = locals.iter().map(|local| local.name.as_str()).collect();
        let shadowed = |listed: &Listed| {
            let short = listed.name.split_once('/').map(|(_, short)| short);
            (only != Some("remote") && names.contains(listed.name.as_str()))
                || (listed.remote.as_deref() == Some("origin")
                    && short.is_some_and(|short| names.contains(short)))
        };
        let shown: Vec<&Listed> = others
            .iter()
            .filter(|listed| everything || !shadowed(listed))
            .collect();
        let defaults = shown.iter().copied().filter(|listed| listed.is_default);
        let rest = shown.iter().copied().filter(|listed| !listed.is_default);
        let mine = |current: bool, default: bool| {
            locals.iter().filter(move |local| {
                local.current == current && (current || local.is_default == default)
            })
        };
        let ordered: Vec<&Listed> = match only {
            Some("local") => mine(true, false)
                .chain(mine(false, true))
                .chain(mine(false, false))
                .collect(),
            Some("remote") => defaults.chain(rest).collect(),
            _ => mine(true, false)
                .chain(mine(false, true))
                .chain(defaults)
                .chain(mine(false, false))
                .chain(rest)
                .collect(),
        };
        let query = sent["query"].as_str().unwrap_or_default();
        let matches = matcher(query);
        let matched: Vec<&Listed> = ordered
            .into_iter()
            .filter(|listed| query.is_empty() || matches(&listed.name))
            .collect();
        let number = |name: &str| sent[name].as_u64().map(|number| number as usize);
        let cursor = number("cursor").unwrap_or(0);
        let page = matched
            .iter()
            .skip(cursor)
            .take(number("limit").unwrap_or(DEFAULT_LIMIT))
            .map(|listed| listed.to_json())
            .collect::<Vec<_>>();
        let next = cursor + page.len();

        let mut answer = Map::new();
        if let (Some(root), Ok(here)) = (&root, crate::paths::real(self.cwd)) {
            answer.insert("isAtRepositoryRoot".into(), (*root == here).into());
        }
        answer.insert("refs".into(), page.into());
        answer.insert("isRepo".into(), true.into());
        answer.insert("hasPrimaryRemote".into(), (!remotes.is_empty()).into());
        let more = (next < matched.len()).then_some(next);
        answer.insert("nextCursor".into(), more.into());
        answer.insert("totalCount".into(), matched.len().into());
        Ok(answer.into())
    }

    /// Makes a branch, following its start when that is a remote's.
    pub fn create_branch(
        &self,
        operation: &str,
        name: &str,
        start: &str,
        detail: &str,
    ) -> Result<(), GitError> {
        a_revision(operation, self.cwd, name)?;
        let start = match start {
            "-" => "@{-1}".to_owned(),
            start => self.qualified(start)?,
        };
        let args = ["branch", "--no-track", "--", name, &start];
        self.check_with(operation, &args, Input::default(), Some(detail))?;
        let resolved = self.run(operation, &["rev-parse", "--symbolic-full-name", &start])?;
        let followed = trim(&resolved.stdout);
        if resolved.ok() && followed.starts_with("refs/remotes/") {
            let follow = format!("--set-upstream-to={followed}");
            // The branch is of use without it.
            if let Err(error) = self.write_config(operation, &["branch", &follow, "--", name]) {
                eprintln!(
                    "{name} does not track {followed}: {}",
                    error.error["detail"]
                );
            }
        }
        Ok(())
    }

    pub fn create_ref(&self, name: &str, start: Option<&str>) -> Result<(), GitError> {
        const OPERATION: &str = "GitVcsDriver.createRef";
        a_revision(OPERATION, self.cwd, name)?;
        let mut args = vec!["branch", "--", name];
        args.extend(start.filter(|start| !start.is_empty()));
        let detail = Some("git branch create failed");
        self.check_with(OPERATION, &args, Input::default(), detail)?;
        Ok(())
    }

    /// Checks out a branch. A remote's branch gets a local one that follows it.
    pub fn switch_ref(&self, name: &str) -> Result<Option<String>, GitError> {
        const OPERATION: &str = "GitVcsDriver.switchRef";
        const CHECKOUT: &str = "GitVcsDriver.switchRef.checkout";
        let remote = format!("refs/remotes/{name}");
        let is_local = self.has_branch(name)?;
        let is_remote = self.has_ref(&remote)?;
        let mut target = vec![name.to_owned()];
        let mut made = None;
        if is_remote && !is_local {
            let format = "--format=%(refname:lstrip=2)\t%(upstream)";
            let listed = self.run(OPERATION, &["for-each-ref", format, "refs/heads"])?;
            let follows = listed.stdout.lines().find_map(|line| {
                let (branch, upstream) = trim(line).split_once('\t')?;
                (listed.ok() && upstream == remote).then(|| branch.to_owned())
            });
            if let Some(branch) = follows {
                target = vec![branch];
            } else {
                let remotes = self.remotes().unwrap_or_default();
                let short = split_remote(name, &remotes)
                    .map(|(_, branch)| branch)
                    .or_else(|| name.split_once('/').map(|(_, short)| short))
                    .filter(|short| !short.is_empty());
                target = match short {
                    Some(short) if !self.has_branch(short)? => {
                        made = Some(short.to_owned());
                        vec![short.to_owned()]
                    }
                    Some(short) => {
                        vec![
                            "--track".into(),
                            "-b".into(),
                            short.to_owned(),
                            remote.clone(),
                        ]
                    }
                    None => vec!["--track".into(), name.to_owned()],
                };
            }
        }
        like_an_option(
            OPERATION,
            self.cwd,
            target.last().map_or("", String::as_str),
        )?;
        if let Some(branch) = &made {
            let detail = Some("git branch create failed");
            let args = ["branch", "--no-track", "--", branch, &remote];
            self.check_with(
                "GitVcsDriver.switchRef.createTrackingBranch",
                &args,
                Input::default(),
                detail,
            )?;
            let follow = format!("--set-upstream-to={remote}");
            let operation = "GitVcsDriver.switchRef.trackRemote";
            if let Err(error) = self.write_config(operation, &["branch", &follow, "--", branch]) {
                // Left untracked, it would make later switches detach.
                let reference = format!("refs/heads/{branch}");
                let _ = self.run(operation, &["update-ref", "-d", &reference, &remote]);
                return Err(error);
            }
        }
        // `--` keeps a stale name from being read as a path, which would
        // discard what was edited there.
        let mut args = vec!["checkout"];
        args.extend(target.iter().map(String::as_str));
        args.push("--");
        let input = Input {
            timeout: Some(UNLIMITED),
            ..Input::default()
        };
        let done = self.run_with(CHECKOUT, &args, input)?;
        if !done.ok() {
            let detail = checkout_detail(&done.stderr);
            return Err(failed(CHECKOUT, self.cwd, &args, &done, Some(&detail)));
        }
        let shown = self.check(
            "GitVcsDriver.switchRef.currentBranch",
            &["branch", "--show-current"],
        )?;
        Ok(Some(trim(&shown.stdout).to_owned()).filter(|name| !name.is_empty()))
    }

    /// Fast-forwards the checked-out branch to what it follows.
    pub fn pull(&self) -> Result<Value, GitError> {
        const OPERATION: &str = "GitVcsDriver.pullCurrentBranch";
        const PULL: &str = "GitVcsDriver.pullCurrentBranch.pull";
        let refuse = |detail: &str| {
            let mut refused = error(OPERATION, self.cwd, detail);
            refused.error["argumentCount"] = 2.into();
            refused
        };
        let branch = self
            .current_branch()?
            .ok_or_else(|| refuse("Cannot pull from detached HEAD."))?;
        let args = ["rev-parse", "--symbolic-full-name", "@{upstream}"];
        let followed = self.run(OPERATION, &args)?;
        let full = trim(&followed.stdout);
        let short = full
            .strip_prefix("refs/remotes/")
            .or_else(|| full.strip_prefix("refs/heads/"))
            .unwrap_or(full);
        let mut upstream = (followed.ok() && !short.is_empty()).then(|| short.to_owned());
        let key = |name: &str| format!("branch.{branch}.{name}");
        // git fetches a missing tracking ref itself, so the config decides.
        if upstream.is_none()
            && let Some(remote) = self.config(&key("remote"))?
            && let Some(merged) = self.config(&key("merge"))?
        {
            let merged = merged.strip_prefix("refs/heads/").unwrap_or(&merged);
            upstream = Some(match remote.as_str() {
                "." => merged.to_owned(),
                remote => format!("{remote}/{merged}"),
            });
        }
        let upstream = upstream.ok_or_else(|| {
            refuse("Current branch has no upstream configured. Push with upstream first.")
        })?;
        let head = || -> Result<String, GitError> {
            let found = self.run(OPERATION, &["rev-parse", "HEAD"])?;
            Ok(found.stdout.trim().to_owned())
        };
        let before = head()?;
        let run = |args: &[&str]| {
            let input = Input {
                timeout: Some(UNLIMITED),
                ..Input::default()
            };
            self.run_with(PULL, args, input)
        };
        let mut args = vec!["pull".to_owned(), "--ff-only".to_owned()];
        let mut done = run(&["pull", "--ff-only"])?;
        // The fetch can fail on another branch's lock, so only what this one
        // follows is asked for once more.
        if !done.ok()
            && is_ref_lock(&done.stderr)
            && let Some(remote) = self.config(&key("remote"))?
            && let merged = self.run(OPERATION, &["config", "--get-all", &key("merge")])?
            && let [merged] = trim(&merged.stdout).lines().collect::<Vec<_>>()[..]
            && self.current_branch()?.as_deref() == Some(&branch)
            && head()? == before
        {
            args.extend(["--".to_owned(), remote, merged.to_owned()]);
            done = run(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        }
        if !done.ok() {
            let detail = fetch_detail(&done.stderr)
                .or_else(|| told(Rule::Pull, &done.stderr))
                .unwrap_or("git pull failed");
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            return Err(failed(PULL, self.cwd, &args, &done, Some(detail)));
        }
        let unchanged = !before.is_empty() && before == head()?;
        Ok(json!({
            "status": if unchanged { "skipped_up_to_date" } else { "pulled" },
            "refName": branch,
            "upstreamRef": upstream,
        }))
    }

    /// Makes a repository. Run from the server's own folder, so that git and
    /// not the system tells of a missing one.
    pub fn init(&self) -> Result<(), GitError> {
        const OPERATION: &str = "GitVcsDriver.initRepository";
        let here = self.at(".");
        let input = Input {
            timeout: Some(Duration::from_secs(10)),
            keep: Some(64 * 1024),
            ..Input::default()
        };
        let found = here.run_with(OPERATION, &["-C", self.cwd, "init"], input);
        let failure = match found {
            Ok(found) if found.ok() => return Ok(()),
            Ok(found) => json!({
                "_tag": "VcsProcessExitError",
                "operation": OPERATION,
                "command": "git",
                "cwd": self.cwd,
                "argumentCount": 3,
                "exitCode": found.code,
                "detail": "Process exited with a non-zero status.",
                "failureKind": "command-failed",
                "stderrLength": found.stderr.encode_utf16().count(),
                "stderrTruncated": false,
            }),
            Err(mut stopped) => {
                stopped.error["cwd"] = self.cwd.into();
                stopped.error
            }
        };
        Err(GitError {
            error: failure,
            missing_folder: false,
        })
    }
}

pub fn refuse_option(operation: &str, cwd: &str, name: Option<&str>) -> Result<(), GitError> {
    name.map_or(Ok(()), |name| like_an_option(operation, cwd, name))
}

/// Whether another git held a ref while this one was to change it.
pub fn is_ref_lock(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|line| told(Rule::RefLock, line.trim()).is_some())
}

/// Why a fetch failed, told without repeating what git printed, which can hold
/// a password.
pub fn fetch_detail(stderr: &str) -> Option<&'static str> {
    let text: Vec<&str> = stderr.lines().map(str::trim).collect();
    told(Rule::Fetch, &text.join("\n"))
}

fn checkout_detail(stderr: &str) -> String {
    let why = reason(stderr);
    if why == Some("branch_checked_out_in_worktree") {
        static HOLDER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            let pattern = "(?:^|\n)fatal: '[^ ]+' is already (?:used by worktree|checked out) \
                           at '([^\n?\u{fffd}]+)'\\s*$";
            regex::Regex::new(pattern).expect("a valid pattern")
        });
        let holder = HOLDER.captures(stderr).map(|found| found[1].to_owned());
        return match holder.filter(|holder| !Path::new(holder).exists()) {
            Some(holder) => format!(
                "Worktree missing. If moved: git worktree repair <new folder>. If deleted: git worktree remove <folder>. Folder: {holder}"
            ),
            None => "This branch is already checked out in another worktree. Use that worktree, switch its branch, or remove it first.".into(),
        };
    }
    let known = told(Rule::Checkout, stderr).or_else(|| why.and_then(reason_detail));
    known.unwrap_or("git checkout failed").to_owned()
}
