//! Methods on the files, folders and git repositories of this computer.

use std::sync::Arc;

use futures::Stream;
use serde_json::{Value, json};
use wire_rpc::{Call, Failure, StreamItem, UnaryResult};

use super::{Caller, Methods, authorize, blocking, decoded, method};
use crate::auth::now_iso;
use crate::environment::Environment;
use crate::paths;
use crate::shell::ReadError;
use crate::vcs::actions::Action;
use crate::vcs::checkpoints;
use crate::vcs::git::{Git, GitError};
use crate::vcs::live::Statuses;
use crate::vcs::refs::{no_refs, unrun};
use crate::vcs::worktree::NewWorktree;
use crate::vcs::{self, Detected};
use crate::workspace::{Workspaces, files};

/// What the methods here read from.
pub struct Local {
    pub environment: Arc<Environment>,
    pub workspaces: Arc<Workspaces>,
    pub statuses: Arc<Statuses>,
}

type Handler = fn(&Arc<Local>, &Value) -> UnaryResult;

fn text<'a>(sent: &'a Value, name: &str) -> &'a str {
    sent[name].as_str().unwrap_or_default()
}

fn failed(error: GitError) -> Failure {
    Failure::Fail(in_order(error.error))
}

/// The fields of git's errors as the contract orders them.
fn in_order(mut error: Value) -> Value {
    if error["_tag"] != "GitCommandError" {
        return error;
    }
    if let Some(fields) = error.as_object_mut() {
        for name in ["reason", "detail", "cause"] {
            if let Some(value) = fields.shift_remove(name) {
                fields.insert(name.into(), value);
            }
        }
    }
    error
}

fn unread(error: ReadError) -> Failure {
    Failure::Die(format!("{error:?}").into())
}

impl Local {
    fn git<'a>(&'a self, cwd: &'a str) -> Git<'a> {
        Git {
            cwd,
            ceiling: self.environment.state_dir().parent(),
        }
    }

    /// The repository a command is for, or why there is none.
    fn repository<'a>(&'a self, operation: &str, cwd: &'a str) -> Result<Git<'a>, Failure> {
        let unresolved = "Failed to resolve the VCS driver for this Git command.";
        self.repository_or(cwd, unresolved, |detail| {
            unrun(operation, "vcs-route", cwd, detail)
        })
    }

    fn repository_or<'a>(
        &'a self,
        cwd: &'a str,
        unresolved: &str,
        error: impl Fn(&str) -> GitError,
    ) -> Result<Git<'a>, Failure> {
        let git = self.git(cwd);
        let refuse = |detail: &str, cause: Value| {
            let mut error = error(detail);
            error.error["cause"] = cause;
            failed(error)
        };
        match vcs::detect(&git) {
            Ok(Detected::Repository) => Ok(git),
            Ok(Detected::Outside(detail)) => {
                let name = "VcsRepositoryDetectionError";
                let message = format!(
                    "VCS repository detection failed in GitVcsDriver.detectRepository: {cwd} - {detail}"
                );
                Err(refuse(detail, json!({ "name": name, "message": message })))
            }
            Ok(Detected::None) => {
                let message = format!(
                    "VCS operation is unsupported for unknown in VcsDriverRegistry.resolve: No supported VCS repository was detected at {cwd}."
                );
                let cause = json!({ "name": "VcsUnsupportedOperationError", "message": message });
                Err(refuse(unresolved, cause))
            }
            Err(error) => Err(refuse(unresolved, error.error)),
        }
    }

    /// Works on a checkout while nothing else here moves it.
    fn alone<T>(&self, cwd: &str, work: impl FnOnce() -> T) -> T {
        let root = self.git(cwd).root().ok().flatten();
        let key = root.unwrap_or_else(|| cwd.to_owned());
        self.workspaces
            .locks()
            .with(&format!("checkout {key}"), work)
    }

    /// Brings watchers up to date behind the answer.
    fn refresh_later(self: &Arc<Self>, cwd: &str) {
        let (local, cwd) = (self.clone(), cwd.to_owned());
        std::thread::spawn(move || local.statuses.changed(&cwd));
    }
}

fn list_refs(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let git = local.git(text(sent, "cwd"));
    match vcs::detect(&git) {
        Ok(Detected::None) => Ok(no_refs()),
        Ok(Detected::Repository) => git.list_refs(sent).map_err(failed),
        Ok(Detected::Outside(_)) | Err(_) => {
            let detail = "Failed to detect a VCS repository for this Git command.";
            let operation = "GitWorkflowService.listRefs";
            Err(failed(unrun(operation, "vcs-route", git.cwd, detail)))
        }
    }
}

