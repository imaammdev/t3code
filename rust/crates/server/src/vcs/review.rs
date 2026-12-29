//! What the diff panel shows: uncommitted work, a branch's changes and single
//! commits.
//!
//! The original can also give each file a fingerprint and keep a first, quick
//! answer to complete later. Both are optional in the protocol: without them a
//! client reads again.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::branch::{Base, TemporaryIndex};
use super::checkpoints::collapse_binary;
use super::git::{Git, GitError, HARDENED, Input, Output, error};
use super::refs::unrun;
use super::{is_binary_name, is_no_commit};
use crate::paths;

const PREVIEW: &str = "GitVcsDriver.getReviewDiffPreview";
const CONTENTS: &str = "GitVcsDriver.getReviewDiffFileContents";
const MAX_PATCH: usize = 120_000;
const MAX_FILE: usize = 1024 * 1024;
const MAX_COMMITS: usize = 100;
const MAX_COMMIT_LIST: usize = 128 * 1024;
const MAX_SUBJECT: usize = 300;

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

fn is_commit(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn short_subject(subject: &str) -> String {
    subject.chars().take(MAX_SUBJECT).collect()
}

fn commit_error(cwd: &str, detail: &str) -> GitError {
    unrun("GitVcsDriver.reviewCommit", "git cat-file", cwd, detail)
}

/// The files of `git diff --raw --numstat -z`.
fn stats(output: &str) -> Vec<Value> {
    let mut kinds: std::collections::HashMap<&str, (&str, bool)> = Default::default();
    let mut files = Vec::new();
    let mut fields = output.split('\0');
    while let Some(field) = fields.next() {
        if let Some(raw) = field.strip_prefix(':') {
            let parts: Vec<&str> = raw.split(' ').collect();
            let status = parts.last().copied().unwrap_or_default();
            if status.starts_with(['R', 'C']) {
                fields.next();
            }
            let kind = match status.as_bytes().first() {
                Some(b'A') => "new",
                Some(b'D') => "deleted",
                Some(b'R') if status == "R100" => "rename-pure",
                Some(b'R') => "rename-changed",
                _ => "change",
            };
            // A symlink or a submodule is text whatever its name ends in.
            let is_link = |mode: &&str| matches!(*mode, "120000" | "160000" | "000000");
            let links = parts.len() >= 5 && parts[..2].iter().all(is_link);
            kinds.insert(fields.next().unwrap_or_default(), (kind, links));
            continue;
        }
        let mut parts = field.splitn(3, '\t');
        let (Some(added), Some(removed), Some(name)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (previous, path) = match name {
            "" => (fields.next(), fields.next().unwrap_or_default()),
            name => (None, name),
        };
        let kind = kinds.get(path);
        let links = kind.is_some_and(|(_, links)| *links);
        let binary = added == "-" || (!links && is_binary_name(path));
        let count = |lines: &str| {
            if binary {
                0
            } else {
                lines.parse::<u64>().unwrap_or(0)
            }
        };
        let mut file = Map::new();
        file.insert("path".into(), path.into());
        file.insert("previousPath".into(), previous.into());
        if let Some((kind, _)) = kind {
            file.insert("changeType".into(), (*kind).into());
        }
        file.insert("additions".into(), count(added).into());
        file.insert("deletions".into(), count(removed).into());
        files.push(file.into());
    }
    files
}

/// The patch of each file. A type change is two entries under one header.
fn sections(patch: &str) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    let mut before = None;
    let mut rest = patch;
    while !rest.is_empty() {
        let end = rest.find("\ndiff --git ").map_or(rest.len(), |at| at + 1);
        let (section, after) = rest.split_at(end);
        let header = &section[..section.find('\n').map_or(0, |at| at + 1)];
        match sections.last_mut() {
            Some(last) if before == Some(header) => last.push_str(section),
            _ => sections.push(section.to_owned()),
        }
        before = Some(header);
        rest = after;
    }
    sections
}

/// A file name as git writes it in a patch, with its escapes undone.
fn unquoted(name: &str) -> String {
    let name = match name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
    {
        Some(inner) => inner,
        None => name,
    };
    let mut bytes = Vec::new();
    let mut rest = name.bytes().peekable();
    while let Some(byte) = rest.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let Some(escaped) = rest.next() else {
            bytes.push(byte);
            break;
        };
        bytes.push(match escaped {
            b'a' => 7,
            b'b' => 8,
            b't' => 9,
            b'n' => 10,
            b'v' => 11,
            b'f' => 12,
            b'r' => 13,
            b'0'..=b'7' => {
                let mut code = u32::from(escaped - b'0');
                for _ in 0..2 {
                    if let Some(digit) = rest.next_if(|byte| (b'0'..=b'7').contains(byte)) {
                        code = code * 8 + u32::from(digit - b'0');
                    }
                }
                code as u8
            }
            other => other,
        });
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn names_file(section: &str, file: &Value) -> bool {
    static RENAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^.*\n(?:(?:old|new) mode \d+\n)*similarity index \d+%\nrename from (.*)\nrename to (.*)\n")
            .expect("a pattern")
    });
    let path = text(file, "path");
    let rename = RENAME.captures(section);
    if rename.is_some() || !file["previousPath"].is_null() {
        return rename.is_some_and(|found| {
            unquoted(&found[1]) == text(file, "previousPath") && unquoted(&found[2]) == path
        });
    }
    let header = section.lines().next().unwrap_or_default();
    let header = header.strip_prefix("diff --git ").unwrap_or_default();
    let middle = header.len() / 2;
    header.as_bytes().get(middle) == Some(&b' ')
        && unquoted(&header[..middle]) == format!("a/{path}")
        && unquoted(&header[middle + 1..]) == format!("b/{path}")
}

