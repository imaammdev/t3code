//! What a thread's turns changed, from the snapshots kept of its folder.
//!
//! Files that a pull or rebase brought in during a turn are left out: they are
//! not the turn's work.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wire_rpc::{Failure, UnaryResult};

use super::git::{Git, GitError, Input, Output, Rule, told};
use super::{Detected, compare_names, detect, is_binary_name};
use crate::paths;
use crate::shell::ReadError;
use crate::workspace::folders;

/// The most commits, and moves of HEAD, that are looked at one by one.
const HEAD_MOVES_SCAN_LIMIT: usize = 512;
const REFS: &str = "refs/t3/orchestration-v2/checkpoints";
/// How much of one command line file names may take.
const MAX_PATHS: usize = 24_000;

struct Data {
    most: usize,
    cut: String,
    sql: Vec<String>,
}

static DATA: LazyLock<Data> = LazyLock::new(|| {
    let git: Value = serde_json::from_str(contract::GIT_JSON).expect("git.json parses");
    let words = |list: &Value| -> Vec<String> {
        let list = list.as_array().into_iter().flatten();
        list.filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let diff = &git["checkpointDiff"];
    Data {
        most: diff["maxBytes"].as_u64().unwrap_or_default() as usize,
        cut: diff["truncated"].as_str().unwrap_or_default().to_owned(),
        sql: words(&diff["sql"]),
    }
});

/// A thread's runs, checkpoint folders and checkpoints.
pub struct Recorded {
    pub runs: Vec<Value>,
    pub scopes: Vec<Value>,
    pub checkpoints: Vec<Value>,
}

/// `None` for a thread that is not there.
pub fn read(
    connection: &rusqlite::Connection,
    thread: &str,
) -> Result<Option<Recorded>, ReadError> {
    let known = "SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id = ?1";
    if !connection.prepare_cached(known)?.exists([thread])? {
        return Ok(None);
    }
    let rows = |sql: &str| -> Result<Vec<Value>, ReadError> {
        let mut statement = connection.prepare_cached(sql)?;
        let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let rows = statement.query_map([thread], |row| {
            let fields = names.iter().enumerate().map(|(index, name)| {
                let value = match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Integer(number) => number.into(),
                    rusqlite::types::ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
                    _ => Value::Null,
                };
                Ok((name.clone(), value))
            });
            Ok(Value::Object(fields.collect::<rusqlite::Result<_>>()?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    Ok(Some(Recorded {
        runs: rows(&DATA.sql[0])?,
        scopes: rows(&DATA.sql[1])?,
        checkpoints: rows(&DATA.sql[2])?,
    }))
}

pub struct File {
    pub path: String,
    pub previous: Option<String>,
    pub added: u64,
    pub removed: u64,
}

/// The files of `git diff --numstat -z`, by name.
pub fn numstat(output: &str) -> Vec<File> {
    let mut files = Vec::new();
    let mut records = output.split('\0');
    while let Some(record) = records.next() {
        let mut parts = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let count = |text: &str| text.parse::<u64>().ok();
        if (added != "-" && count(added).is_none()) || (removed != "-" && count(removed).is_none())
        {
            continue;
        }
        let (mut path, mut previous) = (path.to_owned(), None);
        if path.is_empty() {
            previous = records.next().map(str::to_owned);
            path = records.next().unwrap_or_default().to_owned();
        }
        if path.is_empty() {
            continue;
        }
        let binary = added == "-" || is_binary_name(&path);
        let counted = |text: &str| if binary { 0 } else { count(text).unwrap_or(0) };
        files.push(File {
            added: counted(added),
            removed: counted(removed),
            path,
            previous,
        });
    }
    files.sort_by(|a, b| compare_names(&a.path, &b.path));
    files
}

/// A patch where files of a binary format are only said to differ, as git says
/// of files whose first bytes are not text.
pub fn collapse_binary(output: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:index .*|(?:new|deleted) file mode) (?:120000|160000)$").expect("valid")
    });
    let (patch, cut) = match output.strip_suffix(DATA.cut.as_str()) {
        Some(patch) => (patch, DATA.cut.as_str()),
        None => (output, ""),
    };
    let lines: Vec<&str> = patch.split('\n').collect();
    let token = |line: &str| line.strip_suffix('\t').unwrap_or(line).to_owned();
    let mut kept: Vec<String> = Vec::new();
    let (mut in_header, mut skipping, mut changed) = (false, false, false);
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("diff --git ") {
            (in_header, skipping) = (true, false);
        } else if skipping {
            continue;
        } else if line.starts_with("@@") || (in_header && LINK.is_match(line)) {
            in_header = false;
        } else if in_header
            && let Some(old) = line.strip_prefix("--- ")
            && let Some(new) = lines
                .get(index + 1)
                .and_then(|next| next.strip_prefix("+++ "))
        {
            let (old, new) = (token(old), token(new));
            let path = if new == "/dev/null" { &old } else { &new };
            let path = path.strip_prefix('"').unwrap_or(path);
            if is_binary_name(path.strip_suffix('"').unwrap_or(path)) {
                kept.push(format!("Binary files {old} and {new} differ"));
                (skipping, changed) = (true, true);
                continue;
            }
        }
        kept.push((*line).to_owned());
    }
    if !changed {
        return output.to_owned();
    }
    let end = if skipping && patch.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    format!("{}{end}{cut}", kept.join("\n"))
}

/// Two snapshots of a folder that are compared.
struct Comparison<'a> {
    git: Git<'a>,
    from: String,
    to: String,
    ignore_whitespace: bool,
    /// Folders inside that have snapshots of their own.
    without: Vec<String>,
}

