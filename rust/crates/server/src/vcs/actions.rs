//! `git.runStackedAction`: commits, pushes, or both, on a new branch if asked.
//!
//! A message has to be given: writing one takes a model, and opening a pull
//! request takes the remote's host. Neither is here.

use std::collections::HashSet;
use std::sync::LazyLock;

use icu_normalizer::DecomposingNormalizerBorrowed;
use regex::Regex;
use serde_json::{Map, Value, json};
use wire_rpc::Failure;

use super::commit::{Message, written};
use super::git::{Git, GitError, Input};
use super::refs::UNLIMITED;
use super::watched::Heard;
use crate::contract_data::js_trim;

const MAX_PROGRESS: usize = 500;
const MAX_DESCRIPTION: usize = 72;

static GIT: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::GIT_JSON).expect("git.json parses"));

fn manager_error(operation: &str, cwd: &str, detail: &str) -> GitError {
    GitError {
        error: json!({
            "_tag": "GitManagerError",
            "operation": operation,
            "cwd": cwd,
            "detail": detail,
        }),
        missing_folder: false,
    }
}

/// An error as the original's `message` reads.
pub fn message_of(error: &Value) -> String {
    let field = |name: &str| error[name].as_str().unwrap_or_default();
    if error["_tag"] == "GitManagerError" {
        return format!(
            "Git manager failed in {}: {}",
            field("operation"),
            field("detail")
        );
    }
    let reason = match error["reason"].as_str() {
        Some(reason) => format!(" ({reason})"),
        None => String::new(),
    };
    format!(
        "Git command failed in {} ({}): {}{reason}",
        field("operation"),
        field("cwd"),
        field("detail")
    )
}

/// The first units of a text, as JavaScript counts them, without half a letter.
fn cut(text: &str, limit: usize) -> &str {
    let mut units = 0;
    let end = text.char_indices().find(|(_, letter)| {
        units += letter.len_utf16();
        units > limit
    });
    end.map_or(text, |(at, _)| &text[..at])
}

fn progress_text(line: &str) -> Option<String> {
    static CODES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            "[\u{1b}\u{9b}][\\[\\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\\d/\\#&.:=?%@~_]+)*",
            "|[a-zA-Z\\d]+(?:;[-a-zA-Z\\d/\\#&.:=?%@~_]*)*)?(?:\u{7}|\u{1b}\\\\|\u{9c}))",
            "|(?:(?:\\d{1,4}(?:;\\d{0,4})*)?[\\dA-PR-TZcf-ntqry=><~]))",
        ))
        .expect("a pattern")
    });
    let plain = CODES.replace_all(line, "");
    let plain = js_trim(&plain);
    let short = cut(plain, MAX_PROGRESS);
    let short = if short.len() < plain.len() {
        short.trim_end()
    } else {
        short
    };
    (!short.is_empty()).then(|| short.to_owned())
}

/// Accented Latin letters as plain ones.
pub fn fold(text: &str) -> String {
    let folded: String = (text.chars())
        .map(|letter| {
            let plain = GIT["latinFolds"][letter.encode_utf8(&mut [0; 4]) as &str].as_str();
            plain.map_or_else(|| letter.to_string(), str::to_owned)
        })
        .collect();
    let whole = DecomposingNormalizerBorrowed::new_nfkd().normalize(&folded);
    whole
        .chars()
        .filter(|letter| !('\u{300}'..='\u{36f}').contains(letter))
        .collect()
}

/// A text as part of a branch name.
fn fragment(text: &str) -> String {
    static OTHERS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^a-z0-9/_-]+").expect("a pattern"));
    static SLASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new("/+").expect("a pattern"));
    static DASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new("-+").expect("a pattern"));
    let text = text.replace(['\u{2018}', '\u{2019}'], "");
    let text = js_trim(&fold(&text))
        .to_lowercase()
        .replace(['\'', '"', '`'], "");
    let text = OTHERS.replace_all(&text, "-");
    let text = SLASHES.replace_all(&text, "/");
    let text = DASHES.replace_all(&text, "-");
    let text = text.trim_matches(['/', '_', '-']);
    let name = text[..text.len().min(64)].trim_end_matches(['.', '/', '_', '-']);
    let name = if name.is_empty() { "update" } else { name };
    name.to_owned()
}