fn digest(diff: &str, files: &[Value]) -> String {
    hex::encode(Sha256::digest(json!([diff, files]).to_string()))
}

#[derive(Clone, Default)]
struct Read {
    diff: String,
    cut: bool,
    /// Not listed when some files had to be left out.
    files: Option<Vec<Value>>,
}

/// One request for the diff of a folder.
struct Preview<'a> {
    git: Git<'a>,
    sent: &'a Value,
    /// The files it is limited to, which are read together.
    group: &'a [Value],
    tracked_only: bool,
    untracked: Option<&'a [String]>,
}

fn file_specs(files: &[Value]) -> Vec<String> {
    let names = files.iter().flat_map(|file| {
        let previous = file["previousPath"].as_str();
        std::iter::once(text(file, "path")).chain(previous)
    });
    names.map(|name| format!(":(top,literal){name}")).collect()
}

const SOURCE_FIELDS: [&str; 12] = [
    "id",
    "kind",
    "title",
    "commitSubject",
    "baseRef",
    "headRef",
    "mergeBase",
    "diff",
    "diffHash",
    "truncated",
    "patchesDeferred",
    "files",
];

fn answer(sent: &Value, sources: Vec<Value>) -> Value {
    let ordered = |mut source: Value| -> Value {
        let fields = SOURCE_FIELDS.iter().filter_map(|name| {
            let value = source.get_mut(name)?.take();
            Some(((*name).to_owned(), value))
        });
        fields.collect::<Map<_, _>>().into()
    };
    let sources: Vec<Value> = sources.into_iter().map(ordered).collect();
    json!({ "cwd": sent["cwd"], "generatedAt": crate::auth::now_iso(), "sources": sources })
}

