//! Worktrees: listing them, making one for a branch, and removing one.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::container::worktree_records;
use super::git::{Git, GitError, Input, Watch, trim};
use super::refs::{UNLIMITED, refuse_option, split_remote, unrun};
use crate::paths::{real, resolve};
use crate::workspace::folders::read_project_file;

const CREATE: &str = "GitVcsDriver.createWorktree";
const REMOVE: &str = "GitVcsDriver.removeWorktree";
const REMOVE_TIMEOUT: Duration = Duration::from_secs(300);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(300);
/// Above this APFS spends the time on its own locks.
const CHECKOUT_WORKERS: usize = 6;
/// The branches worktrees are being made for, each with its repository. Two
/// creations for one could otherwise pick the same free folder.
static CREATION: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static CREATED: Condvar = Condvar::new();

/// The right to make a worktree for a branch, until it is dropped.
struct Creation(String);

impl Creation {
    fn of(common: &str, branch: &str) -> Self {
        let key = format!("{common}\0{branch}");
        let held = CREATION.lock().unwrap_or_else(PoisonError::into_inner);
        let mut held = CREATED
            .wait_while(held, |held| held.contains(&key))
            .unwrap_or_else(PoisonError::into_inner);
        held.insert(key.clone());
        Self(key)
    }
}

impl Drop for Creation {
    fn drop(&mut self) {
        let mut held = CREATION.lock().unwrap_or_else(PoisonError::into_inner);
        held.remove(&self.0);
        CREATED.notify_all();
    }
}

/// What happens while a worktree is made.
pub enum Step<'a> {
    /// The folder is there and belongs to this creation.
    Claimed(&'a str),
    /// How many of a hundred parts of the files are checked out.
    CheckedOut(u64),
    SubmodulesOff(&'a str),
    SubmodulesStarted,
    Submodule(&'a str),
    /// With what went wrong, if something did.
    SubmodulesDone(Option<&'a str>),
}

/// Who follows the making of a worktree, and may end it.
pub struct Progress<'a> {
    pub stop: &'a AtomicBool,
    pub told: &'a (dyn Fn(Step<'_>) + Sync),
}

/// The share of files a line of git's progress tells of.
fn checked_out(line: &str) -> Option<u64> {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"Updating files:\s+(\d+)%\s+\(\d+/\d+\)").expect("a valid pattern")
    });
    PATTERN.captures(line)?[1].parse().ok()
}

/// The submodule a line of git's progress is about.
fn submodule_of(line: &str) -> Option<&str> {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*Submodule path '(.+)': ").expect("a valid pattern"));
    PATTERN.captures(line)?.get(1).map(|path| path.as_str())
}

pub struct NewWorktree<'a> {
    pub from: &'a str,
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
    pub path: Option<&'a str>,
    /// Where worktrees go that name no path.
    pub folder: &'a str,
    /// The setting, which wins over `t3.json`.
    pub submodules: Option<&'a str>,
    pub progress: Option<Progress<'a>>,
}

fn unlimited() -> Input<'static> {
    Input {
        timeout: Some(UNLIMITED),
        ..Input::default()
    }
}

/// Whether git lists a folder as a worktree of the project at `root`, and the
/// folder agrees.
pub fn registered_worktree(root: &str, folder: &str) -> bool {
    const OPERATION: &str = "GitVcsDriver.listWorktreePaths";
    let git = Git {
        cwd: root,
        ceiling: None,
    };
    let Ok(Some(common)) = git.common_dir() else {
        return false;
    };
    let common = real(&common).unwrap_or(common);
    let records = worktree_records(&git, OPERATION).unwrap_or_default();
    records.iter().enumerate().any(|(at, record)| {
        let usable = !(record.iter())
            .any(|line| line == "bare" || line == "prunable" || line.starts_with("prunable "));
        let named = record
            .first()
            .and_then(|line| line.strip_prefix("worktree "));
        if !usable || named.and_then(|path| real(path).ok()).as_deref() != Some(folder) {
            return false;
        }
        let args = [
            "rev-parse",
            "--is-inside-git-dir",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--absolute-git-dir",
        ];
        let Ok(told) = git.at(folder).run(OPERATION, &args) else {
            return false;
        };
        let lines: Vec<&str> = told.stdout.lines().collect();
        let ["false", "true", top, its_common, admin] = lines[..] else {
            return false;
        };
        let same = |path: &str, other: &str| real(path).is_ok_and(|path| path == other);
        if !same(top, folder) || !same(its_common, &common) {
            return false;
        }
        match at {
            0 => same(admin, &common),
            _ => points_back(admin, &common, folder),
        }
    })
}

