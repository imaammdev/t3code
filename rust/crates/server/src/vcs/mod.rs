//! Local git: a folder's status, its branches and worktrees, and the changes
//! clients make to them.
//!
//! Read with the git commands and settings the original uses. The original
//! also asks the remote's host for the branch's pull request; this does not.

pub mod actions;
pub mod base;
mod branch;
pub mod checkpoints;
mod commit;
mod container;
mod fetch;
pub mod git;
pub mod identity;
pub mod live;
mod push;
pub mod refs;
mod remote;
pub mod review;
mod source_control;
mod watched;
pub mod worktree;

#[cfg(test)]
mod tests;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::contract_data::{CALLS, strings};
use git::{Git, GitError, HARDENED, Input, error, refused, trim};

pub use container::is_worktree_container;
pub use worktree::registered_worktree;

/// One file's changed lines.
struct Changes {
    path: String,
    added: u64,
    removed: u64,
}

/// Places a letter and its accented and capital forms side by side.
static ORDER: LazyLock<HashMap<char, (usize, usize)>> = LazyLock::new(|| {
    let mut order = HashMap::new();
    for (group, letters) in strings(&CALLS["collation"]).into_iter().enumerate() {
        for (place, letter) in letters.chars().enumerate() {
            order.insert(letter, (group, place));
        }
    }
    order
});

/// File names in the order the original's `localeCompare` puts them. Letters
/// outside Latin follow by code point.
pub fn compare_names(a: &str, b: &str) -> Ordering {
    let rank = |c: char| ORDER.get(&c).copied().unwrap_or((c as usize + 0x1000, 0));
    let groups = |text: &str| text.chars().map(|c| rank(c).0).collect::<Vec<_>>();
    let places = |text: &str| text.chars().map(|c| rank(c).1).collect::<Vec<_>>();
    groups(a)
        .cmp(&groups(b))
        .then_with(|| places(a).cmp(&places(b)))
}

/// As `compare_names`, with digits in a row compared as one number.
pub fn compare_names_with_numbers(a: &str, b: &str) -> Ordering {
    let mut parts = [a, b].map(|text| {
        let mut parts: Vec<(bool, String)> = Vec::new();
        for letter in text.chars() {
            let digit = letter.is_ascii_digit();
            match parts.last_mut() {
                Some((was_digit, part)) if *was_digit == digit => part.push(letter),
                _ => parts.push((digit, letter.into())),
            }
        }
        parts.into_iter()
    });
    loop {
        let (a, b) = (parts[0].next(), parts[1].next());
        let (Some(a), Some(b)) = (&a, &b) else {
            return a.is_some().cmp(&b.is_some());
        };
        let order = if a.0 && b.0 {
            let (a, b) = (a.1.trim_start_matches('0'), b.1.trim_start_matches('0'));
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        } else {
            compare_names(&a.1, &b.1)
        };
        if order.is_ne() {
            return order;
        }
    }
}

fn is_binary_name(path: &str) -> bool {
    static EXTENSIONS: LazyLock<Vec<&str>> = LazyLock::new(|| strings(&CALLS["binaryExtensions"]));
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| EXTENSIONS.contains(&extension.to_lowercase().as_str()))
}