impl Git<'_> {
    /// The root of the working tree a folder is in.
    fn review_root(&self) -> Result<Option<String>, GitError> {
        match self.root() {
            Err(error) if error.missing_folder => Ok(None),
            root => root,
        }
    }

    fn empty_tree(&self) -> Result<String, GitError> {
        let args = ["hash-object", "-t", "tree", "/dev/null"];
        let found = self.check("GitVcsDriver.review.emptyTree", &args)?;
        Ok(found.stdout.trim().to_owned())
    }

    /// A commit and its first parent, both of which must be here.
    fn review_commit(&self, name: &str) -> Result<(String, String), GitError> {
        let gone = "Selected commit is invalid or no longer available.";
        if !is_commit(name) {
            return Err(commit_error(self.cwd, gone));
        }
        let ask = |operation: &str, args: &[&str]| {
            let input = Input {
                env: &[("GIT_NO_LAZY_FETCH", "1")],
                ..Input::default()
            };
            self.run_with(operation, args, input)
        };
        let args = ["cat-file", "commit", name];
        let found = ask("GitVcsDriver.reviewCommit.parents", &args)?;
        if !found.ok() {
            return Err(commit_error(self.cwd, gone));
        }
        let second = found.stdout.split('\n').nth(1).unwrap_or_default();
        let parent = match second.strip_prefix("parent ") {
            Some(parent) => {
                let object = format!("{parent}^{{commit}}");
                let args = ["cat-file", "-e", &object];
                if !ask("GitVcsDriver.reviewCommit.parent", &args)?.ok() {
                    let detail = "Selected commit's parent is not available locally.";
                    return Err(commit_error(self.cwd, detail));
                }
                parent.to_owned()
            }
            None => self.empty_tree()?,
        };
        Ok((name.to_lowercase(), parent))
    }

    /// The base to show, and where the branch left it.
    fn review_base(
        &self,
        branch: Option<&str>,
        named: Option<&str>,
    ) -> Result<(Option<String>, String), GitError> {
        const OPERATION: &str = "GitVcsDriver.resolveReviewMergeBase";
        let from_head = || Ok((None, "HEAD".to_owned()));
        let base = match named {
            Some(name) => match self.named_base(name)? {
                Some(base) => Some(base),
                None => {
                    let is_branch = !name.starts_with("refs/") && self.has_branch(name)?;
                    let reference = if is_branch {
                        format!("refs/heads/{name}")
                    } else {
                        name.to_owned()
                    };
                    let shown = name.to_owned();
                    Some(Base { shown, reference })
                }
            },
            None => branch.and_then(|branch| self.base_of(branch, true).unwrap_or(None)),
        };
        let Some(base) = base else {
            return from_head();
        };
        let args = ["merge-base", "--end-of-options", &base.reference, "HEAD"];
        let found = self.run(OPERATION, &args)?;
        let commit = found.stdout.trim();
        if found.ok() && !commit.is_empty() {
            return Ok((Some(base.shown), commit.to_owned()));
        }
        if named.is_none() && !self.is(OPERATION, &["rev-parse", "--verify", "--quiet", "HEAD"])? {
            return from_head();
        }
        let detail = format!(
            "Could not find a common commit between '{}' and HEAD.",
            base.shown
        );
        let mut failure = error(OPERATION, self.cwd, &detail);
        if let Some(fields) = failure.error.as_object_mut() {
            fields.insert("command".into(), "git".into());
            fields.insert("argumentCount".into(), args.len().into());
            fields.insert("exitCode".into(), found.code.into());
        }
        Err(failure)
    }

    /// `review.getBranchCommits`.
    pub fn branch_commits(&self, sent: &Value) -> Result<Value, GitError> {
        let none = json!({ "commits": [], "truncated": false });
        let Some(root) = self.review_root()? else {
            return Ok(none);
        };
        let git = self.at(&root);
        let operation = "GitVcsDriver.getReviewBranchCommits";
        let head = git.run(operation, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
        if !head.ok() {
            if head.code == 1 && head.stderr.trim().is_empty() {
                return Ok(none);
            }
            let detail = "Could not resolve the current branch commit.";
            return Err(commit_error(&root, detail));
        }
        let branch = git.current_branch()?;
        let (_, base) = git.review_base(branch.as_deref(), sent["baseRef"].as_str())?;
        let count = format!("--max-count={}", MAX_COMMITS + 1);
        let range = format!("{base}..HEAD");
        let args = [
            "log",
            "-z",
            "--no-notes",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--format=%H%x00%s%x00%cI",
            &count,
            &range,
        ];
        let input = Input {
            keep: Some(MAX_COMMIT_LIST),
            ..Input::default()
        };
        let found = git.check_with(operation, &args, input, None)?;
        let unreadable = || commit_error(&root, "Could not read branch commit metadata.");
        if !found.truncated && !found.stdout.is_empty() && !found.stdout.ends_with('\0') {
            return Err(unreadable());
        }
        let mut fields: Vec<&str> = found.stdout.split('\0').collect();
        fields.pop();
        let mut commits = Vec::new();
        for commit in fields.chunks_exact(3).take(MAX_COMMITS + 1) {
            if !is_commit(commit[0]) || commit[2].is_empty() {
                return Err(unreadable());
            }
            commits.push(json!({
                "sha": commit[0],
                "subject": short_subject(commit[1]),
                "committedAt": commit[2],
            }));
        }
        if found.truncated && commits.is_empty() {
            let detail = "Branch commit metadata exceeds the response limit.";
            return Err(commit_error(&root, detail));
        }
        let more = found.truncated || commits.len() > MAX_COMMITS;
        commits.truncate(MAX_COMMITS);
        Ok(json!({ "commits": commits, "truncated": more }))
    }

    /// `review.getDiffPreview`.
    pub fn diff_preview(&self, sent: &Value) -> Result<Value, GitError> {
        if let Some(files) = sent["files"].as_array() {
            return self.diff_group(sent, files);
        }
        let file = sent.get("file").filter(|file| file.is_object());
        let preview = Preview {
            git: self.at(self.cwd),
            sent,
            group: file.map_or(&[], std::slice::from_ref),
            tracked_only: sent["trackedOnly"] == true,
            untracked: None,
        };
        preview.read()
    }

    /// Files of one comparison, each answered as if it was asked for alone.
    fn diff_group(&self, sent: &Value, files: &[Value]) -> Result<Value, GitError> {
        let kind = text(&files[0], "sourceKind");
        if files.iter().any(|file| file["sourceKind"] != kind) {
            let detail = "Review source selectors must agree.";
            return Err(unrun(PREVIEW, "git diff", self.cwd, detail));
        }
        let root = self.review_root()?;
        let length: usize = file_specs(files).iter().map(|spec| spec.len() + 1).sum();
        let Some(root) = root.filter(|_| length <= 8_001) else {
            return Ok(answer(sent, Vec::new()));
        };
        let read = |part: &[Value], tracked_only: bool, untracked: Option<&[String]>| {
            if part.is_empty() {
                return Ok(Vec::new());
            }
            let preview = Preview {
                git: self.at(self.cwd),
                sent,
                group: part,
                tracked_only,
                untracked,
            };
            let mut found = preview.read()?;
            let sources = found["sources"].take();
            let shared = (sources.as_array().into_iter().flatten())
                .find(|source| source["kind"] == kind)
                .cloned()
                .unwrap_or_default();
            let sections = sections(text(&shared, "diff"));
            let one = |file: &Value| -> Option<Value> {
                let stat = shared["files"].as_array()?.iter().find(|stat| {
                    stat["path"] == file["path"] && stat["previousPath"] == file["previousPath"]
                })?;
                // It lost its index entry since, and is not tracked any more.
                if file["changeType"] == "change" && stat["changeType"] == "deleted" {
                    return None;
                }
                let diff = sections.iter().find(|section| names_file(section, stat))?;
                let files = vec![stat.clone()];
                let mut source = shared.clone();
                source["diffHash"] = digest(diff, &files).into();
                source["diff"] = diff.as_str().into();
                source["files"] = files.into();
                Some(source)
            };
            Ok(part.iter().filter_map(one).collect::<Vec<_>>())
        };
        if kind == "commit" {
            return Ok(answer(sent, read(files, false, None)?));
        }
        let (renamed, others): (Vec<Value>, Vec<Value>) =
            (files.iter().cloned()).partition(|file| !file["previousPath"].is_null());
        let maybe: Vec<Value> = (others.iter())
            .filter(|file| file["changeType"] != "change")
            .cloned()
            .collect();
        let listed = match maybe.is_empty() {
            true => Vec::new(),
            false => self.at(&root).list_untracked(&file_specs(&maybe), true)?,
        };
        let is_listed = |file: &Value| {
            let path = text(file, "path");
            (listed.iter()).any(|name| name.strip_suffix('/').unwrap_or(name) == path)
        };
        let (new, tracked): (Vec<Value>, Vec<Value>) = others.into_iter().partition(is_listed);
        let mut sources = read(&tracked, true, None)?;
        sources.extend(read(&new, false, Some(&listed))?);
        sources.extend(read(&renamed, false, None)?);
        Ok(answer(sent, sources))
    }

    /// Untracked files among those named. `HEAD` leaves out the ones whose
    /// deletion is staged.
    fn list_untracked(&self, specs: &[String], from_head: bool) -> Result<Vec<String>, GitError> {
        const OPERATION: &str = "GitVcsDriver.review.listUntracked";
        let list = |head: bool| {
            let mut args = vec!["ls-files", "--others", "--exclude-standard"];
            if head {
                args.push("--with-tree=HEAD");
            }
            args.extend(["-z", "--"]);
            args.extend(specs.iter().map(String::as_str));
            match head {
                true => self.run(OPERATION, &args),
                false => self.check(OPERATION, &args),
            }
        };
        let mut found = list(from_head)?;
        if from_head && !found.ok() {
            found = list(false)?;
        }
        let names = found.stdout.split('\0').filter(|name| !name.is_empty());
        Ok(names.map(str::to_owned).collect())
    }

    /// `review.getDiffFileContents`: a file before and after a change.
    pub fn diff_contents(
        &self,
        sent: &Value,
        is_private: impl Fn(&str) -> bool,
    ) -> Result<Value, GitError> {
        let fail = |detail: &str| unrun(CONTENTS, "git", self.cwd, detail);
        let kind = text(sent, "sourceKind");
        let base = sent["baseRef"].as_str();
        let is_new = sent["changeType"] == "new";
        let is_deleted = sent["changeType"] == "deleted";
        let at = |revision: &str, name: &str| -> Result<String, GitError> {
            let object = format!("{revision}:{}", text(sent, name));
            let args = ["show", "--end-of-options", &object];
            let found = self.check(&format!("{CONTENTS}.revision"), &args)?;
            if found.stdout.len() > MAX_FILE {
                let detail = "Git output exceeded its limit.";
                return Err(error(&format!("{CONTENTS}.revision"), self.cwd, detail));
            }
            if found.stdout.contains('\0') {
                let name = text(sent, name);
                return Err(fail(&format!("Cannot expand binary file '{name}'.")));
            }
            Ok(found.stdout)
        };
        if kind == "commit" {
            let Some(head) = sent["headRef"].as_str() else {
                return Err(fail("Selected commit is no longer available."));
            };
            let (commit, parent) = self.review_commit(head)?;
            if base != Some(parent.as_str()) {
                return Err(fail("Selected commit changed. Refresh the comparison."));
            }
            let old = if is_new {
                String::new()
            } else {
                at(&parent, "oldPath")?
            };
            let new = if is_deleted {
                String::new()
            } else {
                at(&commit, "newPath")?
            };
            return Ok(json!({ "oldContents": old, "newContents": new }));
        }
        let mut root = String::new();
        if !is_deleted {
            let args = ["rev-parse", "--show-toplevel"];
            root = self
                .check(&format!("{CONTENTS}.repositoryRoot"), &args)?
                .stdout;
        }
        let old = if is_new {
            String::new()
        } else if kind == "working-tree" {
            at(base.unwrap_or("HEAD"), "oldPath")?
        } else {
            at(&self.review_base(None, base)?.1, "oldPath")?
        };
        let new = if is_deleted {
            String::new()
        } else {
            let root = root.strip_suffix('\n').unwrap_or(&root);
            self.working_file(root, text(sent, "newPath"), is_private)?
        };
        Ok(json!({ "oldContents": old, "newContents": new }))
    }

    /// A file on disk, which must be inside the repository once links are
    /// followed.
    fn working_file(
        &self,
        root: &str,
        name: &str,
        is_private: impl Fn(&str) -> bool,
    ) -> Result<String, GitError> {
        let fail = |stage: &str, detail: String, cause: Option<Value>| {
            let operation = format!("{CONTENTS}.workingTree.{stage}");
            let mut failure = unrun(&operation, stage, self.cwd, &detail);
            if let Some(cause) = cause {
                failure.error["cause"] = cause;
            }
            failure
        };
        let outside = || format!("Diff file '{name}' resolves outside the review workspace.");
        let wanted = paths::resolve(root, name);
        if !paths::is_within(&wanted, root) {
            return Err(fail("path.resolve", outside(), None));
        }
        let system = |method: &str, call: &str, path: &str, cause: &std::io::Error| {
            let kind = match cause.kind() {
                std::io::ErrorKind::NotFound => "NotFound",
                std::io::ErrorKind::PermissionDenied => "PermissionDenied",
                _ => "Unknown",
            };
            json!({
                "name": "PlatformError",
                "message": format!("{kind}: FileSystem.{method} ({path})"),
                "cause": {
                    "name": "Error",
                    "message": paths::node_error(cause, call, Some(path)),
                },
            })
        };
        let unresolved = |path: &str, cause: std::io::Error| {
            let detail = format!("Could not resolve diff file '{name}'.");
            fail(
                "fs.realPath",
                detail,
                Some(system("realPath", "lstat", path, &cause)),
            )
        };
        let real_root = paths::real(root).map_err(|cause| unresolved(root, cause))?;
        let real = paths::real(&wanted).map_err(|cause| unresolved(&wanted, cause))?;
        if !paths::is_within(&real, &real_root) {
            return Err(fail("fs.realPath", outside(), None));
        }
        if is_private(&real) {
            let detail = format!("Diff file '{name}' is not available.");
            return Err(fail("fs.realPath", detail, None));
        }
        let found = std::fs::metadata(&real).map_err(|cause| {
            let detail = format!("Could not inspect diff file '{name}'.");
            fail(
                "fs.stat",
                detail,
                Some(system("stat", "stat", &real, &cause)),
            )
        })?;
        if !found.is_file() {
            return Err(fail(
                "fs.stat",
                format!("Diff path '{name}' is not a file."),
                None,
            ));
        }
        if found.len() > MAX_FILE as u64 {
            let detail = format!("Diff file '{name}' exceeds the 1 MB expansion limit.");
            return Err(fail("fs.stat", detail, None));
        }
        let bytes = std::fs::read(&real).map_err(|cause| {
            let detail = format!("Could not read diff file '{name}'.");
            fail(
                "fs.readFile",
                detail,
                Some(system("readFile", "open", &real, &cause)),
            )
        })?;
        if bytes.contains(&0) {
            let detail = format!("Cannot expand binary file '{name}'.");
            return Err(fail("fs.readFile", detail, None));
        }
        let contents = super::git::text(&bytes, false);
        self.at(root).without_ident(name, contents)
    }

    /// Undoes the `$Id$` keyword that git fills in on checkout, where git's
    /// attributes ask for it.
    fn without_ident(&self, name: &str, contents: String) -> Result<String, GitError> {
        static KEYWORD: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\$Id:[^$\n]*\$").expect("a pattern"));
        let collapsed = KEYWORD
            .replace_all(&contents, regex::NoExpand("$Id$"))
            .into_owned();
        if collapsed == contents {
            return Ok(contents);
        }
        let operation = format!("{CONTENTS}.workingTree.ident");
        let args = ["check-attr", "-z", "ident", "filter", "--", name];
        let found = self.check(&operation, &args)?;
        let fields: Vec<&str> = found.stdout.split('\0').collect();
        let field = |at: usize| fields.get(at).copied();
        if field(2) != Some("set") || field(5) != Some("unspecified") {
            return Ok(contents);
        }
        let args = [
            "config",
            "--name-only",
            "--get-regexp",
            "^filter\\.unspecified\\.",
        ];
        let filters = self.run(&operation, &args)?;
        if filters.code != 1 || !filters.stdout.is_empty() {
            return Ok(contents);
        }
        let named = format!("--path={name}");
        let hash = |content: &str| {
            let input = Input {
                stdin: Some(content.to_owned()),
                ..Input::default()
            };
            let args = ["hash-object", "--stdin", &named];
            Ok(self.check_with(&operation, &args, input, None)?.stdout)
        };
        let is_converted = hash("$Id: probe $")? == hash("$Id$")?;
        Ok(if is_converted { collapsed } else { contents })
    }
}