/// A branch name made from a commit's subject, not taken by any branch.
fn feature_branch(subject: &str, existing: &[String]) -> String {
    let in_folder = |name: String| match name.contains('/') {
        true => name,
        false => format!("feature/{name}"),
    };
    // Cut to length again once it has its folder.
    let base = in_folder(fragment(&fragment(subject).replace('/', "-")));
    let base = in_folder(fragment(&base));

    let taken: HashSet<String> = existing.iter().map(|name| name.to_lowercase()).collect();
    let parts: Vec<&str> = base.split('/').collect();
    let mut resolved = String::new();
    for (index, part) in parts.iter().enumerate() {
        let base = match resolved.is_empty() {
            true => (*part).to_owned(),
            false => format!("{resolved}/{part}"),
        };
        let is_leaf = index == parts.len() - 1;
        // A name with branches below it cannot be a branch itself.
        let is_folder = |name: &str| {
            let below = format!("{name}/");
            is_leaf && taken.iter().any(|taken| taken.starts_with(&below))
        };
        resolved = base.clone();
        let mut suffix = 2;
        while taken.contains(&resolved) || is_folder(&resolved) {
            resolved = format!("{base}-{suffix}");
            suffix += 1;
        }
    }
    resolved
}

/// One action, and where it tells of its progress.
pub struct Action<'a> {
    pub git: Git<'a>,
    pub sent: &'a Value,
    /// Takes an event, and answers whether anyone still listens.
    pub tell: &'a dyn Fn(Value) -> bool,
    pub is_heard: &'a dyn Fn() -> bool,
    /// Refuses to move a checkout that a thread is working in.
    pub before_checkout: &'a dyn Fn() -> Result<(), GitError>,
    phase: Option<&'static str>,
    created: Option<String>,
}

/// What a step that was not asked for answers.
fn skipped() -> Value {
    json!({ "status": "skipped_not_requested" })
}

struct Prepared {
    branch_step: Value,
    branch: Option<String>,
    commit: Value,
    index_is_behind: bool,
}

impl<'a> Action<'a> {
    pub fn new(
        git: Git<'a>,
        sent: &'a Value,
        tell: &'a dyn Fn(Value) -> bool,
        is_heard: &'a dyn Fn() -> bool,
        before_checkout: &'a dyn Fn() -> Result<(), GitError>,
    ) -> Self {
        Self {
            git,
            sent,
            tell,
            is_heard,
            before_checkout,
            phase: None,
            created: None,
        }
    }

    fn action(&self) -> &str {
        self.sent["action"].as_str().unwrap_or_default()
    }

    fn commits(&self) -> bool {
        self.action().starts_with("commit")
    }

    fn files(&self) -> Vec<String> {
        let files = self.sent["filePaths"].as_array().into_iter().flatten();
        files.filter_map(Value::as_str).map(str::to_owned).collect()
    }

    fn message(&self) -> Option<(String, String)> {
        written(self.sent["commitMessage"].as_str().unwrap_or_default())
    }

    /// What this server cannot do yet, told before anything is changed.
    pub fn refusal(&self) -> Option<Failure> {
        let refuse = |what: &str| {
            let reason = format!("{what} is not ported to the Rust server yet.");
            Some(Failure::Die(reason.into()))
        };
        if matches!(self.action(), "create_pr" | "commit_push_pr") {
            return refuse("git.runStackedAction with a pull request");
        }
        if self.commits()
            && self.message().is_none()
            && self
                .git
                .has_changes_to_commit(&self.files())
                .unwrap_or(false)
        {
            return refuse("git.runStackedAction without a commit message");
        }
        None
    }

    fn emit(&self, event: Value) -> bool {
        let mut whole = json!({
            "actionId": self.sent["actionId"],
            "cwd": self.sent["cwd"],
            "action": self.sent["action"],
        });
        if let (Some(fields), Value::Object(event)) = (whole.as_object_mut(), event) {
            fields.extend(event);
        }
        (self.tell)(whole)
    }