struct Reflog<'a> {
    commit: &'a str,
    fetched: bool,
    subject: &'a str,
}

impl<'a> Reflog<'a> {
    fn new(line: &'a str) -> Self {
        let mut parts = line.splitn(3, ' ');
        let commit = parts.next().unwrap_or_default();
        Self {
            commit,
            fetched: parts
                .next()
                .is_some_and(|name| name.starts_with("refs/remotes/")),
            subject: parts.next().unwrap_or_default(),
        }
    }

    /// Whether the commit was made here, and not only checked out or fetched.
    fn made_here(&self) -> bool {
        !self.fetched && told(Rule::RefMove, self.subject).is_none()
    }
}

fn lines(output: &Output) -> Vec<String> {
    let lines = output.stdout.split('\n').filter(|line| !line.is_empty());
    lines.map(str::to_owned).collect()
}

fn joined<'a>(names: impl IntoIterator<Item = &'a String>) -> String {
    names.into_iter().map(|name| format!("{name}\n")).collect()
}

impl Comparison<'_> {
    fn list(&self, args: &[&str], stdin: Option<String>) -> Result<Output, GitError> {
        const OPERATION: &str = "GitVcsDriver.checkpoints.listAuthoredPaths";
        let mut all = vec!["-c", "diff.relative=false", "-c", "log.showSignature=false"];
        all.extend(args);
        let input = Input {
            stdin,
            ..Input::default()
        };
        self.git.check_with(OPERATION, &all, input, None)
    }

    fn paths(&self, args: &[&str], stdin: Option<String>) -> Result<Vec<String>, GitError> {
        let mut all = args.to_vec();
        all.extend(["--name-only", "-z", "--no-renames"]);
        all.extend(["--ignore-submodules=none", "--no-ext-diff"]);
        let found = self.list(&all, stdin)?;
        let names = found.stdout.split('\0').filter(|name| !name.is_empty());
        Ok(names.map(str::to_owned).collect())
    }

    /// Where the turn began: its own snapshot, unless one was taken later that
    /// starts from it.
    fn start(&self) -> Result<String, GitError> {
        let from = format!("{}^{{commit}}", self.from);
        let to = format!("{}^2", self.to);
        let args = [
            "-c",
            "log.showSignature=false",
            "log",
            "--no-walk=unsorted",
            "--format=%H %P",
            &from,
            &to,
        ];
        let found = self
            .git
            .run("GitVcsDriver.checkpoints.resolveTurnStart", &args)?;
        let mut lines = found.stdout.trim_end().split('\n');
        let first = lines.next().unwrap_or_default().split(' ').next();
        let mut start = lines.next().unwrap_or_default().split(' ');
        let commit = start.next().unwrap_or_default();
        let is_later = found.ok() && start.nth(1).is_some_and(|parent| Some(parent) == first);
        Ok(if is_later {
            commit.to_owned()
        } else {
            self.from.clone()
        })
    }

    fn diff(
        &self,
        numstat: bool,
        only: Option<&[String]>,
        keep: Option<usize>,
    ) -> Result<Output, Value> {
        const OPERATION: &str = "GitVcsDriver.checkpoints.diffCheckpoints";
        let from = format!("{}^{{commit}}", self.start().map_err(|error| error.error)?);
        let to = format!("{}^{{commit}}", self.to);
        let mut args = vec!["-c", "diff.relative=false"];
        args.extend(["-c", "diff.suppressBlankEmpty=false", "diff"]);
        args.extend(if numstat {
            &["--numstat", "-z"][..]
        } else {
            &["--patch"]
        });
        args.extend(["--no-color", "--no-ext-diff", "--no-textconv"]);
        args.extend(["--ignore-submodules=none", "--submodule=short"]);
        args.extend(["--src-prefix=a/", "--dst-prefix=b/"]);
        if self.ignore_whitespace {
            args.push("--ignore-all-space");
        }
        args.extend([from.as_str(), to.as_str()]);
        let only: Vec<String> = (only.into_iter().flatten())
            .map(|file| format!(":(top,literal){file}"))
            .collect();
        let without = self.without.iter();
        let without: Vec<String> = without
            .map(|path| format!(":(exclude,literal){path}"))
            .collect();
        if !only.is_empty() || !without.is_empty() {
            args.push("--");
            if only.is_empty() {
                args.push(":(top)");
            }
            args.extend(only.iter().chain(&without).map(String::as_str));
        }
        let input = Input {
            keep,
            ..Input::default()
        };
        let found = self.git.run_with(OPERATION, &args, input);
        let found = found.map_err(|error| error.error)?;
        if found.ok() || found.truncated {
            return Ok(found);
        }
        let detail = match found.stderr.trim() {
            "" => "Checkpoint ref is unavailable for diff operation.",
            detail => detail,
        };
        let (cwd, code) = (self.git.cwd, found.code);
        let message = format!(
            "VCS process failed in {OPERATION}: git diff ({cwd}) exited with {code} - {detail}"
        );
        Err(json!({ "name": "VcsProcessExitError", "message": message }))
    }

    /// The paths this turn's own work touched, or `None` when HEAD did not
    /// move and everything is its own.
    fn authored(&self) -> Result<Option<HashSet<String>>, GitError> {
        let start = format!("{}^{{commit}}", self.start()?);
        let to = format!("{}^{{commit}}", self.to);
        let heads = self.list(
            &["log", "--no-walk=unsorted", "--format=%ct %P", &start, &to],
            None,
        )?;
        let heads: Vec<Vec<&str>> = (heads.stdout.trim_end().split('\n'))
            .map(|line| line.split(' ').collect())
            .collect();
        let word = |line: usize, at: usize| -> &str {
            heads
                .get(line)
                .and_then(|line| line.get(at))
                .copied()
                .unwrap_or_default()
        };
        let (since, start_head, end_head) = (word(0, 0), word(0, 1), word(1, 1));
        if start_head.is_empty() || end_head.is_empty() || start_head == end_head {
            return Ok(None);
        }
        let max_age = format!("--max-age={since}");
        let forward = format!("{start_head}..{end_head}");
        let recent = lines(&self.list(&["rev-list", &max_age, &forward], None)?);
        let mut paths = self.paths(&["diff", start_head, &start], None)?;
        paths.extend(self.paths(&["diff", end_head, &to], None)?);
        paths.extend(self.commit_paths(&[&format!("{end_head}..{start_head}")], None)?);

        let mut unproven: HashSet<String> = recent.iter().cloned().collect();
        if !recent.is_empty() && recent.len() <= HEAD_MOVES_SCAN_LIMIT {
            let count = format!("--max-count={HEAD_MOVES_SCAN_LIMIT}");
            let since = format!("--since=@{since}");
            let args = [
                "log",
                "--walk-reflogs",
                &count,
                "HEAD",
                &since,
                "--format=%H %gD %gs",
            ];
            // Without it the full reflogs are read below.
            for line in self.list(&args, None).iter().flat_map(lines) {
                let entry = Reflog::new(&line);
                if entry.made_here() {
                    unproven.remove(entry.commit);
                }
            }
        }
        let imported = match unproven.is_empty() {
            true => HashSet::new(),
            false => self
                .imported(&unproven, &max_age, start_head)
                .unwrap_or_default(),
        };
        let own: Vec<&String> = recent
            .iter()
            .filter(|commit| !imported.contains(*commit))
            .collect();
        if !own.is_empty() {
            let args = ["--no-walk=unsorted", "--stdin"];
            paths.extend(self.commit_paths(&args, Some(joined(own)))?);
        }
        Ok(Some(paths.into_iter().collect()))
    }

    /// What commits changed. Of a merge only what it changed itself, for which
    /// a git before 2.36 has no exact answer.
    fn commit_paths(&self, args: &[&str], stdin: Option<String>) -> Result<Vec<String>, GitError> {
        let merges = match remerges(&self.git) {
            true => "--diff-merges=remerge",
            false => "--cc",
        };
        let mut all = vec!["log"];
        all.extend(args);
        all.extend(["--format=", merges]);
        self.paths(&all, stdin)
    }

    /// The commits a fetch brought during the turn and that were not made here.
    fn imported(
        &self,
        commits: &HashSet<String>,
        max_age: &str,
        start_head: &str,
    ) -> Result<HashSet<String>, GitError> {
        let remote = self.containing(commits, "refs/remotes")?;
        if remote.is_empty() {
            return Ok(HashSet::new());
        }
        let walked = self.reflogs(&[], &remote, max_age)?;
        let mut tips: Vec<String> = (walked.iter().map(|line| Reflog::new(line)))
            .filter(|entry| entry.fetched && entry.subject != "update by push")
            .map(|entry| entry.commit.to_owned())
            .collect();
        if tips.is_empty() {
            return Ok(HashSet::new());
        }
        tips.push(format!("^{start_head}"));
        let fetched = self.list(&["rev-list", max_age, "--stdin"], Some(joined(&tips)))?;
        let mut fetched: HashSet<String> = (lines(&fetched).into_iter())
            .filter(|commit| commits.contains(commit))
            .collect();
        if fetched.is_empty() {
            return Ok(fetched);
        }
        let local = self.containing(&fetched, "refs/heads")?;
        for line in self.reflogs(&["--exclude=refs/*", "--all"], &local, max_age)? {
            let entry = Reflog::new(&line);
            if entry.made_here() {
                fetched.remove(entry.commit);
            }
        }
        Ok(fetched)
    }

    fn containing(&self, commits: &HashSet<String>, space: &str) -> Result<Vec<String>, GitError> {
        let args = ["rev-list", "--no-walk=unsorted", "--parents", "--stdin"];
        let listed = lines(&self.list(&args, Some(joined(commits)))?);
        // A ref that has a commit also has its ancestors: the oldest will do.
        let roots: Vec<&str> = (listed.iter())
            .filter_map(|line| {
                let (commit, parents) = line.split_once(' ').unwrap_or((line, ""));
                let has_older = parents.split(' ').any(|parent| commits.contains(parent));
                (!has_older).then_some(commit)
            })
            .collect();
        let mut refs = Vec::new();
        for chunk in roots.chunks(256) {
            let mut args = vec!["for-each-ref", "--format=%(refname)"];
            args.extend(chunk.iter().flat_map(|commit| ["--contains", commit]));
            args.push(space);
            for name in lines(&self.list(&args, None)?) {
                if !refs.contains(&name) {
                    refs.push(name);
                }
            }
        }
        Ok(refs)
    }

    fn reflogs(
        &self,
        more: &[&str],
        refs: &[String],
        max_age: &str,
    ) -> Result<Vec<String>, GitError> {
        let mut args = vec!["log", "--walk-reflogs"];
        args.extend(more);
        args.extend([
            max_age,
            "--format=%H %gD %gs",
            "--ignore-missing",
            "--stdin",
        ]);
        Ok(lines(&self.list(&args, Some(joined(refs)))?))
    }

    /// The files to show when some are not the turn's own work.
    fn retained(&self) -> Option<Vec<File>> {
        let authored = self.authored().ok()??;
        let files = numstat(&self.diff(true, None, None).ok()?.stdout);
        let all = files.len();
        let is_own = |file: &File| {
            authored.contains(&file.path)
                || (file.previous.as_ref()).is_some_and(|path| authored.contains(path))
        };
        let own: Vec<File> = files.into_iter().filter(is_own).collect();
        (own.len() < all).then_some(own)
    }

    fn patch(&self, most: usize) -> Result<String, Value> {
        let batches: Vec<Option<Vec<String>>> = match self.retained() {
            None => vec![None],
            Some(files) => batches(files).into_iter().map(Some).collect(),
        };
        let (mut patch, mut left) = (String::new(), most);
        for batch in batches {
            let raw = self.diff(false, batch.as_deref(), Some(left + 1))?;
            let shown = collapse_binary(&raw.stdout);
            patch.push_str(&shown);
            if raw.truncated || raw.stdout.len() > left {
                let mut end = most.saturating_sub(DATA.cut.len()).min(patch.len());
                while !patch.is_char_boundary(end) {
                    end -= 1;
                }
                patch.truncate(end);
                patch.push_str(&DATA.cut);
                break;
            }
            left = left.saturating_sub(shown.len());
        }
        Ok(patch)
    }
}

