//! Commits the working tree, or the files that were picked from it.

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use super::git::{Git, GitError, Input, Output, error, trim};
use super::refs::unrun;
use super::watched::Heard;
use crate::paths;

const COMMIT: &str = "GitVcsDriver.commit";
const TIMEOUT: Duration = Duration::from_secs(10 * 60);
const WHOLE_INDEX: [&str; 4] = [
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
];
/// Compares everything a commit would hold, submodules and folders above too.
const COMMIT_DIFF: [&str; 6] = [
    "-c",
    "diff.relative=false",
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=none",
];

pub struct Message<'a> {
    pub subject: &'a str,
    pub body: &'a str,
}

pub struct Committed {
    pub id: String,
    /// The commit is there, but the index still shows its files as changed.
    pub index_is_behind: bool,
}

/// Where a commit is staged first, so that looking leaves nothing behind.
struct Scratch {
    folder: PathBuf,
}

impl Scratch {
    fn in_folder(parent: &Path) -> std::io::Result<Self> {
        let name = format!("t3code-commit-index-{}", uuid::Uuid::new_v4());
        let folder = parent.join(name);
        std::fs::create_dir(&folder)?;
        Ok(Self { folder })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// Copies an index with its time, in whole seconds, which tells git which
/// entries it must look at again.
fn copy_index(from: &Path, to: &Path) -> std::io::Result<()> {
    let modified = std::fs::metadata(from)?.modified()?;
    std::fs::copy(from, to)?;
    let age = modified.duration_since(std::time::UNIX_EPOCH);
    let seconds = Duration::from_secs(age.unwrap_or_default().as_secs());
    let copy = OpenOptions::new().write(true).open(to)?;
    copy.set_modified(std::time::UNIX_EPOCH + seconds)
}

type Entries = BTreeMap<String, String>;

fn entries(stdout: &str) -> Entries {
    let mut entries = Entries::new();
    for record in stdout.split('\0') {
        if let Some((_, file)) = record.split_once('\t') {
            let known = entries.entry(file.to_owned()).or_default();
            *known += &format!("{record}\0");
        }
    }
    entries
}

fn names(output: &Output) -> Vec<String> {
    let names = output.stdout.split('\0').filter(|name| !name.is_empty());
    names.map(str::to_owned).collect()
}

fn pathspecs(files: &[String]) -> String {
    files
        .iter()
        .map(|file| format!(":(top,literal){file}\0"))
        .collect()
}

const FROM_STDIN: [&str; 2] = ["--pathspec-from-file=-", "--pathspec-file-nul"];

/// Whether added lines hold both ends of a conflict.
fn adds_conflict(added: &str, size: usize) -> bool {
    static BOUNDARY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^~(<+|>+)[ \t\r\n]").expect("a pattern"));
    let mut found = (false, false);
    // The pattern takes the line's end, which the last line may lack.
    for marker in BOUNDARY.captures_iter(&format!("{added}\n")) {
        if marker[1].len() == size {
            found.0 |= marker[1].starts_with('<');
            found.1 |= marker[1].starts_with('>');
        }
    }
    found == (true, true)
}

/// The index as it was, to go back to when the commit fails.
struct Before {
    scratch: Scratch,
    index: PathBuf,
    head: String,
    staged: Option<Entries>,
}

impl Git<'_> {
    fn commit_error(&self, operation: &str, detail: &str) -> GitError {
        unrun(operation, "git commit", self.cwd, detail)
    }

    fn git_path(&self, operation: &str, name: &str) -> Result<PathBuf, GitError> {
        let found = self.check(operation, &["rev-parse", "--git-path", name])?;
        let real = paths::real(self.cwd).unwrap_or_else(|_| self.cwd.to_owned());
        let named = found.stdout.strip_suffix('\n').unwrap_or(&found.stdout);
        Ok(paths::resolve(&real, named).into())
    }

    fn is_merging(&self) -> Result<bool, GitError> {
        let operation = "GitVcsDriver.commit.mergeHead";
        Ok(self.git_path(operation, "MERGE_HEAD")?.exists())
    }

    fn head_commit(&self, operation: &str) -> Result<String, GitError> {
        let found = self.run(operation, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
        Ok(found.stdout.trim().to_owned())
    }

    fn expects(&self, branch: Option<&str>) -> Result<(), GitError> {
        let Some(branch) = branch else {
            return Ok(());
        };
        if self.current_branch()?.as_deref() == Some(branch) {
            return Ok(());
        }
        let detail = format!(
            "{branch} is no longer checked out at {}. Nothing was committed.",
            self.cwd
        );
        let mut failure = error(COMMIT, self.cwd, &detail);
        failure.error["argumentCount"] = 1.into();
        Err(failure)
    }

    /// Whether there is anything to commit, told from a copy of the index.
    pub fn has_changes_to_commit(&self, files: &[String]) -> Result<bool, GitError> {
        const OPERATION: &str = "GitVcsDriver.prepareCommitContext";
        let broken = |_| {
            let detail = "Failed to prepare the temporary commit index.";
            unrun(OPERATION, "git", self.cwd, detail)
        };
        let index = self.git_path(OPERATION, "index")?;
        let objects = self.git_path(OPERATION, "objects")?;
        let scratch = Scratch::in_folder(&std::env::temp_dir()).map_err(broken)?;
        let copy = scratch.file("index");
        let own = scratch.file("objects");
        std::fs::create_dir(&own).map_err(broken)?;
        let (own, objects) = (own.to_string_lossy(), objects.to_string_lossy());
        let env = [
            ("GIT_OBJECT_DIRECTORY", own.as_ref()),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects.as_ref()),
        ];
        let input = || Input {
            index: Some(&copy),
            env: &env,
            ..Input::default()
        };
        let mut args = WHOLE_INDEX.to_vec();
        if index.exists() {
            copy_index(&index, &copy).map_err(broken)?;
            args.extend(["update-index", "--no-split-index"]);
        } else {
            args.extend(["read-tree", "--empty"]);
        }
        self.check_with(OPERATION, &args, input(), None)?;
        self.stage(files, &input)?;
        let mut args = COMMIT_DIFF.to_vec();
        args.extend(["--cached", "--name-status"]);
        let staged = self.check_with(OPERATION, &args, input(), None)?;
        Ok(!staged.stdout.trim().is_empty() || self.is_merging()?)
    }

    /// Stages every change, or the changes of the files named. `input` says
    /// which index; the default one is the checkout's own.
    fn stage<'a>(&self, files: &[String], input: &dyn Fn() -> Input<'a>) -> Result<(), GitError> {
        let is_copy = input().index.is_some();
        let run = |operation: &str, args: &[&str], stdin: Option<String>| {
            let mut all = if is_copy {
                WHOLE_INDEX.to_vec()
            } else {
                Vec::new()
            };
            all.extend(args);
            let input = Input { stdin, ..input() };
            self.check_with(&format!("{COMMIT}.{operation}"), &all, input, None)
        };
        if files.is_empty() {
            self.refuse_conflicts(input)?;
            run("addAll", &["add", "-A"], None)?;
            return Ok(());
        }
        if !is_copy {
            self.refuse_partial()?;
        }
        // A reset forgets files that were added although they are ignored.
        let mut ignored = Entries::new();
        for part in files.chunks(100) {
            let mut args = vec![
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-standard",
                "--stage",
                "--full-name",
                "-z",
                "--",
            ];
            let named: Vec<String> = part.iter().map(|f| format!(":(top,literal){f}")).collect();
            args.extend(named.iter().map(String::as_str));
            let listed = self.check_with(COMMIT, &args, input(), None)?;
            ignored.extend(entries(&listed.stdout).into_iter().filter(|(_, record)| {
                record.matches('\0').count() == 1
                    && record
                        .split('\t')
                        .next()
                        .is_some_and(|it| it.ends_with(" 0"))
            }));
        }
        if is_copy {
            let head = self.head_commit("GitVcsDriver.prepareCommitContext.head")?;
            let tree = if head.is_empty() { "--empty" } else { "HEAD" };
            run("readTree", &["read-tree", tree], None)?;
        } else {
            let args = ["reset", "--quiet", FROM_STDIN[0], FROM_STDIN[1]];
            run("reset", &args, Some(pathspecs(files)))?;
        }
        if !ignored.is_empty() {
            let records: String = ignored.values().map(String::as_str).collect();
            let args = ["update-index", "-z", "--index-info"];
            run("restoreStagedIgnored", &args, Some(records))?;
            let kept: Vec<String> = ignored.keys().cloned().collect();
            let args = ["add", "-u", FROM_STDIN[0], FROM_STDIN[1]];
            run("addSelectedIgnored", &args, Some(pathspecs(&kept)))?;
        }
        let rest = files.iter().filter(|file| !ignored.contains_key(*file));
        let rest: Vec<String> = rest.cloned().collect();
        if !rest.is_empty() {
            let args = ["add", "-A", FROM_STDIN[0], FROM_STDIN[1]];
            run("addSelected", &args, Some(pathspecs(&rest)))?;
        }
        Ok(())
    }