    fn start_phase(&mut self, phase: &'static str, label: &str) {
        self.phase = Some(phase);
        self.emit(json!({ "kind": "phase_started", "phase": phase, "label": label }));
    }

    fn fail<T>(&self, detail: &str) -> Result<T, GitError> {
        Err(manager_error("runStackedAction", self.git.cwd, detail))
    }

    /// Does the local half, then answers with the other to run: only the first
    /// needs the checkout to itself.
    pub fn run(&mut self, alone: &dyn Fn(&mut dyn FnMut())) -> Result<(), GitError> {
        let mut prepared = None;
        alone(&mut || prepared = Some(self.prepare()));
        let done = prepared
            .unwrap_or_else(|| self.fail("The checkout could not be held."))
            .and_then(|prepared| self.finish(prepared));
        done.inspect_err(|error| {
            let mut event = json!({
                "kind": "action_failed",
                "phase": self.phase,
                "message": message_of(&error.error),
            });
            if let Some(branch) = &self.created {
                event["createdBranch"] = branch.as_str().into();
            }
            self.emit(event);
        })
    }

    fn prepare(&mut self) -> Result<Prepared, GitError> {
        let branch = self.git.current_branch()?;
        let pushes = matches!(self.action(), "push" | "commit_push");
        let on_new_branch = self.sent["featureBranch"] == true;
        if on_new_branch && !self.commits() {
            return self.fail("Feature-branch checkout is only supported for commit actions.");
        }
        let asked = [
            ("branch", on_new_branch),
            ("commit", self.commits()),
            ("push", pushes),
        ];
        let phases: Vec<&str> = (asked.iter())
            .filter(|(_, asked)| *asked)
            .map(|(phase, _)| *phase)
            .collect();
        self.emit(json!({ "kind": "action_started", "phases": phases }));
        if !on_new_branch && pushes && branch.is_none() {
            return self.fail("Cannot push from detached HEAD.");
        }
        let expected = self.sent["expectedBranch"].as_str();
        if let Some(expected) = expected
            && branch.as_deref() != Some(expected)
        {
            return self.fail(&format!(
                "{expected} is no longer checked out at {}. Nothing was changed.",
                self.git.cwd
            ));
        }
        let mut prepared = Prepared {
            branch_step: skipped(),
            branch: branch.clone(),
            commit: skipped(),
            index_is_behind: false,
        };
        if on_new_branch {
            self.start_phase("branch", "Preparing feature branch...");
            let made = self.make_branch(branch.as_deref())?;
            prepared.branch_step = json!({ "status": "created", "name": made });
            prepared.branch = Some(made);
        }
        if self.commits() {
            self.phase = Some("commit");
            let new = prepared.branch.as_deref().filter(|_| on_new_branch);
            let (commit, index_is_behind) = self.commit(new, expected)?;
            prepared.commit = commit;
            prepared.index_is_behind = index_is_behind;
        }
        Ok(prepared)
    }

    /// Where a new branch starts: the branch checked out, or its commit.
    fn start_point(&self, branch: Option<&str>) -> Option<String> {
        let args = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
        let found = self.git.run("GitVcsDriver.resolveCommit", &args).ok()?;
        let commit = found.stdout.trim().to_owned();
        (found.ok() && !commit.is_empty())
            .then(|| branch.map_or(commit, |branch| format!("refs/heads/{branch}")))
    }