fn create_ref(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let (cwd, name) = (text(sent, "cwd"), text(sent, "refName"));
    let git = local.repository("GitWorkflowService.createRef", cwd)?;
    let create = || git.create_ref(name, sent["startPoint"].as_str());
    if sent["switchRef"] == true {
        local.alone(cwd, || {
            let operation = "GitWorkflowService.createRef";
            let idle = local.workspaces.check_idle(operation, cwd);
            idle.and_then(|()| create()).map_err(failed)?;
            local.statuses.refs_moved(cwd);
            let switched = git.switch_ref(name);
            if switched.is_err() {
                local.refresh_later(cwd);
            }
            switched.map_err(failed)
        })?;
        local.statuses.checked_out(cwd);
    } else {
        create().map_err(failed)?;
        local.statuses.refs_moved(cwd);
        local.refresh_later(cwd);
    }
    Ok(json!({ "refName": name }))
}

fn switch_ref(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let cwd = text(sent, "cwd");
    let git = local.repository("GitWorkflowService.switchRef", cwd)?;
    let name = local.alone(cwd, || {
        let operation = "GitWorkflowService.switchRef";
        local.workspaces.check_idle(operation, cwd)?;
        git.switch_ref(text(sent, "refName"))
    });
    let name = name.map_err(failed)?;
    local.statuses.refs_moved(cwd);
    local.statuses.checked_out(cwd);
    Ok(json!({ "refName": name }))
}

fn pull(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let cwd = text(sent, "cwd");
    let git = local.repository("GitWorkflowService.pullCurrentBranch", cwd)?;
    let pulled = local.alone(cwd, || git.pull()).map_err(failed)?;
    local.statuses.refs_moved(cwd);
    local.refresh_later(cwd);
    Ok(pulled)
}

fn init(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let unsupported = |operation: &str, kind: &str, detail: String| {
        Err(Failure::Fail(json!({
            "_tag": "VcsUnsupportedOperationError",
            "operation": operation,
            "kind": kind,
            "detail": detail,
        })))
    };
    match sent["kind"].as_str() {
        None | Some("git") => {}
        Some("unknown") => {
            let operation = "VcsProvisioningService.resolveRequestedKind";
            let detail = "A concrete VCS driver kind is required for repository provisioning.";
            return unsupported(operation, "unknown", detail.into());
        }
        Some(kind) => {
            let detail = format!("No {kind} VCS driver is registered.");
            return unsupported("VcsDriverRegistry.get", kind, detail);
        }
    }
    let cwd = text(sent, "cwd");
    local.git(cwd).init().map_err(failed)?;
    local.refresh_later(cwd);
    Ok(Value::Null)
}

fn create_worktree(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let cwd = text(sent, "cwd");
    if sent["ahead"] == true {
        let reason = "vcs.createWorktree with ahead is not ported to the Rust server yet.";
        return Err(Failure::Die(reason.into()));
    }
    if local.workspaces.tracks_folders(cwd).map_err(unread)? {
        let reason = "Worktrees of a project with several repositories are not ported to the Rust server yet.";
        return Err(Failure::Die(reason.into()));
    }
    let git = local.repository("GitWorkflowService.createWorktree", cwd)?;
    let submodules = local.workspaces.setting_for(cwd, "worktreeSubmodules");
    let folder = local.workspaces.worktrees();
    let made = git.create_worktree(&NewWorktree {
        from: text(sent, "refName"),
        branch: sent["newRefName"].as_str(),
        base: sent["baseRefName"].as_str(),
        path: sent["path"].as_str(),
        folder: &folder,
        submodules: submodules.as_str(),
        progress: None,
    });
    let made = made.map_err(failed)?;
    if let (Some(branch), Some(_)) = (sent["newRefName"].as_str(), sent["baseRefName"].as_str()) {
        git.share_base(branch);
    }
    local.statuses.refs_moved(cwd);
    local.refresh_later(cwd);
    Ok(made)
}

fn remove_worktree(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let (cwd, folder) = (text(sent, "cwd"), text(sent, "path"));
    let target = crate::paths::resolve(cwd, folder);
    let refuse = |detail: &str| {
        let command = "git worktree remove";
        Err(failed(unrun("TaskFolders.remove", command, cwd, detail)))
    };
    if !local
        .workspaces
        .task_folder(&target)
        .map_err(unread)?
        .is_null()
    {
        let reason = "Removing a task folder is not ported to the Rust server yet.";
        return Err(Failure::Die(reason.into()));
    }
    if let Some(project) = local.workspaces.project_inside(&target).map_err(unread)? {
        let title = project["title"].as_str().unwrap_or_default();
        return refuse(&format!(
            "The worktree is still used by the project \"{title}\"."
        ));
    }
    if !local
        .workspaces
        .thread_ids(&target)
        .map_err(unread)?
        .is_empty()
    {
        return refuse("The worktree is still used by a thread.");
    }
    let git = local.git(cwd);
    git.remove_worktree(folder, sent["force"] == true)
        .map_err(failed)?;
    local.statuses.refs_moved(cwd);
    let (local, target) = (local.clone(), target);
    std::thread::spawn(move || local.statuses.changed_locally(&target));
    Ok(Value::Null)
}