    /// Some of the files cannot be committed while a merge or the like is
    /// unfinished.
    fn refuse_partial(&self) -> Result<(), GitError> {
        const OPERATION: &str = "GitVcsDriver.commit.mergeHead";
        for (head, name) in [
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("sequencer", "cherry-pick or revert"),
        ] {
            let mut found = self.git_path(OPERATION, head)?.exists();
            if !found && matches!(head, "CHERRY_PICK_HEAD" | "REVERT_HEAD") {
                let args = [
                    "-c",
                    "core.warnAmbiguousRefs=false",
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--symbolic-full-name",
                    head,
                ];
                found = self.run(OPERATION, &args)?.stdout.trim() == head;
            }
            if found {
                return Err(self.commit_error(
                    COMMIT,
                    &format!("Cannot commit selected files during a {name}. Commit all files to finish the {name}."),
                ));
            }
        }
        Ok(())
    }

    /// `git add -A` takes a conflict for resolved, so one that is not stops here.
    fn refuse_conflicts<'a>(&self, input: &dyn Fn() -> Input<'a>) -> Result<(), GitError> {
        const OPERATION: &str = "GitVcsDriver.commit.conflictMarkers";
        let args = [
            "-c",
            "diff.relative=false",
            "diff",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ];
        let unmerged = names(&self.check_with(OPERATION, &args, input(), None)?);
        if unmerged.is_empty() {
            return Ok(());
        }
        let root = self.check(OPERATION, &["rev-parse", "--show-toplevel"])?;
        let root = self
            .at(root.stdout.strip_suffix('\n').unwrap_or(&root.stdout))
            .cwd
            .to_owned();
        let asked = Input {
            stdin: Some(unmerged.iter().map(|name| format!("{name}\0")).collect()),
            ..input()
        };
        let args = ["check-attr", "-z", "--stdin", "conflict-marker-size"];
        let sizes = self.at(&root).check_with(OPERATION, &args, asked, None)?;
        let sizes: Vec<&str> = sizes.stdout.split('\0').collect();
        let mut conflicted = Vec::new();
        for (index, file) in unmerged.iter().enumerate() {
            let size = sizes.get(index * 3 + 2).and_then(|size| size.parse().ok());
            let named = format!(":(top,literal){file}");
            let args = [
                "-c",
                "diff.relative=false",
                "diff",
                "--ours",
                "--text",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
                "--unified=0",
                "--output-indicator-new=~",
                "--",
                &named,
            ];
            let added = self
                .check_with(OPERATION, &args, input(), None)
                .map_err(|cause| {
                    let detail = format!("Could not check {file} for conflict markers.");
                    let mut failure = self.commit_error(OPERATION, &detail);
                    failure.error["cause"] = cause.error;
                    failure
                })?;
            if adds_conflict(&added.stdout, size.filter(|size| *size > 0).unwrap_or(7)) {
                conflicted.push(file.as_str());
            }
        }
        if conflicted.is_empty() {
            return Ok(());
        }
        let detail = format!(
            "Cannot commit with unresolved merge conflicts in {}. Resolve them, then commit.",
            conflicted.join(", ")
        );
        Err(self.commit_error(COMMIT, &detail))
    }

    fn index_before(&self) -> Result<Before, GitError> {
        const OPERATION: &str = "GitVcsDriver.commit.snapshotIndex";
        let broken = |_| {
            let detail = "Could not save the Git index before staging the commit.";
            self.commit_error(OPERATION, detail)
        };
        let named = self.git_path(OPERATION, "index")?;
        let index = std::fs::canonicalize(&named).unwrap_or(named);
        let folder = index.parent().unwrap_or(Path::new("/"));
        let scratch = Scratch::in_folder(folder).map_err(broken)?;
        let backup = scratch.file("index");
        let input = || Input {
            index: Some(&backup),
            ..Input::default()
        };
        if index.exists() {
            copy_index(&index, &backup).map_err(broken)?;
        } else {
            self.check_with(OPERATION, &["read-tree", "--empty"], input(), None)?;
        }
        let args = [
            "-c",
            "core.splitIndex=false",
            "update-index",
            "--no-split-index",
        ];
        self.check_with(OPERATION, &args, input(), None)?;
        Ok(Before {
            head: self.head_commit(OPERATION)?,
            scratch,
            index,
            staged: None,
        })
    }

    fn all_entries(&self) -> Option<Entries> {
        const OPERATION: &str = "GitVcsDriver.commit.snapshotIndex";
        let root = self.root().ok()??;
        let args = ["ls-files", "--stage", "-z"];
        let listed = self.at(&root).check(OPERATION, &args).ok()?;
        Some(entries(&listed.stdout))
    }

    /// Puts the index back, but for what others staged meanwhile. Whatever is
    /// checked out by now owns it, so a move leaves it alone.
    fn restore(&self, before: &Before) {
        const OPERATION: &str = "GitVcsDriver.commit.snapshotIndex";
        let mut lock = before.index.clone().into_os_string();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        if (OpenOptions::new().write(true).create_new(true).open(&lock)).is_err() {
            return;
        }
        let put_back = || -> Option<()> {
            if self.head_commit(OPERATION).ok()? != before.head {
                return None;
            }
            if let Some(staged) = &before.staged {
                let current = self.all_entries()?;
                let every: HashSet<&String> = staged.keys().chain(current.keys()).collect();
                let mut records = String::new();
                for file in every {
                    let (now, then) = (current.get(file), staged.get(file));
                    if now != then {
                        let id = now.or(then)?.split(' ').nth(1)?;
                        records += &format!("0 {id}\t{file}\0");
                        records += now.map_or("", String::as_str);
                    }
                }
                if !records.is_empty() {
                    let backup = before.scratch.file("index");
                    let input = Input {
                        index: Some(&backup),
                        stdin: Some(records),
                        ..Input::default()
                    };
                    let args = [
                        "-c",
                        "core.splitIndex=false",
                        "update-index",
                        "-z",
                        "--index-info",
                    ];
                    let root = self.root().ok()??;
                    self.at(&root)
                        .check_with(OPERATION, &args, input, None)
                        .ok()?;
                }
            }
            std::fs::rename(before.scratch.file("index"), &before.index).ok()
        };
        put_back();
        let _ = std::fs::remove_file(&lock);
    }

    /// Commits, or answers nothing when there is nothing to commit. `unsure`
    /// says that nobody has looked for changes yet.
    pub fn commit(
        &self,
        message: &Message<'_>,
        files: &[String],
        branch: Option<&str>,
        unsure: bool,
        heard: &mut dyn FnMut(Heard<'_>) -> bool,
    ) -> Result<Option<Committed>, GitError> {
        self.expects(branch)?;
        let mut staged = COMMIT_DIFF.to_vec();
        staged.extend(["--cached", "--quiet"]);
        if unsure
            && !self.is("GitVcsDriver.commit.indexChanges", &staged)?
            && !self.has_changes_to_commit(files)?
        {
            return Ok(None);
        }
        let mut before = self.index_before()?;
        let done = self.stage_and_commit(message, files, branch, &staged, heard, &mut before);
        let committed = match done {
            Ok(Some(committed)) => committed,
            failed => {
                self.restore(&before);
                return failed.map(|_| None);
            }
        };
        drop(before);
        self.after_commit(files, &committed).map(Some)
    }

    fn stage_and_commit(
        &self,
        message: &Message<'_>,
        files: &[String],
        branch: Option<&str>,
        staged: &[&str],
        heard: &mut dyn FnMut(Heard<'_>) -> bool,
        before: &mut Before,
    ) -> Result<Option<Output>, GitError> {
        self.stage(files, &Input::default)?;
        before.staged = self.all_entries();
        let picked = !files.is_empty();
        let is_changed = if picked {
            let args = [
                "commit",
                "--dry-run",
                "--short",
                "--untracked-files=no",
                "--only",
                FROM_STDIN[0],
                FROM_STDIN[1],
            ];
            let input = Input {
                stdin: Some(pathspecs(files)),
                ..Input::default()
            };
            let operation = "GitVcsDriver.commit.stagedChanges";
            match self.check_with(operation, &args, input, None) {
                Err(failure) if failure.error["exitCode"] == 1 => false,
                done => done.map(|_| true)?,
            }
        } else {
            !self.is("GitVcsDriver.commit.stagedChanges", staged)?
        };
        if !is_changed && !self.is_merging()? {
            return Ok(None);
        }
        // Git may be set to drop the lines that start with `#`.
        let Message { subject, body } = message;
        let is_stripped = format!("{subject}\n{body}")
            .lines()
            .any(|line| line.starts_with('#'))
            && self.config("commit.cleanup")?.as_deref() == Some("strip")
            && self
                .config("core.commentChar")?
                .is_none_or(|mark| mark == "#");
        self.expects(branch)?;
        let mut args = Vec::new();
        if picked {
            args.extend(["-c", "core.abbrev=no"]);
        }
        args.extend(["-c", "i18n.commitEncoding=UTF-8", "commit"]);
        if is_stripped {
            args.push("--cleanup=whitespace");
        }
        args.extend(["-m", subject]);
        let body = body.trim_end();
        if !body.is_empty() {
            args.extend(["-m", body]);
        }
        let stdin = picked.then(|| pathspecs(files));
        if picked {
            args.extend(["--only", FROM_STDIN[0], FROM_STDIN[1]]);
        }
        let operation = "GitVcsDriver.commit.commit";
        self.watched(operation, &args, stdin.as_deref(), Some(TIMEOUT), heard)
            .map(Some)
    }

    /// Finds the commit just made, and brings the index up to it.
    fn after_commit(&self, files: &[String], printed: &Output) -> Result<Committed, GitError> {
        static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?m)^\[[^\r\n]*? ([0-9a-f]{40}(?:[0-9a-f]{24})?)\](?: |$)")
                .expect("a pattern")
        });
        let told: Vec<_> = SUMMARY.captures_iter(&printed.stdout).collect();
        // A hook can commit too, and then git's own word is not enough.
        let created = match &told[..] {
            [one] if !files.is_empty() => Some(one[1].to_owned()),
            _ => None,
        };
        const OPERATION: &str = "GitVcsDriver.commit.revParseHead";
        let found = match &created {
            Some(id) => self.check(OPERATION, &["rev-list", "--parents", "-1", id, "--"]),
            None => self.check(OPERATION, &["rev-parse", "--verify", "HEAD"]),
        }?;
        let mut ids = found.stdout.split_whitespace();
        let id = ids.next().unwrap_or_default().to_owned();
        let parent = created.is_some().then(|| ids.next()).flatten();
        let index_is_behind =
            !files.is_empty() && (self.sync_index(files, &id, created.is_some(), parent)).is_err();
        Ok(Committed {
            id,
            index_is_behind,
        })
    }

    /// `--only` commits from an index of its own. A hook may have added files
    /// to that commit; those follow unless they are staged otherwise.
    fn sync_index(
        &self,
        files: &[String],
        id: &str,
        is_told: bool,
        parent: Option<&str>,
    ) -> Result<(), GitError> {
        const OPERATION: &str = "GitVcsDriver.commit.syncSelectedIndex";
        let mut all = files.to_vec();
        if is_told {
            let empty = || -> Result<String, GitError> {
                let args = ["hash-object", "-t", "tree", "--stdin"];
                let input = Input {
                    stdin: Some(String::new()),
                    ..Input::default()
                };
                let made = self.check_with(OPERATION, &args, input, None)?;
                Ok(trim(&made.stdout).to_owned())
            };
            let base = parent.map_or_else(empty, |parent| Ok(parent.to_owned()))?;
            let differing = |more: &[&str]| -> Result<Vec<String>, GitError> {
                let mut args = COMMIT_DIFF.to_vec();
                args.extend(["--name-only", "--no-renames", "-z"]);
                args.extend(more);
                Ok(names(&self.check(OPERATION, &args)?))
            };
            let is_picked = |name: &String| {
                files
                    .iter()
                    .any(|file| name == file || name.starts_with(&format!("{file}/")))
            };
            let mut extra = differing(&[&base, id, "--"])?;
            extra.retain(|name| !is_picked(name));
            if !extra.is_empty() {
                let staged = differing(&["--cached", &base, "--"])?;
                let within = |a: &str, b: &str| a.starts_with(&format!("{b}/"));
                extra.retain(|name| {
                    let clashes = |other: &String| {
                        other == name || within(other, name) || within(name, other)
                    };
                    !staged
                        .iter()
                        .any(|other| !is_picked(other) && clashes(other))
                });
                all.extend(extra);
            }
        }
        let args = ["reset", "--quiet", "HEAD", FROM_STDIN[0], FROM_STDIN[1]];
        let input = Input {
            stdin: Some(pathspecs(&all)),
            ..Input::default()
        };
        self.check_with(OPERATION, &args, input, None)?;
        Ok(())
    }
}

/// The subject and body of a message someone wrote.
pub fn written(raw: &str) -> Option<(String, String)> {
    let text = raw.replace("\r\n", "\n");
    let text = crate::contract_data::js_trim(&text);
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let subject = crate::contract_data::js_trim(first);
    if subject.is_empty() {
        return None;
    }
    // The first line of the body keeps its indentation, as code may need it.
    let mut lines = rest
        .split_inclusive('\n')
        .skip_while(|line| line.trim_matches([' ', '\t']) == "\n");
    let body: String = lines.by_ref().collect();
    Some((subject.to_owned(), body.trim_end().to_owned()))
}