fn batches(files: Vec<File>) -> Vec<Vec<String>> {
    let mut batches: Vec<Vec<String>> = Vec::new();
    let mut length = 0;
    for file in files {
        let paths: Vec<String> = file.previous.into_iter().chain([file.path]).collect();
        let size: usize = paths
            .iter()
            .map(|path| path.encode_utf16().count() + 16)
            .sum();
        if batches.is_empty() || length + size > MAX_PATHS {
            batches.push(Vec::new());
            length = 0;
        }
        if let Some(batch) = batches.last_mut() {
            batch.extend(paths);
        }
        length += size;
    }
    batches
}

fn remerges(git: &Git<'_>) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let version = git.run("GitVcsDriver.version", &["version"]);
        let version = version.map(|output| output.stdout).unwrap_or_default();
        let version = version.strip_prefix("git version ").unwrap_or_default();
        let mut parts = version
            .split('.')
            .map(|part| part.trim().parse::<u32>().unwrap_or(0));
        (parts.next(), parts.next()) >= (Some(2), Some(36))
    })
}

fn has_checkpoint(git: &Git<'_>, name: &str) -> bool {
    let commit = format!("{name}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", &commit];
    let operation = "GitVcsDriver.checkpoints.resolveCheckpointCommit";
    matches!(detect(git), Ok(Detected::Repository)) && git.is(operation, &args).unwrap_or(false)
}