/// The index a diff is read with, so that untracked files show in it.
enum Index {
    Own,
    Copy(TemporaryIndex),
    /// Some untracked files do not fit, or they cannot be told.
    Partial(Option<TemporaryIndex>),
}

impl Preview<'_> {
    fn read(&self) -> Result<Value, GitError> {
        let sent = self.sent;
        let file = self.group.first();
        let asked = file.map(|file| text(file, "sourceKind"));
        if let (Some(kind), Some(asked)) = (sent["sourceKind"].as_str(), asked)
            && kind != asked
        {
            let detail = "Review source selectors must agree.";
            return Err(unrun(PREVIEW, "git diff", self.git.cwd, detail));
        }
        let Some(root) = self.git.review_root()? else {
            return Ok(answer(sent, Vec::new()));
        };
        let git = self.git.at(&root);
        if !sent["commitSha"].is_null() || asked == Some("commit") {
            return self.commit(&git, asked);
        }
        let kind = asked.or(sent["sourceKind"].as_str());
        let base = sent["baseRef"].as_str();
        let known = sent["mergeBase"]
            .as_str()
            .filter(|_| asked == Some("branch-range"));
        let mut branch = None;
        let (shown, from) = match (kind, known) {
            (Some("working-tree"), _) => (base.map(str::to_owned), None),
            (_, Some(known)) => (base.map(str::to_owned), Some(known.to_owned())),
            _ => {
                branch = git.current_branch()?;
                let (shown, from) = git.review_base(branch.as_deref(), base)?;
                (shown, Some(from))
            }
        };
        let dirty_from = (kind != Some("branch-range")).then_some("HEAD");
        let args = self.diff_args(&git, false);
        let index = match self.tracked_only || self.is_indexed(&git, &args, dirty_from, &from)? {
            true => Index::Own,
            false => self.index(&git)?,
        };
        let (copy, partial) = match &index {
            Index::Own => (None, false),
            Index::Copy(copy) => (Some(copy), false),
            Index::Partial(copy) => (copy.as_ref(), true),
        };
        let only_names = sent["metadataOnly"] == true && file.is_none();
        let read = |from: Option<&str>| match from {
            None => Ok(Read {
                files: Some(Vec::new()),
                ..Read::default()
            }),
            Some(from) => self.compare(&git, &args, from, copy, partial, only_names),
        };
        let dirty = read(dirty_from)?;
        let since_base = match from.as_deref() == dirty_from {
            true => dirty.clone(),
            false => read(from.as_deref())?,
        };
        let source = |fields: Value, read: Read| {
            let mut source = fields;
            source["diff"] = read.diff.as_str().into();
            let files = read.files.clone();
            if let Some(files) = &files {
                source["files"] = files.clone().into();
            }
            source["diffHash"] = digest(&read.diff, files.as_deref().unwrap_or(&[])).into();
            source["truncated"] = read.cut.into();
            if only_names && files.is_some() {
                source["patchesDeferred"] = true.into();
            }
            source
        };
        let title = match &shown {
            Some(base) => format!("Changes vs {base}"),
            None => "Changes".into(),
        };
        let mut range = json!({
            "id": "branch-range",
            "kind": "branch-range",
            "title": title,
            "baseRef": shown,
            "headRef": branch.as_deref().unwrap_or("HEAD"),
        });
        if let Some(from) = &from {
            range["mergeBase"] = from.as_str().into();
        }
        let mut sources = vec![
            source(
                json!({
                    "id": "working-tree",
                    "kind": "working-tree",
                    "title": "Uncommitted",
                    "baseRef": "HEAD",
                    "headRef": null,
                }),
                dirty,
            ),
            source(range, since_base),
        ];
        if let Some(kind) = sent["sourceKind"].as_str() {
            sources.retain(|source| source["kind"] == kind);
        }
        let mut answer = answer(sent, sources);
        if self.tracked_only {
            answer["incomplete"] = true.into();
        }
        Ok(answer)
    }

    fn diff_args(&self, git: &Git<'_>, commit: bool) -> Vec<&'static str> {
        let mut args = Vec::new();
        if !commit && std::path::Path::new(git.cwd).join(".gitmodules").exists() {
            // `all` would hide that a submodule moved to another commit.
            let operation = "GitVcsDriver.getReviewDiffPreview.ignoreSubmodules";
            let setting = git.run(operation, &["config", "--get", "diff.ignoreSubmodules"]);
            if setting.is_ok_and(|setting| setting.stdout.trim() == "all") {
                args.extend(["-c", "diff.ignoreSubmodules=dirty"]);
            }
        }
        args.extend(HARDENED);
        args.extend([
            "-c",
            "diff.suppressBlankEmpty=false",
            "diff",
            "--find-renames",
        ]);
        args.extend([
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
        ]);
        args.extend(["--src-prefix=a/", "--dst-prefix=b/"]);
        if commit {
            args.push("--ignore-submodules=none");
        }
        if self.sent["ignoreWhitespace"] == true {
            args.push("--ignore-all-space");
        }
        args
    }

    fn run(
        &self,
        git: &Git<'_>,
        name: &str,
        args: &[&str],
        revisions: &[&str],
        index: Option<&TemporaryIndex>,
        keep: Option<usize>,
    ) -> Result<Output, GitError> {
        let specs = file_specs(self.group);
        let mut all = args.to_vec();
        all.extend(revisions);
        all.push("--");
        all.extend(specs.iter().map(String::as_str));
        let index = index.map(TemporaryIndex::file);
        let input = Input {
            index: index.as_deref(),
            keep,
            ..Input::default()
        };
        git.run_with(&format!("{PREVIEW}.{name}"), &all, input)
    }

    /// The changed files, and what they were compared with: nothing at all
    /// before the first commit.
    fn stats(
        &self,
        git: &Git<'_>,
        args: &[&str],
        from: &str,
        index: Option<&TemporaryIndex>,
    ) -> Result<(String, Vec<Value>), GitError> {
        let mut args = args.to_vec();
        args.extend(["--raw", "--no-abbrev", "--numstat", "-z"]);
        let found = self.run(git, "stat", &args, &[from], index, None)?;
        if found.ok() {
            return Ok((from.to_owned(), stats(&found.stdout)));
        }
        if from == "HEAD" && is_no_commit(&found.stderr) {
            let empty = git.empty_tree()?;
            let found = self.run(git, "unbornStat", &args, &[&empty], index, None)?;
            if found.ok() {
                return Ok((empty, stats(&found.stdout)));
            }
        }
        let detail = "Could not read complete diff statistics.";
        let operation = format!("{PREVIEW}.stat");
        let mut failure = unrun(&operation, "git diff --numstat", git.cwd, detail);
        failure.error["exitCode"] = found.code.into();
        Err(failure)
    }

    /// The end of a patch that hit its limit. A group leaves the cut file out.
    fn finished(&self, found: Output) -> (String, bool) {
        let raw = found.stdout;
        let cut_line = raw[raw.rfind('\n').map_or(0, |at| at + 1)..].to_owned();
        let patch = collapse_binary(&raw);
        if !found.truncated || self.group.len() < 2 {
            return (patch, found.truncated);
        }
        let mut sections = sections(&patch);
        if sections.len() < 2 && !"diff --git ".starts_with(&cut_line) {
            return (patch, true);
        }
        let whole = if cut_line.starts_with("diff --git ") {
            2
        } else {
            1
        };
        sections.truncate(sections.len().saturating_sub(whole));
        (sections.concat(), false)
    }

    fn patch(
        &self,
        git: &Git<'_>,
        args: &[&str],
        revisions: &[&str],
        index: Option<&TemporaryIndex>,
    ) -> Result<Output, GitError> {
        let mut args = args.to_vec();
        args.push("--patch");
        if !self.group.is_empty() && self.sent["includeFileFingerprints"] == true {
            args.push("--full-index");
        }
        let limit = if self.group.is_empty() {
            MAX_PATCH
        } else {
            MAX_FILE
        };
        self.run(git, "patch", &args, revisions, index, Some(limit))
    }

    fn compare(
        &self,
        git: &Git<'_>,
        args: &[&str],
        from: &str,
        index: Option<&TemporaryIndex>,
        partial: bool,
        only_names: bool,
    ) -> Result<Read, GitError> {
        let (mut from, mut files) = (from.to_owned(), None);
        if !partial {
            let (compared, found) = self.stats(git, args, &from, index)?;
            if only_names || found.is_empty() {
                return Ok(Read {
                    files: Some(found),
                    ..Read::default()
                });
            }
            (from, files) = (compared, Some(found));
        }
        let mut found = self.patch(git, args, &[&from], index)?;
        if !found.ok() && from == "HEAD" && is_no_commit(&found.stderr) {
            found = self.patch(git, args, &[&git.empty_tree()?], index)?;
        }
        if !found.ok() {
            let operation = format!("{PREVIEW}.patch");
            let detail = "Could not read the diff.";
            let mut failure = unrun(&operation, "git diff --patch", git.cwd, detail);
            failure.error["exitCode"] = found.code.into();
            return Err(failure);
        }
        let (diff, cut) = self.finished(found);
        Ok(Read {
            diff,
            cut: cut || partial,
            files,
        })
    }

    /// Whether git already tracks every file asked for, so its own index will
    /// do.
    fn is_indexed(
        &self,
        git: &Git<'_>,
        args: &[&str],
        dirty: Option<&str>,
        from: &Option<String>,
    ) -> Result<bool, GitError> {
        let known = |file: &Value| file["changeType"].is_string() && file["changeType"] != "new";
        let Some(from) = dirty.or(from.as_deref()) else {
            return Ok(false);
        };
        if self.group.is_empty() || self.untracked.is_some() || !self.group.iter().all(known) {
            return Ok(false);
        }
        let (_, files) = self.stats(git, args, from, None)?;
        Ok(self.group.iter().all(|file| {
            files.iter().any(|stat| {
                let kind = &stat["changeType"];
                stat["path"] == file["path"] && kind.is_string() && kind != "deleted"
            })
        }))
    }

    fn index(&self, git: &Git<'_>) -> Result<Index, GitError> {
        let specs = file_specs(self.group);
        let only = match self.group {
            [file] => Some(text(file, "path")),
            _ => None,
        };
        // Alone, untracked files need no other entry of the real index.
        let alone = self.untracked.is_some() || (only.is_some() && specs.len() == 1);
        let listed = match self.untracked {
            Some(listed) => Ok(listed.to_vec()),
            None => git.list_untracked(&specs, alone),
        };
        let Ok(mut files) = listed else {
            return Ok(Index::Partial(None));
        };
        if let Some(only) = only {
            files.retain(|file| file.strip_suffix('/').unwrap_or(file) == only);
        }
        if files.is_empty() {
            return Ok(Index::Own);
        }
        git.index_with(files, alone).map(|index| match index {
            None => Index::Partial(None),
            Some((Some(copy), false)) => Index::Copy(copy),
            Some((None, false)) => Index::Own,
            Some((copy, true)) => Index::Partial(copy),
        })
    }

    fn commit(&self, git: &Git<'_>, asked: Option<&str>) -> Result<Value, GitError> {
        let sent = self.sent;
        let named = sent["commitSha"].as_str().filter(|name| !name.is_empty());
        let named = named.filter(|_| matches!(asked, None | Some("commit")));
        let Some(named) = named else {
            return Err(commit_error(git.cwd, "Selected commit request is invalid."));
        };
        let (commit, parent) = git.review_commit(named)?;
        let args = self.diff_args(git, true);
        let revisions = [parent.as_str(), commit.as_str()];
        let mut stat_args = args.clone();
        stat_args.extend(["--raw", "--no-abbrev", "--numstat", "-z"]);
        let refuse = |name: &str, found: Output| {
            let operation = format!("{PREVIEW}.{name}");
            Err(super::git::failed(&operation, git.cwd, &args, &found, None))
        };
        let found = self.run(git, "commitStat", &stat_args, &revisions, None, None)?;
        if !found.ok() {
            return refuse("commitStat", found);
        }
        let files = stats(&found.stdout);
        let only_names = sent["metadataOnly"] == true && self.group.is_empty();
        let (diff, cut) = if only_names {
            (String::new(), false)
        } else {
            let found = self.patch(git, &args, &revisions, None)?;
            if !found.ok() {
                return refuse("commitPatch", found);
            }
            self.finished(found)
        };
        let show = [
            "show",
            "-s",
            "--no-notes",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--format=%s",
            &commit,
        ];
        let subject = git.check("GitVcsDriver.readReviewCommitMessage", &show)?;
        let subject = short_subject(subject.stdout.split('\n').next().unwrap_or_default());
        let mut source = json!({
            "id": commit,
            "kind": "commit",
            "title": format!("Commit {}", &commit[..7]),
        });
        if !subject.trim().is_empty() {
            source["commitSubject"] = subject.trim().into();
        }
        source["baseRef"] = parent.as_str().into();
        source["headRef"] = commit.as_str().into();
        source["diffHash"] = digest(&diff, &files).into();
        source["diff"] = diff.into();
        source["files"] = files.into();
        source["truncated"] = cut.into();
        if only_names {
            source["patchesDeferred"] = true.into();
        }
        Ok(answer(sent, vec![source]))
    }
}
