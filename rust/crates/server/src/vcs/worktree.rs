//! Worktrees: listing them, making one for a branch, and removing one.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::container::worktree_records;
use super::git::{Git, GitError, Input, trim};
use super::refs::{UNLIMITED, refuse_option, split_remote, unrun};
use crate::paths::{real, resolve};
use crate::workspace::folders::read_project_file;

const CREATE: &str = "GitVcsDriver.createWorktree";
const REMOVE: &str = "GitVcsDriver.removeWorktree";
const REMOVE_TIMEOUT: Duration = Duration::from_secs(300);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(300);
/// Above this APFS spends the time on its own locks.
const CHECKOUT_WORKERS: usize = 6;
/// Two creations could otherwise pick the same free folder.
static CREATION: Mutex<()> = Mutex::new(());

pub struct NewWorktree<'a> {
    pub from: &'a str,
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
    pub path: Option<&'a str>,
    /// Where worktrees go that name no path.
    pub folder: &'a str,
    /// The setting, which wins over `t3.json`.
    pub submodules: Option<&'a str>,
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

        let folder = {
            let _one = CREATION.lock().unwrap_or_else(|held| held.into_inner());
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
            let added = self.add_worktree(&folder, target, &workers, patterns);
            if let (Err(_), Some(branch)) = (&added, asked.branch) {
                let operation = "GitVcsDriver.deleteLocalBranch";
                let _ = self.write_config(operation, &["branch", "-D", "--", branch]);
            }
            added?;
            folder
        };

        let made = self.at(&folder);
        made.fill_submodules(asked.submodules);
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

    fn add_worktree(
        &self,
        folder: &str,
        target: &str,
        workers: &str,
        patterns: Option<String>,
    ) -> Result<(), GitError> {
        let mut args = vec!["-c", workers, "worktree", "add"];
        args.extend(patterns.is_some().then_some("--no-checkout"));
        args.extend(["--", folder, target]);
        self.check_with(CREATE, &args, unlimited(), Some("git worktree add failed"))?;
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
                made.check_with(operation, &["-c", workers, "checkout"], unlimited(), detail)
            });
        if let Err(error) = filled {
            let _ = self.remove_worktree(folder, true);
            return Err(error);
        }
        Ok(())
    }

    /// Checks out the submodules of a new worktree, unless settings say not
    /// to. A failure leaves them incomplete, as in the original.
    fn fill_submodules(&self, setting: Option<&str>) {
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
        let mode = setting.map(str::to_owned).or_else(from_file);
        let mode = mode.unwrap_or_else(|| "recursive".into());
        if mode == "none" {
            return;
        }
        let mut args = vec!["submodule", "update", "--init"];
        args.extend((mode == "recursive").then_some("--recursive"));
        let operation = "GitVcsDriver.createWorktree.updateSubmodules";
        if let Err(error) = self.check_with(operation, &args, unlimited(), None) {
            eprintln!(
                "The submodules of {} may be incomplete: {}",
                self.cwd, error.error["detail"]
            );
        }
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