/// The ref a folder's snapshot is kept under.
pub fn checkpoint_ref(scope: &str, ordinal: u64) -> String {
    use base64::Engine;
    let key = &hex::encode(Sha256::digest(scope))[..32];
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key);
    format!("{REFS}/{key}/ordinal/{ordinal}")
}

/// What a folder held at one time, and what changed in it since the time before.
pub struct Snapshot {
    /// `ready`, `missing` for a folder git does not know, or `error`.
    pub status: &'static str,
    pub files: Vec<Value>,
}

impl Snapshot {
    fn without_files(status: &'static str) -> Self {
        Self {
            status,
            files: Vec::new(),
        }
    }
}

pub fn is_kept(cwd: &str, scope: &str, ordinal: u64) -> bool {
    let git = Git { cwd, ceiling: None };
    has_checkpoint(&git, &checkpoint_ref(scope, ordinal))
}

/// An earlier snapshot, as far as it was kept.
pub fn found(cwd: &str, scope: &str, ordinal: u64) -> Snapshot {
    Snapshot::without_files(match is_kept(cwd, scope, ordinal) {
        true => "ready",
        false => "missing",
    })
}

/// Keeps what a folder holds under a ref of its own, leaving the index and the
/// branches as they are.
pub fn keep(cwd: &str, scope: &str, ordinal: u64) -> Snapshot {
    let git = Git { cwd, ceiling: None };
    if !matches!(detect(&git), Ok(Detected::Repository)) {
        return Snapshot::without_files("missing");
    }
    let name = checkpoint_ref(scope, ordinal);
    if let Err(failure) = commit_folder(&git, &name) {
        eprintln!("keeping what {cwd} holds: {}", failure.error);
        return Snapshot::without_files("error");
    }
    let Some(before) = ordinal.checked_sub(1) else {
        return Snapshot::without_files("ready");
    };
    let from = checkpoint_ref(scope, before);
    if !has_checkpoint(&git, &from) {
        return Snapshot::without_files("ready");
    }
    let compared = Comparison {
        git,
        from,
        to: name,
        ignore_whitespace: false,
        without: Vec::new(),
    };
    let files = compared.retained().or_else(|| {
        let output = compared.diff(true, None, None).ok()?;
        Some(numstat(&output.stdout))
    });
    let files = files.into_iter().flatten().map(|file| {
        json!({
            "path": file.path,
            "kind": "modified",
            "additions": file.added,
            "deletions": file.removed,
        })
    });
    Snapshot {
        status: "ready",
        files: files.collect(),
    }
}