fn is_no_repository(stderr: &str) -> bool {
    let text = stderr.to_lowercase();
    [
        "not a git repository",
        "gitfile does not point to a valid repository",
        "cannot use bare repository",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}

fn is_no_commit(stderr: &str) -> bool {
    let text = stderr.to_lowercase();
    text.contains("bad revision 'head'")
        || (text.contains("unknown revision") && text.contains("path not in the working tree"))
}

/// Lines changed between a commit and the files on disk. Compares with nothing
/// at all in a repository that has no commit.
fn numstat(git: &Git<'_>, commit: &str, index: Option<&Path>) -> Result<Vec<Changes>, GitError> {
    const OPERATION: &str = "GitVcsDriver.statusDetails.numstat";
    let read = |commit: &str| {
        // `git diff` would rewrite the repository's index; this does not.
        let mut args = HARDENED.to_vec();
        args.extend(["diff-index", "-M", "--numstat", "-z", commit, "--"]);
        git.run_with(
            OPERATION,
            &args,
            Input {
                index,
                ..Input::default()
            },
        )
    };
    let mut found = read(commit)?;
    if !found.ok() && is_no_commit(&found.stderr) {
        let empty = git.run(OPERATION, &["hash-object", "-t", "tree", "/dev/null"])?;
        found = read(trim(&empty.stdout))?;
    }
    if !found.ok() {
        let args = ["diff-index", "-M", "--numstat", "-z", commit, "--"];
        let detail = "git diff-index HEAD --numstat failed.";
        return Err(refused(OPERATION, git.cwd, &args, &found, detail));
    }
    let mut files = Vec::new();
    let mut fields = found.stdout.split('\0');
    while let Some(field) = fields.next() {
        let mut parts = field.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        // A rename leaves the path empty and gives the old and new one after it.
        let path = if path.is_empty() {
            fields.nth(1).unwrap_or_default()
        } else {
            path
        };
        // git counts a binary file as `-`.
        let binary = added == "-" || is_binary_name(path);
        let lines = |count: &str| {
            if binary {
                0
            } else {
                count.parse().unwrap_or(0)
            }
        };
        files.push(Changes {
            path: path.to_owned(),
            added: lines(added),
            removed: lines(removed),
        });
    }
    Ok(files)
}

/// What `git status` says.
#[derive(Default)]
struct Entries {
    branch: Option<String>,
    head: Option<String>,
    changed: bool,
    paths: Vec<String>,
    untracked: Vec<String>,
}

fn entry_path(record: &str) -> Option<&str> {
    let fields_before = match record.as_bytes().first()? {
        b'1' => 8,
        b'2' => 9,
        b'u' => 10,
        b'?' | b'!' => 1,
        _ => return None,
    };
    let path = record.splitn(fields_before + 1, ' ').nth(fields_before)?;
    (!path.is_empty()).then_some(path)
}

fn parse_status(stdout: &str) -> Entries {
    let mut entries = Entries::default();
    let mut records = stdout.split('\0');
    while let Some(record) = records.next() {
        if let Some(oid) = record.strip_prefix("# branch.oid ") {
            entries.head = Some(oid.trim().to_owned()).filter(|oid| oid != "(initial)");
        } else if let Some(name) = record.strip_prefix("# branch.head ") {
            entries.branch = Some(trim(name).to_owned());
        }
        if record.is_empty() || record.starts_with('#') {
            continue;
        }
        entries.changed = true;
        if let Some(path) = entry_path(record) {
            entries.paths.push(path.to_owned());
            if record.starts_with("? ") {
                entries.untracked.push(path.to_owned());
            }
        }
        // A rename is followed by the old path, which is listed too, so the
        // deletion can be chosen on its own.
        if record.starts_with("2 ")
            && let Some(original) = records.next().filter(|path| !path.is_empty())
        {
            entries.paths.push(original.to_owned());
        }
    }
    entries
}

pub enum Detected {
    Repository,
    None,
    /// git's own settings place its files elsewhere.
    Outside(&'static str),
}

/// Whether a folder is in the working tree of a repository.
pub fn detect(git: &Git<'_>) -> Result<Detected, GitError> {
    const OPERATION: &str = "GitVcsDriver.detectRepository";
    let inside = match git.run(OPERATION, &["rev-parse", "--is-inside-work-tree"]) {
        Err(error) if error.missing_folder => return Ok(Detected::None),
        inside => inside?,
    };
    if inside.ok() && trim(&inside.stdout) == "true" {
        return Ok(Detected::Repository);
    }
    if !inside.ok() {
        return Ok(Detected::None);
    }
    let folder = git.run(OPERATION, &["rev-parse", "--absolute-git-dir"])?;
    let folder = folder.stdout.strip_suffix('\n').unwrap_or(&folder.stdout);
    let real = |path: &str| crate::paths::real(path).unwrap_or_else(|_| path.to_owned());
    if crate::paths::is_within(&real(git.cwd), &real(folder)) {
        return Ok(Detected::None);
    }
    Ok(Detected::Outside(
        "Git reports that this directory is outside its work tree. Check core.worktree and the GIT_WORK_TREE environment variable.",
    ))
}

impl Git<'_> {
    /// What the branch's host calls a request to take its changes.
    fn request_label(&self) -> String {
        static GIT: LazyLock<Value> =
            LazyLock::new(|| serde_json::from_str(contract::GIT_JSON).expect("git.json parses"));
        let request = Request {
            git: self.at(self.cwd),
            with_branch_changes: false,
        };
        let remotes = self.remotes().unwrap_or_default();
        let provider = request.provider(self.current_branch().unwrap_or(None).as_deref(), &remotes);
        let kind = provider
            .as_ref()
            .and_then(|provider| provider["kind"].as_str());
        let requests = &GIT["requests"];
        let label = requests.get(kind.unwrap_or("unknown"));
        let label = label.unwrap_or(&requests["unknown"]).as_str();
        label.unwrap_or_default().to_owned()
    }

    /// Notes a branch's base for GitHub's own tool, where that is the host.
    pub fn share_base(&self, branch: &str) {
        let request = Request {
            git: self.at(self.cwd),
            with_branch_changes: false,
        };
        let remotes = self.remotes().unwrap_or_default();
        let provider = request.provider(self.current_branch().unwrap_or(None).as_deref(), &remotes);
        let base = self.config(&format!("branch.{branch}.t3-merge-base"));
        if let (Some(provider), Ok(Some(base))) = (provider, base)
            && provider["kind"] == "github"
        {
            let key = format!("branch.{branch}.gh-merge-base");
            let _ = self.write_config("GitVcsDriver.writeConfigValue", &["config", &key, &base]);
        }
    }
}

struct Request<'a> {
    git: Git<'a>,
    with_branch_changes: bool,
}