/// Whether a worktree's entry in the repository names the folder it is for.
fn points_back(admin: &str, common: &str, folder: &str) -> bool {
    let entries = Path::new(admin).parent().and_then(Path::to_str);
    if entries.and_then(|entries| real(entries).ok()) != real(&format!("{common}/worktrees")).ok() {
        return false;
    }
    let Ok(target) = std::fs::read_to_string(format!("{admin}/gitdir")) else {
        return false;
    };
    let target = resolve(admin, target.trim_end_matches(['\r', '\n']));
    (target.strip_suffix("/.git")).is_some_and(|named| real(named).is_ok_and(|real| real == folder))
}

/// A folder name that is the same each time for a branch, and short.
fn folder_name(common_dir: &str, branch: &str) -> String {
    let hash = Sha256::digest(format!("{common_dir}\0{branch}"));
    let mut start = String::new();
    for letter in branch.replace('/', "-").chars() {
        if start.len() + letter.len_utf8() > 23 {
            break;
        }
        start.push(letter);
    }
    format!("{start}-{}", &hex::encode(hash)[..16])
}

impl Git<'_> {
    /// The files a worktree of a large repository checks out, as `t3.json`
    /// in the chosen commit names them.
    fn sparse_patterns(&self, reference: &str) -> Result<Option<String>, GitError> {
        const OPERATION: &str = "GitVcsDriver.createWorktree.readSparsePatterns";
        let from = self.qualified(reference)?;
        let shown = self.run(OPERATION, &["show", &format!("{from}:t3.json")])?;
        let file = shown
            .ok()
            .then(|| read_project_file(&shown.stdout))
            .flatten();
        let Some(named) = file
            .as_ref()
            .and_then(|file| file["worktreeSparsePatternsPath"].as_str())
        else {
            return Ok(None);
        };
        let mut path = named;
        while let Some(rest) = path.strip_prefix("./") {
            path = rest;
        }
        let read = match path.split('/').any(|part| part == "..") {
            true => None,
            false => {
                let blob = format!("{from}:{path}");
                Some(self.run(OPERATION, &["cat-file", "blob", &blob])?).filter(|read| read.ok())
            }
        };
        read.map(|read| Some(read.stdout)).ok_or_else(|| {
            let detail = format!(
                "t3.json names the sparse-checkout pattern file \"{named}\", which is not a file in {reference}."
            );
            unrun(CREATE, "git worktree add", self.cwd, &detail)
        })
    }

    /// The full ref and the plain name of the branch a new one is to be
    /// compared with.
    fn branch_named(&self, name: &str) -> Result<Option<(String, String)>, GitError> {
        const OPERATION: &str = "GitVcsDriver.resolveBranchName.resolveRef";
        let from = self.qualified(name)?;
        let args = [
            "rev-parse",
            "--symbolic-full-name",
            "--verify",
            "--end-of-options",
            &from,
        ];
        let found = self.run(OPERATION, &args)?;
        let remotes = self.remotes().unwrap_or_default();
        if !found.ok() {
            if matches!(name, "HEAD" | "@") || name.starts_with("refs/") {
                return Ok(None);
            }
            let primary = remotes
                .iter()
                .find(|name| *name == "origin")
                .or(remotes.first());
            let Some(primary) = primary else {
                return Ok(None);
            };
            let reference = format!("refs/remotes/{primary}/{name}");
            return Ok(self
                .has_ref(&reference)?
                .then(|| (reference, name.to_owned())));
        }
        let reference = trim(&found.stdout);
        if let Some(name) = reference.strip_prefix("refs/heads/") {
            return Ok(Some((reference.to_owned(), name.to_owned())));
        }
        let short = reference.strip_prefix("refs/remotes/");
        let split = short.and_then(|short| split_remote(short, &remotes));
        Ok(split.map(|(_, branch)| (reference.to_owned(), branch.to_owned())))
    }

    /// Makes a worktree and tells its folder. What fails halfway leaves no
    /// branch behind.
    pub fn create_worktree(&self, asked: &NewWorktree<'_>) -> Result<Value, GitError> {
        refuse_option(CREATE, self.cwd, Some(asked.from))?;
        refuse_option(CREATE, self.cwd, asked.branch)?;
        let prefix = self.check(
            "GitVcsDriver.createWorktree.checkRoot",
            &["rev-parse", "--show-prefix"],
        )?;
        let tracked = ["rev-parse", "--verify", "--quiet", "HEAD:./"];
        if !prefix.stdout.trim().is_empty()
            && !self.is("GitVcsDriver.createWorktree.checkTracked", &tracked)?
        {
            let root = self.root()?.unwrap_or_else(|| "an ancestor folder".into());
            let detail = format!(
                "Cannot create a worktree from \"{}\" because it is not tracked by the Git repository at \"{root}\" that contains it. Add the repository root as a project to create a worktree of that repository, or run git init in the project folder to give it its own repository.",
                self.cwd
            );
            return Err(unrun(CREATE, "git worktree add", self.cwd, &detail));
        }
        let target = asked.branch.unwrap_or(asked.from);
        let common = self.common_dir()?.unwrap_or_default();
        let patterns = self.sparse_patterns(asked.from)?;
        let workers = self.config("checkout.workers")?.unwrap_or_else(|| {
            let many = std::thread::available_parallelism().map_or(1, usize::from);
            match cfg!(target_os = "macos") {
                true => many.min(CHECKOUT_WORKERS).to_string(),
                false => "0".into(),
            }
        });
        let workers = format!("checkout.workers={workers}");
        let base = match (asked.branch, asked.base) {
            (Some(_), Some(base)) => self.branch_named(base)?,
            _ => None,
        };

        let reason = match asked.branch {
            Some(_) => self.lock_reason()?,
            None => None,
        };
        let folder = {
            let _one = Creation::of(&common, target);
            if let Some(branch) = asked.branch {
                let operation = "GitVcsDriver.createWorktree.createBranch";
                self.create_branch(operation, branch, asked.from, "git branch failed")?;
            }
            let folder = match asked.path {
                Some(path) => resolve(self.cwd, path),
                None => {
                    let here = resolve(self.cwd, "");
                    let project = here.rsplit('/').next().unwrap_or_default();
                    let name = folder_name(&common, target);
                    let named = resolve(asked.folder, &format!("{project}/{name}"));
                    let numbered = (2..).map(|number| format!("{named}-{number}"));
                    (std::iter::once(named.clone()).chain(numbered))
                        .find(|path| !Path::new(path).exists())
                        .unwrap_or(named)
                }
            };
            let reason = reason.as_deref();
            let progress = asked.progress.as_ref();
            let added = self.add_worktree(&folder, target, &workers, patterns, reason, progress);
            let is_stopped = progress.is_some_and(|progress| progress.stop.load(Relaxed));
            if let Some(reason) = reason {
                // A failed hook keeps its worktree, as git does. Only one that
                // was stopped is given up.
                self.release(&common, reason, added.is_err() && is_stopped);
            }
            match (&added, asked.branch) {
                (Err(_), Some(branch)) => self.delete_branch(branch),
                (Ok(()), _) => {
                    if let Some(progress) = progress {
                        (progress.told)(Step::Claimed(&folder));
                    }
                }
                _ => {}
            }
            added?;
            folder
        };

        let made = self.at(&folder);
        made.fill_submodules(asked.submodules, asked.progress.as_ref());
        // Files as new as the index would be read again on every status.
        let refresh = Input {
            timeout: Some(REFRESH_TIMEOUT),
            ..Input::default()
        };
        let args = ["update-index", "-q", "--refresh", "--force-write-index"];
        let _ = made.run_with("GitVcsDriver.createWorktree.refreshIndex", &args, refresh);

        if let (Some(branch), Some((reference, name))) = (asked.branch, base) {
            let operation = "GitVcsDriver.writeConfigValue";
            let key = format!("branch.{branch}.t3-merge-base");
            let written = self.write_config(operation, &["config", &key, &name]);
            if written.is_ok() && reference.starts_with("refs/remotes/") {
                let key = format!("{key}-ref");
                let _ = self.write_config(operation, &["config", &key, &reference]);
            }
        }
        Ok(json!({ "worktree": { "path": folder, "refName": target } }))
    }

    /// What to lock a new worktree with while it is made, so that what an
    /// ended creation leaves is known for its own. Older git cannot say why.
    fn lock_reason(&self) -> Result<Option<String>, GitError> {
        let operation = "GitVcsDriver.createWorktree.capabilities";
        let help = self.run(operation, &["worktree", "add", "-h"])?;
        let can = help.stdout.contains("--reason") || help.stderr.contains("--reason");
        Ok(can.then(|| format!("t3-create-{}", uuid::Uuid::new_v4())))
    }

    /// Unlocks the worktree that is locked for a reason, and may remove it.
    fn release(&self, common: &str, reason: &str, remove: bool) {
        let entries = std::fs::read_dir(format!("{common}/worktrees"));
        for entry in entries.into_iter().flatten().flatten() {
            let admin = entry.path().to_string_lossy().into_owned();
            let locked = std::fs::read_to_string(format!("{admin}/locked"));
            if !locked.is_ok_and(|locked| locked.trim_end_matches(['\r', '\n']) == reason) {
                continue;
            }
            let Ok(named) = std::fs::read_to_string(format!("{admin}/gitdir")) else {
                continue;
            };
            let named = resolve(&admin, named.trim_end_matches(['\r', '\n']));
            let folder = named.strip_suffix("/.git").unwrap_or(&named);
            let args = ["worktree", "unlock", "--", folder];
            let released = self
                .check("GitVcsDriver.createWorktree.unlock", &args)
                .and_then(|_| match remove {
                    true => self.remove_worktree(folder, true),
                    false => Ok(()),
                });
            if let Err(error) = released {
                let detail = &error.error["detail"];
                eprintln!("could not unlock or remove a worktree that was made: {detail}");
            }
        }
    }

    /// Deletes a local branch, merged or not.
    pub fn delete_branch(&self, branch: &str) {
        let operation = "GitVcsDriver.deleteLocalBranch";
        let _ = self.write_config(operation, &["branch", "-D", "--", branch]);
    }

    fn add_worktree(
        &self,
        folder: &str,
        target: &str,
        workers: &str,
        patterns: Option<String>,
        reason: Option<&str>,
        progress: Option<&Progress<'_>>,
    ) -> Result<(), GitError> {
        let line = |line: &str| {
            if let (Some(progress), Some(percent)) = (progress, checked_out(line)) {
                (progress.told)(Step::CheckedOut(percent));
            }
        };
        let watch = progress.map(|progress| Watch {
            stop: progress.stop,
            line: &line,
        });
        // git tells of its progress to a terminal, or to others when asked so.
        let told = || Input {
            watch: watch.as_ref(),
            env: match progress {
                Some(_) => &[("GIT_PROGRESS_DELAY", "0")],
                None => &[],
            },
            ..unlimited()
        };
        let mut args = vec!["-c", workers, "worktree", "add"];
        args.extend(patterns.is_some().then_some("--no-checkout"));
        args.extend(reason.is_some().then_some("--lock"));
        args.extend(reason.into_iter().flat_map(|reason| ["--reason", reason]));
        args.extend(["--", folder, target]);
        self.check_with(CREATE, &args, told(), Some("git worktree add failed"))?;
        let Some(patterns) = patterns else {
            return Ok(());
        };
        let made = self.at(folder);
        let set = Input {
            stdin: Some(patterns),
            ..Input::default()
        };
        let filled = made
            .check_with(
                "GitVcsDriver.createWorktree.sparseCheckout",
                &["sparse-checkout", "set", "--no-cone", "--stdin"],
                set,
                None,
            )
            .and_then(|_| {
                let operation = "GitVcsDriver.createWorktree.checkout";
                let detail = Some("git checkout failed");
                made.check_with(operation, &["-c", workers, "checkout"], told(), detail)
            });
        if let Err(error) = filled {
            match (reason, self.common_dir()) {
                (Some(reason), Ok(Some(common))) => self.release(&common, reason, true),
                _ => drop(self.remove_worktree(folder, true)),
            }
            return Err(error);
        }
        Ok(())
    }

    /// Checks out the submodules of a new worktree, unless settings say not
    /// to. A failure leaves them incomplete, as in the original.
    fn fill_submodules(&self, setting: Option<&str>, progress: Option<&Progress<'_>>) {
        let tell = |step: Step<'_>| {
            if let Some(progress) = progress {
                (progress.told)(step);
            }
        };
        let has = self.run(
            "GitVcsDriver.findSubmodules",
            &["ls-tree", "-z", "HEAD", "--", ":/.gitmodules"],
        );
        if !has.is_ok_and(|found| found.ok() && !found.stdout.is_empty()) {
            return;
        }
        let from_file = || {
            let operation = "GitVcsDriver.createWorktree.readProjectFile";
            let shown = self.run(operation, &["show", "HEAD:t3.json"]).ok()?;
            let file = shown
                .ok()
                .then(|| read_project_file(&shown.stdout))
                .flatten()?;
            file["worktreeSubmodules"].as_str().map(str::to_owned)
        };
        let source = setting.map_or("t3.json", |_| "settings");
        let mode = setting.map(str::to_owned).or_else(from_file);
        let mode = mode.unwrap_or_else(|| "recursive".into());
        if mode == "none" {
            return tell(Step::SubmodulesOff(source));
        }
        tell(Step::SubmodulesStarted);
        let line = |line: &str| {
            if let Some(path) = submodule_of(line) {
                tell(Step::Submodule(path));
            }
        };
        let watch = progress.map(|progress| Watch {
            stop: progress.stop,
            line: &line,
        });
        let input = Input {
            watch: watch.as_ref(),
            ..unlimited()
        };
        let mut args = vec!["submodule", "update", "--init"];
        args.extend((mode == "recursive").then_some("--recursive"));
        let operation = "GitVcsDriver.createWorktree.updateSubmodules";
        let done = self.check_with(operation, &args, input, None);
        if let Err(error) = &done {
            eprintln!(
                "The submodules of {} may be incomplete: {}",
                self.cwd, error.error["detail"]
            );
        }
        let wrong = done.err();
        let wrong = wrong.as_ref().map(|error| error.error["detail"].as_str());
        tell(Step::SubmodulesDone(
            wrong.map(|detail| detail.unwrap_or("submodule checkout failed")),
        ));
    }

    /// Removes a worktree of this repository. One that is gone already is fine.
    pub fn remove_worktree(&self, folder: &str, force: bool) -> Result<(), GitError> {
        let named = resolve(self.cwd, folder);
        let refuse = |detail: String| unrun(REMOVE, "git worktree remove", self.cwd, &detail);
        let target = real(&named).unwrap_or_else(|_| named.clone());
        let is_linked =
            std::fs::symlink_metadata(format!("{target}/.git")).is_ok_and(|found| found.is_file());
        if is_linked {
            self.may_remove(&named, &target, force).map_err(refuse)?;
        }
        let mut args = vec![
            "-c",
            "status.showUntrackedFiles=normal",
            "worktree",
            "remove",
        ];
        args.extend(force.then_some("--force"));
        args.extend(["--", target.as_str()]);
        let input = Input {
            timeout: Some(REMOVE_TIMEOUT),
            ..Input::default()
        };
        // Removing the folder git runs in fails, so it runs from the repository.
        let common = self.common_dir().unwrap_or(None).filter(|_| is_linked);
        let git = self.at(common.as_deref().unwrap_or(self.cwd));
        let git_dir = common.as_ref().map(|common| format!("--git-dir={common}"));
        if let Some(git_dir) = &git_dir {
            args.insert(0, git_dir);
        }
        let done = git.run_with(REMOVE, &args, input)?;
        let said = done.stderr.to_lowercase();
        let unknown =
            said.contains("is not a working tree") || said.contains("cannot remove working tree");
        if done.ok() || (unknown && !Path::new(&target).exists()) {
            return Ok(());
        }
        let detail = "git worktree remove failed";
        Err(super::git::refused(REMOVE, self.cwd, &args, &done, detail))
    }

    /// Why git would not remove a worktree, in its own words.
    fn may_remove(&self, named: &str, target: &str, force: bool) -> Result<(), String> {
        let not_one = || format!("fatal: '{named}' is not a working tree");
        let its = self.at(target);
        let told = |args: &[&str]| {
            let found = its.run(REMOVE, args).ok().filter(|found| found.ok())?;
            Some(found.stdout)
        };
        let folder = |git: &Git<'_>| {
            let common = git.common_dir().unwrap_or(None)?;
            Some(real(&common).unwrap_or(common))
        };
        let common = folder(self).ok_or_else(not_one)?;
        let admin = told(&["rev-parse", "--absolute-git-dir"]).ok_or_else(not_one)?;
        let admin = admin.trim_end_matches('\n');
        if folder(&its).as_deref() != Some(&common) || !points_back(admin, &common, target) {
            return Err(not_one());
        }
        if let Ok(lock) = std::fs::read_to_string(format!("{admin}/locked")) {
            let why = lock.trim_end();
            return Err(if why.starts_with("t3-create-") {
                format!(
                    "cannot remove a locked working tree ({why}). If T3 worktree creation was interrupted, confirm this is still your lock and that Git and all hooks have stopped. Save any local work, run 'git worktree unlock -- .' from the worktree root, then retry cleanup."
                )
            } else if why.is_empty() {
                "fatal: cannot remove a locked working tree;\nuse 'remove -f -f' to override or unlock first".into()
            } else {
                format!(
                    "fatal: cannot remove a locked working tree, lock reason: {why}\nuse 'remove -f -f' to override or unlock first"
                )
            });
        }
        if force {
            return Ok(());
        }
        let staged = told(&["ls-files", "--stage", "-z"]).unwrap_or_default();
        let mut submodules = staged
            .split('\0')
            .filter(|entry| entry.starts_with("160000 "))
            .filter_map(|entry| Some(entry.split_once('\t')?.1));
        if Path::new(admin).join("modules").exists()
            || submodules.any(|path| Path::new(&format!("{target}/{path}/.git")).exists())
        {
            return Err(
                "fatal: working trees containing submodules cannot be moved or removed".into(),
            );
        }
        let args = [
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ];
        match told(&args) {
            Some(changed) if changed.is_empty() => Ok(()),
            _ => Err(format!(
                "fatal: '{named}' contains modified or untracked files, use --force to delete it"
            )),
        }
    }
}