/// Commits everything in a folder's repository to a ref.
fn commit_folder(git: &Git<'_>, name: &str) -> Result<(), GitError> {
    const OPERATION: &str = "GitVcsDriver.checkpoints.captureCheckpoint";
    const AUTHOR: [(&str, &str); 4] = [
        ("GIT_AUTHOR_NAME", "T3 Code"),
        ("GIT_AUTHOR_EMAIL", "t3code@users.noreply.github.com"),
        ("GIT_COMMITTER_NAME", "T3 Code"),
        ("GIT_COMMITTER_EMAIL", "t3code@users.noreply.github.com"),
    ];
    let index = std::env::temp_dir().join(format!("t3-checkpoint-{}", uuid::Uuid::new_v4()));
    let run = |args: &[&str]| {
        let input = Input {
            index: Some(&index),
            env: &AUTHOR,
            ..Input::default()
        };
        let output = git.check_with(OPERATION, args, input, None)?;
        Ok::<_, GitError>(super::git::trim(&output.stdout).to_owned())
    };
    let kept = (|| {
        let head = git.is(
            OPERATION,
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        )?;
        run(match head {
            true => &["read-tree", "HEAD"],
            false => &["read-tree", "--empty"],
        })?;
        run(&["-c", "core.safecrlf=false", "add", "-A", "--", "."])?;
        let tree = run(&["write-tree"])?;
        let message = format!(
            "t3 checkpoint ref={name}\n\nT3-Captured-At: {}",
            crate::auth::now_millis()
        );
        let mut args = vec!["commit-tree", tree.as_str()];
        if head {
            args.extend(["-p", "HEAD"]);
        }
        args.extend(["-m", message.as_str()]);
        let commit = run(&args)?;
        run(&[
            "-c",
            "core.hooksPath=/dev/null",
            "update-ref",
            name,
            &commit,
        ])
    })();
    let _ = std::fs::remove_file(&index);
    let _ = std::fs::remove_file(index.with_extension("lock"));
    kept.map(|_| ())
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

fn ordinal(value: &Value) -> u64 {
    value["ordinalWithinScope"].as_u64().unwrap_or(0)
}

/// For each folder, the folders inside it that have snapshots of their own.
fn nested(scopes: &[&Value]) -> HashMap<String, Vec<String>> {
    let resolved: Vec<(&str, String)> = (scopes.iter())
        .map(|scope| {
            let cwd = text(scope, "cwd");
            let real = paths::real(cwd).unwrap_or_else(|_| paths::resolve(cwd, ""));
            (text(scope, "id"), real)
        })
        .collect();
    let mut nested = HashMap::new();
    for (id, outer) in &resolved {
        let prefix = format!("{}/", outer.trim_end_matches('/'));
        let mut inside: Vec<&str> = Vec::new();
        for (_, inner) in &resolved {
            if let Some(path) = inner.strip_prefix(&prefix).filter(|path| !path.is_empty())
                && !inside.contains(&path)
            {
                inside.push(path);
            }
        }
        if inside.is_empty() {
            continue;
        }
        let modules = std::fs::read_to_string(Path::new(outer).join(".gitmodules"));
        let modules = folders::submodule_paths(&modules.unwrap_or_default());
        let is_below = |path: &str, other: &str| {
            path.strip_prefix(other)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        let kept: Vec<String> = (inside.iter())
            .filter(|path| {
                !modules
                    .iter()
                    .any(|module| module == *path || is_below(path, module))
                    && !inside.iter().any(|other| is_below(path, other))
            })
            .map(|path| (*path).to_owned())
            .collect();
        if !kept.is_empty() {
            nested.insert((*id).to_owned(), kept);
        }
    }
    nested
}

/// The turns asked for, and the snapshots they are told from.
struct Turns<'a> {
    recorded: &'a Recorded,
    ceiling: Option<&'a Path>,
    from: u64,
    to: u64,
    ignore_whitespace: bool,
}

/// `orchestration.getTurnDiff` and `orchestration.getFullThreadDiff`.
pub fn turn_diff(
    recorded: impl FnOnce(&str) -> Result<Option<Recorded>, ReadError>,
    ceiling: Option<&Path>,
    sent: &Value,
    whole_thread: bool,
) -> UnaryResult {
    let thread = text(sent, "threadId");
    let from = sent["fromTurnCount"].as_u64().unwrap_or(0);
    let to = sent["toTurnCount"].as_u64().unwrap_or(0);
    let answer = |diff: String, repositories: Option<Vec<Value>>| {
        let mut answer = json!({
            "fromTurnCount": from,
            "toTurnCount": to,
            "threadId": thread,
            "diff": diff,
        });
        if let Some(repositories) = repositories {
            answer["repositories"] = repositories.into();
        }
        answer
    };
    if from == to {
        return Ok(answer(String::new(), None));
    }
    let fail = |cause: Value| {
        let (tag, message) = match whole_thread {
            false => ("OrchestrationGetTurnDiffError", "Failed to load turn diff"),
            true => (
                "OrchestrationGetFullThreadDiffError",
                "Failed to load full thread diff",
            ),
        };
        Failure::Fail(json!({ "_tag": tag, "message": message, "cause": cause }))
    };
    const OPERATION: &str = "CheckpointDiffQuery.getTurnDiff";
    let recorded = match recorded(thread) {
        Ok(Some(recorded)) => recorded,
        missing => {
            let message = format!(
                "Checkpoint invariant violation in {OPERATION}: Thread '{thread}' not found."
            );
            let cause = match missing {
                Err(error) => json!({ "name": "Error", "message": format!("{error:?}") }),
                _ => json!({
                    "name": "OrchestratorProjectionError",
                    "message": format!("Failed to load orchestration projection for thread {thread}."),
                    "cause": {
                        "name": "ProjectionStoreThreadNotFoundError",
                        "message": format!("No orchestration projection exists for thread {thread}."),
                    },
                }),
            };
            let name = "CheckpointThreadNotFoundError";
            return Err(fail(
                json!({ "name": name, "message": message, "cause": cause }),
            ));
        }
    };
    let turns = Turns {
        recorded: &recorded,
        ceiling,
        from,
        to,
        ignore_whitespace: sent["ignoreWhitespace"] != false,
    };
    match turns.diff(thread) {
        Ok((diff, repositories)) => Ok(answer(diff, repositories)),
        Err(cause) => Err(fail(cause)),
    }
}

type Shown = (String, Option<Vec<Value>>);

impl Turns<'_> {
    fn git<'a>(&'a self, cwd: &'a str) -> Git<'a> {
        Git {
            cwd,
            ceiling: self.ceiling,
        }
    }

    fn diff(&self, thread: &str) -> Result<Shown, Value> {
        let Recorded {
            runs,
            scopes,
            checkpoints,
        } = self.recorded;
        let ended: HashSet<&str> = (runs.iter())
            .filter(|run| {
                matches!(
                    text(run, "status"),
                    "completed" | "interrupted" | "cancelled" | "failed"
                )
            })
            .map(|run| text(run, "id"))
            .collect();
        let one_turn = self.to == self.from + 1;
        let has_repositories = scopes
            .iter()
            .any(|scope| scope["repositoryPath"].is_string());
        let is_status = |checkpoint: &Value, status: &str| checkpoint["status"] == status;
        let turns: Vec<&Value> = (checkpoints.iter())
            .filter(|checkpoint| {
                (is_status(checkpoint, "ready")
                    || is_status(checkpoint, "missing")
                    || (is_status(checkpoint, "error") && has_repositories && one_turn))
                    && !checkpoint["appRunOrdinal"].is_null()
                    && ended.contains(text(checkpoint, "runId"))
            })
            .collect();
        let run_ordinal = |checkpoint: &Value| checkpoint["appRunOrdinal"].as_u64();
        let latest = turns
            .iter()
            .filter_map(|turn| run_ordinal(turn))
            .max()
            .unwrap_or(0);
        let unavailable = |count: u64, name: &str, why: String| {
            let message = format!("Checkpoint unavailable for thread {thread} turn {count}: {why}");
            json!({ "name": name, "message": message })
        };
        let no_ref = |count: u64| {
            let why = format!("Checkpoint ref is unavailable for turn {count}.");
            unavailable(count, "CheckpointRefUnavailableError", why)
        };
        if self.to > latest {
            let why = format!(
                "Turn diff range exceeds current turn count: requested {}, current {latest}.",
                self.to
            );
            return Err(unavailable(
                self.to,
                "CheckpointTurnRangeUnavailableError",
                why,
            ));
        }
        let to = turns.iter().find(|turn| run_ordinal(turn) == Some(self.to));
        let to = *to.ok_or_else(|| no_ref(self.to))?;
        let scope = scopes.iter().find(|scope| scope["id"] == to["scopeId"]);
        let scope = scope.ok_or_else(|| {
            json!({
                "name": "CheckpointWorkspacePathMissingError",
                "message": format!("Checkpoint invariant violation in CheckpointDiffQuery.getTurnDiff: Workspace path missing for thread '{thread}' when computing turn diff."),
            })
        })?;
        let inside = has_repositories.then(|| {
            let recorded = scopes.iter().filter(|scope| {
                scope["repositoryPath"].is_string()
                    && checkpoints.iter().any(|checkpoint| {
                        checkpoint["scopeId"] == scope["id"]
                            && !checkpoint["runId"].is_null()
                            && ordinal(checkpoint) <= self.to
                    })
            });
            nested(&std::iter::once(scope).chain(recorded).collect::<Vec<_>>())
        });
        let with_repositories = |diff: String| match &inside {
            None => (diff, None),
            Some(inside) => self.repositories(diff, text(scope, "cwd"), inside),
        };
        let repositories_alone = |count: u64| {
            if one_turn {
                let shown = with_repositories(String::new());
                if shown.1.as_ref().is_some_and(|list| !list.is_empty()) {
                    return Ok(shown);
                }
            }
            Err(no_ref(count))
        };
        if is_status(to, "missing") {
            return Ok(with_repositories(String::new()));
        }
        if is_status(to, "error") {
            return repositories_alone(self.to);
        }
        let git = self.git(text(scope, "cwd"));
        let Some(from) = self.start_ref(&git, scope, to, &turns, &ended) else {
            return repositories_alone(self.from);
        };
        if !matches!(detect(&git), Ok(Detected::Repository)) {
            let message = format!(
                "VCS operation is unsupported for unknown in VcsDriverRegistry.resolve: No supported VCS repository was detected at {}.",
                git.cwd
            );
            return Err(json!({ "name": "VcsUnsupportedOperationError", "message": message }));
        }
        let without = inside
            .as_ref()
            .and_then(|inside| inside.get(text(scope, "id")));
        let comparison = Comparison {
            git,
            from,
            to: text(to, "ref").to_owned(),
            ignore_whitespace: self.ignore_whitespace,
            without: without.cloned().unwrap_or_default(),
        };
        Ok(with_repositories(comparison.patch(DATA.most)?))
    }

    /// The snapshot the turns are compared with.
    fn start_ref(
        &self,
        git: &Git<'_>,
        scope: &Value,
        to: &Value,
        turns: &[&Value],
        ended: &HashSet<&str>,
    ) -> Option<String> {
        let checkpoints = &self.recorded.checkpoints;
        let kept = |checkpoint: &Value| {
            let name = text(checkpoint, "ref");
            let usable = checkpoint["status"] == "ready" || has_checkpoint(git, name);
            usable.then(|| name.to_owned())
        };
        let mut from = None;
        let mut missing_baseline = false;
        if self.from == 0 {
            let first = self
                .recorded
                .scopes
                .iter()
                .find(|scope| scope["kind"] == "root_run");
            if let Some(first) = first {
                let name = checkpoint_ref(text(first, "id"), 0);
                let recorded_as_lost = checkpoints.iter().any(|checkpoint| {
                    checkpoint["scopeId"] == first["id"]
                        && ordinal(checkpoint) == 0
                        && matches!(text(checkpoint, "status"), "missing" | "error")
                });
                missing_baseline = recorded_as_lost && !has_checkpoint(git, &name);
                from = (!missing_baseline).then_some(name);
            }
        } else {
            if self.to == self.from + 1 {
                let parent = checkpoints.iter().find(|checkpoint| {
                    checkpoint["status"] != "stale"
                        && checkpoint["scopeId"] == to["scopeId"]
                        && ordinal(checkpoint) + 1 == ordinal(to)
                });
                from = parent.and_then(kept);
            }
            from = from.or_else(|| {
                let ready = turns
                    .iter()
                    .find(|turn| turn["status"] == "ready" && turn["appRunOrdinal"] == self.from);
                ready.map(|turn| text(turn, "ref").to_owned())
            });
        }
        if from.is_some() || (self.from == 0 && !missing_baseline) {
            return from;
        }
        let mut candidates: Vec<&Value> = (checkpoints.iter())
            .filter(|checkpoint| {
                let run = &checkpoint["runId"];
                checkpoint["scopeId"] == scope["id"]
                    && checkpoint["status"] != "stale"
                    && (run.is_null() || run.as_str().is_some_and(|run| ended.contains(run)))
                    && match self.from {
                        0 => ordinal(checkpoint) > 0,
                        from => checkpoint["appRunOrdinal"] == from && !run.is_null(),
                    }
                    && ordinal(checkpoint) < ordinal(to)
            })
            .collect();
        candidates.sort_by_key(|checkpoint| ordinal(checkpoint));
        candidates.into_iter().find_map(kept)
    }

    /// The patches of a thread's other repositories, in what room is left.
    fn repositories(
        &self,
        mut diff: String,
        cwd: &str,
        inside: &HashMap<String, Vec<String>>,
    ) -> Shown {
        let cut = DATA.cut.as_str();
        let mut left = DATA.most.saturating_sub(diff.len());
        let mut found: Vec<Value> = Vec::new();
        if left <= cut.len() && diff.ends_with(cut) {
            return (diff, Some(found));
        }
        for scope in &self.recorded.scopes {
            if !scope["repositoryPath"].is_string() {
                continue;
            }
            let Some(comparison) = self.repository(scope, inside) else {
                continue;
            };
            if !comparison
                .diff(true, None, None)
                .is_ok_and(|found| !found.stdout.is_empty())
            {
                continue;
            }
            if left <= cut.len() {
                let last = found
                    .last()
                    .map_or(diff.as_str(), |last| text(last, "diff"));
                if last.ends_with(cut) {
                    break;
                }
                if comparison.retained().is_some_and(|files| files.is_empty()) {
                    continue;
                }
                let more = format!("{last}{cut}");
                match found.last_mut() {
                    Some(last) => last["diff"] = more.into(),
                    None => diff = more,
                }
                break;
            }
            let patch = comparison.patch(left).unwrap_or_default();
            if patch.is_empty() {
                continue;
            }
            left = left.saturating_sub(patch.len());
            let folder = text(scope, "cwd");
            let name = match scope["label"].as_str() {
                Some(label) => label,
                None => folder.rsplit('/').next().unwrap_or_default(),
            };
            found.push(json!({
                "name": name,
                "repositoryPath": scope["repositoryPath"],
                "relativePath": paths::relative(cwd, folder),
                "diff": patch,
            }));
        }
        (diff, Some(found))
    }

    fn repository<'a>(
        &'a self,
        scope: &'a Value,
        inside: &HashMap<String, Vec<String>>,
    ) -> Option<Comparison<'a>> {
        let git = self.git(text(scope, "cwd"));
        let mut ready: Vec<&Value> = (self.recorded.checkpoints.iter())
            .filter(|checkpoint| {
                let at = ordinal(checkpoint);
                // The turn after a failed snapshot can save its start there.
                let saved = || {
                    checkpoint["status"] == "error"
                        && at == self.from
                        && has_checkpoint(&git, text(checkpoint, "ref"))
                };
                checkpoint["scopeId"] == scope["id"]
                    && (self.from..=self.to).contains(&at)
                    && (checkpoint["status"] == "ready" || saved())
            })
            .collect();
        ready.sort_by_key(|checkpoint| ordinal(checkpoint));
        let from = *ready.first()?;
        let to = *ready
            .iter()
            .rfind(|checkpoint| !checkpoint["runId"].is_null())?;
        if std::ptr::eq(from, to) {
            return None;
        }
        Some(Comparison {
            from: text(from, "ref").to_owned(),
            to: text(to, "ref").to_owned(),
            ignore_whitespace: self.ignore_whitespace,
            without: inside.get(text(scope, "id")).cloned().unwrap_or_default(),
            git,
        })
    }
}