fn no_repository() -> Value {
    json!({
        "isRepo": false,
        "hasPrimaryRemote": false,
        "isDefaultRef": false,
        "refName": null,
        "hasWorkingTreeChanges": false,
        "workingTree": { "files": [], "insertions": 0, "deletions": 0 },
    })
}

impl Request<'_> {
    /// Whether the repository's config leaves untracked files out of its status.
    fn hides_untracked(&self) -> bool {
        let args = ["config", "--null", "--get", "status.showuntrackedfiles"];
        let found = self.git.run("GitVcsDriver.statusDetails.config", &args);
        let shown = ["normal", "all", "true", "yes", "on", "1"];
        found.is_ok_and(|found| {
            let value = found.stdout.trim_end_matches('\0').trim().to_lowercase();
            found.ok() && !value.is_empty() && !shown.contains(&value.as_str())
        })
    }

    fn provider(&self, branch: Option<&str>, remotes: &[String]) -> Option<Value> {
        const OPERATION: &str = "GitVcsDriver.readRemoteUrl";
        let url = |remote: &str| {
            let key = format!("remote.{remote}.url");
            let args = ["config", "-z", "--get-all", &key];
            let found = self.git.run(OPERATION, &args).ok()?;
            let values = found.stdout.strip_suffix('\0').unwrap_or(&found.stdout);
            // An empty value clears the ones before it.
            let current = values.rsplit("\0\0").next()?;
            let first = current.split('\0').find(|value| !value.is_empty())?;
            Some(first.lines().next()?.trim().to_owned()).filter(|url| !url.is_empty())
        };
        let followed = branch.and_then(|branch| {
            let key = format!("branch.{branch}.remote");
            let found = self.git.run(OPERATION, &["config", "--get", &key]).ok()?;
            Some(trim(&found.stdout).to_owned()).filter(|name| remotes.contains(name))
        });
        let address = followed.and_then(|remote| url(&remote));
        let address = address.or_else(|| {
            remotes
                .iter()
                .any(|name| name == "origin")
                .then(|| url("origin"))?
        })?;
        source_control::recognize(&address)
    }

    fn local(&self) -> Result<Value, GitError> {
        let git = &self.git;
        let inside = git.run(
            "GitVcsDriver.detectRepository",
            &["rev-parse", "--is-inside-work-tree"],
        )?;
        if trim(&inside.stdout) == "false" || (!inside.ok() && is_no_repository(&inside.stderr)) {
            return Ok(no_repository());
        }

        const STATUS: &str = "GitVcsDriver.statusDetails.status";
        const INDEX: &str = "GitVcsDriver.statusDetails.indexPath";
        let absolute = |what: &[&str]| -> Result<Option<String>, GitError> {
            let mut args = vec!["rev-parse", "--path-format=absolute"];
            args.extend(what);
            let found = git.run(INDEX, &args)?;
            let line = found.stdout.strip_suffix('\n').unwrap_or(&found.stdout);
            Ok((found.ok() && line.starts_with('/')).then(|| line.to_owned()))
        };
        let index = absolute(&["--git-path", "index"])?;
        let root = absolute(&["--show-toplevel"])?;
        if index
            .as_ref()
            .is_some_and(|index| Path::new(&format!("{index}.lock")).exists())
        {
            let detail = "Git index is locked. Status will resume when the index lock is removed.";
            return Err(error(INDEX, git.cwd, detail));
        }

        let mut args = HARDENED.to_vec();
        args.extend(["status", "--porcelain=2", "--branch", "-z"]);
        if self.hides_untracked() {
            args.push("--untracked-files=normal");
        }
        args.push("--no-ahead-behind");
        let found = git.run(STATUS, &args)?;
        if !found.ok() {
            if is_no_repository(&found.stderr) {
                return Ok(no_repository());
            }
            return Err(refused(
                STATUS,
                git.cwd,
                &args,
                &found,
                "Git status failed.",
            ));
        }
        let mut status = parse_status(&found.stdout);
        // git also accepts these markers as branch names.
        if let Some(marker @ ("(detached)" | "(unknown)")) = status.branch.as_deref() {
            let named = git
                .run(STATUS, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .is_ok_and(|named| named.ok() && trim(&named.stdout) == marker);
            if !named {
                status.branch = None;
            }
        }
        let branch = status.branch.as_deref();

        let remotes = git.remotes().unwrap_or_default();
        let default = if remotes.is_empty() {
            None
        } else {
            git.default_branch(&remotes).unwrap_or_default()
        };
        let is_default = branch.is_some_and(|branch| match &default {
            Some(default) => branch == default,
            None => matches!(branch, "main" | "master"),
        });

        let listed: HashSet<&str> = status.paths.iter().map(String::as_str).collect();
        let mut files: Vec<Changes> = Vec::new();
        let mut place: HashMap<String, usize> = HashMap::new();
        // The commit status saw, so that both describe the same one.
        for change in numstat(git, status.head.as_deref().unwrap_or("HEAD"), None)? {
            // git reports a file whose times changed and contents did not.
            if change.added == 0 && change.removed == 0 && !listed.contains(change.path.as_str()) {
                continue;
            }
            if let Some(index) = place.get(&change.path) {
                files[*index].added += change.added;
                files[*index].removed += change.removed;
            } else {
                place.insert(change.path.clone(), files.len());
                files.push(change);
            }
        }
        let added = files.iter().map(|file| file.added).sum::<u64>();
        let removed = files.iter().map(|file| file.removed).sum::<u64>();

        let totals = root.as_deref().unwrap_or(git.cwd);
        let branch_changes = self
            .with_branch_changes
            .then(|| {
                git.at(totals)
                    .branch_changes(
                        branch,
                        &status.untracked,
                        status.head.as_deref(),
                        Path::new(index.as_deref().unwrap_or_default()),
                        (git.cwd == totals).then_some((added, removed)),
                    )
                    .ok()
            })
            .flatten();

        for path in status.paths {
            if !place.contains_key(&path) {
                place.insert(path.clone(), files.len());
                files.push(Changes {
                    path,
                    added: 0,
                    removed: 0,
                });
            }
        }
        files.sort_by(|a, b| compare_names(&a.path, &b.path));

        let mut working_tree = Map::new();
        if let Some(root) = &root {
            working_tree.insert("rootPath".into(), root.as_str().into());
        }
        let files = files.iter().map(|file| {
            json!({ "path": file.path, "insertions": file.added, "deletions": file.removed })
        });
        working_tree.insert("files".into(), files.collect());
        working_tree.insert("insertions".into(), added.into());
        working_tree.insert("deletions".into(), removed.into());

        let mut local = Map::new();
        local.insert("isRepo".into(), true.into());
        if let Some(provider) = self.provider(branch, &remotes) {
            local.insert("sourceControlProvider".into(), provider);
        }
        local.insert("hasPrimaryRemote".into(), (!remotes.is_empty()).into());
        local.insert("isDefaultRef".into(), is_default.into());
        local.insert("refName".into(), branch.into());
        if let Some(head) = &status.head {
            local.insert("headSha".into(), head.as_str().into());
        }
        local.insert("hasWorkingTreeChanges".into(), status.changed.into());
        local.insert("workingTree".into(), working_tree.into());
        if let Some((base, added, removed)) = branch_changes {
            local.insert(
                "branchChanges".into(),
                json!({ "baseRef": base, "insertions": added, "deletions": removed }),
            );
        }
        Ok(local.into())
    }
}