fn refresh_status(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let only_local = sent["localOnly"] == true;
    let status = local
        .statuses
        .refresh(text(sent, "cwd"), only_local)
        .map_err(failed)?;
    if sent["omitResult"] != true {
        return Ok(status);
    }
    let mut answer = json!({ "omitted": true });
    if let Some(digest) = status.get("refsDigest") {
        answer["refsDigest"] = digest.clone();
    }
    Ok(answer)
}

fn refresh_branch(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let read = local.statuses.refresh_branch(text(sent, "cwd"));
    read.map(|_| Value::Null).map_err(failed)
}

fn worktree_threads(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    match local.workspaces.thread_ids(text(sent, "worktreePath")) {
        Ok(ids) => Ok(json!({ "threadIds": ids })),
        Err(error) => Err(Failure::Fail(json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": "Failed to load the worktree's threads",
            "cause": { "name": "Error", "message": format!("{error:?}") },
        }))),
    }
}

fn task_folder(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let found = local.workspaces.task_folder(text(sent, "worktreePath"));
    Ok(json!({ "taskFolder": found.map_err(unread)? }))
}

fn turn_diff(local: &Local, sent: &Value, whole_thread: bool) -> UnaryResult {
    let recorded = |thread: &str| {
        let store = local.workspaces.shell();
        store.read(|connection| checkpoints::read(connection, thread))
    };
    let ceiling = local.environment.state_dir().parent();
    checkpoints::turn_diff(recorded, ceiling, sent, whole_thread)
}

/// The repository a review reads, which must be one the server knows.
fn reviewed<'a>(
    local: &'a Local,
    name: &str,
    subject: &str,
    cwd: &'a str,
) -> Result<Option<Git<'a>>, Failure> {
    let refuse = |operation: &str, detail: String| {
        Failure::Fail(json!({
            "_tag": "VcsRepositoryDetectionError",
            "operation": operation,
            "cwd": cwd,
            "detail": detail,
        }))
    };
    let real = |path: &str| paths::real(path).unwrap_or_else(|_| paths::resolve(path, ""));
    let folder = real(cwd);
    let own = local.environment.cwd().to_string_lossy();
    if !paths::is_within(&folder, &real(&own)) && !local.workspaces.contains(&folder) {
        let detail =
            format!("Review {subject} cwd must stay within the configured workspace root.");
        return Err(refuse(&format!("ReviewService.{name}"), detail));
    }
    let git = local.git(cwd);
    match vcs::detect(&git).map_err(failed)? {
        Detected::Repository => Ok(Some(git)),
        Detected::None => Ok(None),
        Detected::Outside(detail) => {
            Err(refuse("GitVcsDriver.detectRepository", detail.to_owned()))
        }
    }
}

fn branch_commits(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let cwd = text(sent, "cwd");
    match reviewed(local, "getBranchCommits", "commit list", cwd)? {
        None => Ok(json!({ "commits": [], "truncated": false })),
        Some(git) => git.branch_commits(sent).map_err(failed),
    }
}

fn diff_preview(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let cwd = text(sent, "cwd");
    match reviewed(local, "getDiffPreview", "diff preview", cwd)? {
        None => Ok(json!({ "cwd": cwd, "generatedAt": now_iso(), "sources": [] })),
        Some(git) => git.diff_preview(sent).map_err(failed),
    }
}

fn diff_contents(local: &Arc<Local>, sent: &Value) -> UnaryResult {
    let cwd = text(sent, "cwd");
    let git = reviewed(local, "getDiffFileContents", "diff file contents", cwd)?;
    let git = git.ok_or_else(|| {
        Failure::Fail(json!({
            "_tag": "VcsUnsupportedOperationError",
            "operation": "ReviewService.getDiffFileContents",
            "kind": "unknown",
            "detail": "Unchanged diff expansion currently requires a Git repository.",
        }))
    })?;
    let state_dir = local.environment.state_dir();
    let is_private = |path: &str| paths::is_server_internal(state_dir, path);
    git.diff_contents(sent, is_private).map_err(failed)
}