    fn make_branch(&mut self, branch: Option<&str>) -> Result<String, GitError> {
        const OPERATION: &str = "runFeatureBranchStep";
        let refuse = |detail: &str| Err(manager_error(OPERATION, self.git.cwd, detail));
        let start = self.start_point(branch);
        let has_changes = self.git.has_changes_to_commit(&self.files())?;
        let Some((subject, _)) = self.message().filter(|_| has_changes) else {
            return refuse(
                "Cannot create a feature branch because there are no changes to commit.",
            );
        };
        let args = [
            "branch",
            "--list",
            "--no-column",
            "--format=%(refname:lstrip=2)",
        ];
        let listed = self.git.check("GitVcsDriver.listLocalBranchNames", &args)?;
        let mut existing: Vec<String> = (listed.stdout.lines())
            .map(|line| super::git::trim(line).to_owned())
            .filter(|line| !line.is_empty())
            .collect();
        if start.is_none() {
            existing.extend(branch.map(str::to_owned));
        }
        let name = feature_branch(&subject, &existing);
        (self.before_checkout)()?;
        let now = self.git.current_branch()?;
        if now.as_deref() != branch || self.start_point(now.as_deref()) != start {
            return refuse(&format!(
                "{} is no longer checked out at {}. Nothing was changed.",
                branch.unwrap_or("The starting commit"),
                self.git.cwd
            ));
        }
        let moved = match &start {
            Some(start) => {
                self.git.create_ref(&name, Some(start))?;
                self.git.switch_ref(&name).map(|_| ())
            }
            None => {
                let input = Input {
                    timeout: Some(UNLIMITED),
                    ..Input::default()
                };
                let operation = "GitManager.runFeatureBranchStep.unbornCheckout";
                let args = ["checkout", "-b", &name, "--"];
                self.git
                    .check_with(operation, &args, input, None)
                    .map(|_| ())
            }
        };
        // A hook can fail the checkout after HEAD moved.
        if moved.is_ok() || self.git.current_branch().ok().flatten().as_ref() == Some(&name) {
            self.created = Some(name.clone());
        }
        moved.map(|()| name)
    }