/// The parts of a folder's status that need no remote.
fn local_status(state_dir: &Path, cwd: &str, with_branch_changes: bool) -> Result<Value, GitError> {
    let request = Request {
        git: Git {
            cwd,
            ceiling: Some(state_dir.parent().unwrap_or(state_dir)),
        },
        with_branch_changes,
    };
    match request.local() {
        Err(error) if error.missing_folder => Ok(no_repository()),
        read => read,
    }
}

/// A local status for a client that lists no files.
fn without_files(local: &Value) -> Value {
    let mut local = local.clone();
    let Some(tree) = local["workingTree"].as_object_mut() else {
        return local;
    };
    let (insertions, deletions) = (
        tree.shift_remove("insertions"),
        tree.shift_remove("deletions"),
    );
    let files = tree.insert("files".into(), json!([])).unwrap_or_default();
    let files = files.as_array().cloned().unwrap_or_default();
    tree.insert("filesOmitted".into(), true.into());
    tree.insert("fileCount".into(), files.len().into());
    if !files.is_empty() {
        let list = files
            .iter()
            .map(|file| json!([file["path"], file["insertions"], file["deletions"]]));
        let digest = Sha256::digest(list.collect::<Value>().to_string());
        tree.insert("filesDigest".into(), hex::encode(digest)[..32].into());
    }
    for (name, value) in [("insertions", insertions), ("deletions", deletions)] {
        tree.insert(name.into(), value.unwrap_or_default());
    }
    local
}