const HANDLERS: [(&str, Handler); 23] = [
    ("filesystem.browse", |_, sent| files::browse(sent)),
    ("filesystem.getMetadata", |local, sent| {
        Ok(files::metadata(local.environment.state_dir(), sent))
    }),
    ("projects.listEntries", |_, sent| files::list(sent)),
    ("projects.listIgnoredFiles", |_, sent| {
        files::ignored_files(sent)
    }),
    ("projects.writeFile", |local, sent| {
        local.workspaces.write_file(sent)
    }),
    ("workspace.listFolders", |local, sent| {
        local.workspaces.folders(sent)
    }),
    ("workspace.scanFolders", |local, sent| {
        local.workspaces.scan(sent)
    }),
    ("workspace.taskFolder", task_folder),
    ("orchestration.getWorktreeThreadIds", worktree_threads),
    ("orchestration.getTurnDiff", |local, sent| {
        turn_diff(local, sent, false)
    }),
    ("orchestration.getFullThreadDiff", |local, sent| {
        turn_diff(local, sent, true)
    }),
    ("review.getBranchCommits", branch_commits),
    ("review.getDiffPreview", diff_preview),
    ("review.getDiffFileContents", diff_contents),
    ("vcs.listRefs", list_refs),
    ("vcs.createRef", create_ref),
    ("vcs.switchRef", switch_ref),
    ("vcs.init", init),
    ("vcs.pull", pull),
    ("vcs.createWorktree", create_worktree),
    ("vcs.removeWorktree", remove_worktree),
    ("vcs.refreshStatus", refresh_status),
    ("vcs.refreshBranch", refresh_branch),
];

/// `git.runStackedAction`: a commit, a push or both, told step by step.
fn stacked_action(
    local: Arc<Local>,
    sent: Result<Value, Failure>,
) -> impl Stream<Item = StreamItem> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_blocking(move || {
        if let Err(failure) = sent.and_then(|sent| run_action(&local, &sent, &sender)) {
            let _ = sender.send(Err(failure));
        }
    });
    futures::stream::unfold(receiver, |mut receiver| async move {
        Some((receiver.recv().await?, receiver))
    })
}

fn run_action(
    local: &Arc<Local>,
    sent: &Value,
    sender: &tokio::sync::mpsc::UnboundedSender<StreamItem>,
) -> Result<(), Failure> {
    const OPERATION: &str = "GitWorkflowService.runStackedAction";
    let cwd = text(sent, "cwd");
    let unresolved = "Failed to resolve the VCS driver for this Git workflow.";
    let git = local.repository_or(cwd, unresolved, |detail| GitError {
        error: json!({
            "_tag": "GitManagerError",
            "operation": OPERATION,
            "cwd": cwd,
            "detail": detail,
        }),
        missing_folder: false,
    })?;
    let key = git.root().ok().flatten();
    let key = format!("action {}", key.as_deref().unwrap_or(cwd));
    let done = local.workspaces.locks().with(&key, || {
        let tell = |event| sender.send(Ok(event)).is_ok();
        let is_heard = || !sender.is_closed();
        let check = || local.workspaces.check_idle(OPERATION, cwd);
        let mut action = Action::new(git, sent, &tell, &is_heard, &check);
        if let Some(refusal) = action.refusal() {
            return Err(refusal);
        }
        local.statuses.fetch_for_action(cwd);
        action.run(&|work| local.alone(cwd, work)).map_err(failed)
    });
    if !matches!(done, Err(Failure::Die(_))) {
        // A step may be done although a later one failed.
        local.statuses.refs_moved(cwd);
        local.statuses.changed(cwd);
    }
    done
}

/// What was sent, once it can be read and the caller may ask for it.
fn allowed(tag: &str, caller: &Caller, call: &Call) -> Result<Value, Failure> {
    let sent = decoded(tag, &call.payload)?;
    let method = method(tag).unwrap_or_else(|| panic!("{tag} is not in the contract"));
    authorize(&caller.session, method)?;
    Ok(sent)
}

pub fn register(mut methods: Methods, local: &Arc<Local>) -> Methods {
    for (tag, handler) in HANDLERS {
        let local = local.clone();
        methods = methods.unary_by_payload(tag, move |caller, call| {
            let local = local.clone();
            blocking(move || handler(&local, &allowed(tag, &caller, &call)?))
        });
    }
    let for_actions = local.clone();
    let (statuses, branches) = (local.statuses.clone(), local.statuses.clone());
    methods
        .stream_by_payload("git.runStackedAction", move |caller, call| {
            let sent = allowed("git.runStackedAction", &caller, &call);
            stacked_action(for_actions.clone(), sent)
        })
        .stream_by_payload("subscribeVcsStatus", move |caller, call| {
            statuses.subscribe(allowed("subscribeVcsStatus", &caller, &call))
        })
        .stream_by_payload("subscribeVcsBranch", move |caller, call| {
            branches.subscribe_branch(allowed("subscribeVcsBranch", &caller, &call))
        })
}