    fn commit(
        &self,
        new_branch: Option<&str>,
        expected: Option<&str>,
    ) -> Result<(Value, bool), GitError> {
        let nothing = || Ok((json!({ "status": "skipped_no_changes" }), false));
        let started = |label: &str| {
            let mut event = json!({ "kind": "phase_started", "phase": "commit", "label": label });
            if let Some(branch) = new_branch {
                event["createdBranch"] = branch.into();
            }
            self.emit(event)
        };
        let Some((subject, body)) = self.message() else {
            // There is nothing to commit, or this would have been refused.
            started("Generating commit message...");
            if self.git.has_changes_to_commit(&self.files())? {
                return self.fail("Files changed while the commit was prepared. Try again.");
            }
            return nothing();
        };
        started("Committing...");
        let mut hook: Option<String> = None;
        let mut heard = |heard: Heard<'_>| match heard {
            Heard::Waiting => (self.is_heard)(),
            Heard::Line(stream, line) => progress_text(line).is_none_or(|text| {
                self.emit(json!({
                    "kind": "hook_output",
                    "hookName": hook,
                    "stream": stream,
                    "text": text,
                }))
            }),
            Heard::HookStarted(name) => {
                hook = Some(name.to_owned());
                self.emit(json!({ "kind": "hook_started", "hookName": name }))
            }
            Heard::HookFinished(name, code, took) => {
                hook.take_if(|running| running == name);
                self.emit(json!({
                    "kind": "hook_finished",
                    "hookName": name,
                    "exitCode": code,
                    "durationMs": took,
                }))
            }
        };
        let message = Message {
            subject: &subject,
            body: &body,
        };
        // On a new branch it was just checked that there are changes.
        let (is_unsure, expected) = match new_branch {
            Some(_) => (false, None),
            None => (true, expected),
        };
        let files = self.files();
        let made = self
            .git
            .commit(&message, &files, expected, is_unsure, &mut heard)?;
        let Some(made) = made else {
            return nothing();
        };
        if let Some(name) = hook {
            self.emit(json!({
                "kind": "hook_finished",
                "hookName": name,
                "exitCode": 0,
                "durationMs": null,
            }));
        }
        let step = json!({ "status": "created", "commitSha": made.id, "subject": subject });
        Ok((step, made.index_is_behind))
    }

    fn finish(&mut self, prepared: Prepared) -> Result<(), GitError> {
        let push = if matches!(self.action(), "push" | "commit_push") {
            self.start_phase("push", "Pushing...");
            let expected = self.sent["expectedBranch"].as_str();
            let expected = expected.filter(|_| self.sent["featureBranch"] != true);
            let mut heard = |heard: Heard<'_>| match heard {
                Heard::Waiting => (self.is_heard)(),
                _ => true,
            };
            let branch = prepared.branch.as_deref();
            let pushed = self.git.push(branch, expected, &mut heard)?;
            if let ("pushed", Some(branch)) = (
                pushed["status"].as_str().unwrap_or_default(),
                pushed["branch"].as_str(),
            ) {
                self.git.share_base(branch);
            }
            pushed
        } else {
            skipped()
        };
        let mut toast = self.toast(&prepared.commit, &push);
        if prepared.index_is_behind {
            toast.insert("description".into(), GIT["unsynced"].clone());
        }
        let cta = toast.shift_remove("cta").unwrap_or_default();
        toast.insert("cta".into(), cta);
        // `pushRemote` is for this server alone; the contract has no such field.
        let mut shown = push;
        if let Some(fields) = shown.as_object_mut() {
            fields.shift_remove("pushRemote");
        }
        self.emit(json!({
            "kind": "action_finished",
            "result": {
                "action": self.sent["action"],
                "branch": prepared.branch_step,
                "commit": prepared.commit,
                "push": shown,
                "pr": skipped(),
                "toast": toast,
            },
        }));
        Ok(())
    }

    /// What the client says when it is done, and offers to do next.
    fn toast(&self, commit: &Value, push: &Value) -> Map<String, Value> {
        let id = commit["commitSha"]
            .as_str()
            .map(|id| &id[..id.len().min(7)]);
        let subject = commit["subject"].as_str().map(|subject| {
            match subject.encode_utf16().count() > MAX_DESCRIPTION {
                true => format!("{}...", cut(subject, MAX_DESCRIPTION - 3).trim_end()),
                false => subject.to_owned(),
            }
        });
        let is_pushed = push["status"] == "pushed";
        let is_committed = commit["status"] == "created";
        let title = if is_pushed {
            let to = push["upstreamBranch"].as_str().or(push["branch"].as_str());
            let id = id.map(|id| format!(" {id}")).unwrap_or_default();
            let to = to.map(|to| format!(" to {to}")).unwrap_or_default();
            format!("Pushed{id}{to}")
        } else if is_committed {
            id.map_or("Committed changes".into(), |id| format!("Committed {id}"))
        } else {
            "Done".into()
        };
        let offer = |label: String, action: &str| json!({ "kind": "run_action", "label": label, "action": { "kind": action } });
        let is_default = || {
            let standing = self.git.standing(false);
            standing.ok().map(|standing| standing.is_default)
        };
        let cta = if self.action() == "commit" && is_committed {
            offer("Push".into(), "push")
        } else if is_pushed && is_default() == Some(false) {
            offer(format!("Create {}", self.git.request_label()), "create_pr")
        } else {
            json!({ "kind": "none" })
        };
        let mut toast = Map::new();
        toast.insert("title".into(), title.into());
        if let Some(subject) = subject.filter(|_| is_pushed || is_committed) {
            toast.insert("description".into(), subject.into());
        }
        toast.insert("cta".into(), cta);
        toast
    }
}

#[cfg(test)]
mod tests {
    use super::feature_branch;

    #[test]
    fn a_feature_branch_is_named_after_the_subject_and_avoids_taken_names() {
        let name = |subject: &str, taken: &[&str]| {
            let taken: Vec<String> = taken.iter().map(|name| (*name).to_owned()).collect();
            feature_branch(subject, &taken)
        };
        assert_eq!(
            name("Add the Straße, don’t ask!", &[]),
            "feature/add-the-strasse-dont-ask"
        );
        assert_eq!(
            name("fix/It", &["feature/fix-it", "feature/fix-it-2/x"]),
            "feature/fix-it-3"
        );
        let long = name(&"word ".repeat(20), &[]);
        assert_eq!(long.len(), 64);
        assert_eq!(name("...", &["feature"]), "feature-2/update");
    }
}
