//! Starting a chat: its thread and first message in one command, then the
//! folder it works in, made behind the answer.

use std::collections::HashSet;
use std::sync::PoisonError;

use regex::Regex;
use uuid::Uuid;

use super::managed::words_folder;
use super::turns::{dispatch, prepare};
use super::*;
use crate::paths;
use crate::shell::ShellStore;
use crate::vcs::actions::{fold, message_of};
use crate::vcs::base::Start;
use crate::vcs::git::{Git, GitError, Watch};
use crate::vcs::live::Statuses;
use crate::vcs::worktree::{NewWorktree, Progress, Step};
use crate::vcs::{Detected, detect};
use crate::workspace::{Workspaces, folders};
use crate::worktree_setup::{Attempt, Begun, DATA, Hold};

/// The launches whose folder is being prepared, so that a repeat of one does
/// not prepare it twice.
#[derive(Default)]
pub(super) struct Launches(Mutex<HashSet<String>>);

/// Gives the place of a launch back when its preparation ends.
struct Reserved {
    commands: Arc<Commands>,
    command: String,
}

impl Reserved {
    fn of(commands: &Arc<Commands>, command: &str) -> Option<Self> {
        let launches = &commands.launches.0;
        let mut launches = launches.lock().unwrap_or_else(PoisonError::into_inner);
        launches.insert(command.to_owned()).then(|| Self {
            commands: commands.clone(),
            command: command.to_owned(),
        })
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let launches = &self.commands.launches.0;
        let mut launches = launches.lock().unwrap_or_else(PoisonError::into_inner);
        launches.remove(&self.command);
    }
}

/// What starts chats.
#[derive(Clone)]
pub struct Launcher {
    pub commands: Arc<Commands>,
    pub shell: Arc<ShellStore>,
    pub workspaces: Arc<Workspaces>,
    pub statuses: Arc<Statuses>,
}

/// Why a chat was not started, or its folder not prepared.
enum Trouble {
    /// While doing this, for this reason.
    During(&'static str, Value),
    /// An error of its own, by name.
    Plain(&'static str, String),
    Refused(Failure),
}

const CREATE: &str = "create-thread";
const UPDATE: &str = "update-thread";
const PROJECT: &str = "resolve-project";
const PROVISION: &str = "provision-worktree";
const MESSAGE: &str = "dispatch-message";
const RELEASE: &str = "release-run";

impl Trouble {
    fn of(operation: &'static str) -> impl Fn(Refusal) -> Self {
        move |refusal| match refusal {
            Refusal::Unported(reason) => Self::Refused(Failure::Die(reason.into())),
            Refusal::Failed(error) => {
                let error = json!({ "name": "Error", "message": error.to_string() });
                Self::During(operation, error)
            }
            Refusal::Told { cause, .. } => Self::During(operation, cause),
        }
    }

    fn of_git(error: GitError) -> Self {
        let message = message_of(&error.error);
        let name = error.error["_tag"].clone();
        Self::During(PROVISION, json!({ "name": name, "message": message }))
    }

    fn unported(what: &str) -> Self {
        Self::of(CREATE)(Refusal::unported(what))
    }

    /// What is said of a folder that could not be prepared.
    fn detail(&self) -> String {
        match self {
            Self::During(operation, cause) => {
                let detail = cause.as_str().or_else(|| cause["message"].as_str());
                let operation = operation.replace('-', " ");
                let detail = detail.unwrap_or_default();
                format!("Workspace preparation failed during {operation}: {detail}")
            }
            Self::Plain(_, message) => format!("Workspace preparation failed: {message}"),
            Self::Refused(failure) => format!("Workspace preparation failed: {failure:?}"),
        }
    }

    fn into_failure(self, command: &Value, project: &Value) -> Failure {
        let mut error = json!({
            "_tag": "OrchestrationV2ThreadLaunchError",
            "commandId": command,
            "projectId": project,
            "message": "Failed to launch thread",
        });
        let mut is_taken = false;
        error["cause"] = match self {
            Self::Refused(failure) => return failure,
            Self::Plain(name, message) => {
                error["message"] = message.as_str().into();
                json!({ "name": name, "message": message })
            }
            Self::During(operation, cause) => {
                is_taken = cause["name"] == "OrchestratorThreadAlreadyExistsError";
                let command = thread::text(command);
                json!({
                    "name": "ThreadLaunchError",
                    "message": format!("Thread launch {command} failed during {operation}."),
                    "cause": cause,
                })
            }
        };
        if is_taken {
            error["threadIdTaken"] = true.into();
        }
        Failure::Fail(error)
    }
}

/// A folder to prepare, for a thread and the run that waits for it.
struct Job {
    command: String,
    thread: String,
    run: Option<String>,
    project: Value,
    strategy: Value,
    /// What the worktree was made from, when it is there already.
    reused: Option<Value>,
    has_message: bool,
    checked_since: Option<String>,
}

impl Job {
    fn is_tracked(&self) -> bool {
        self.strategy["type"] == "worktree" || self.reused.is_some()
    }

    fn root(&self) -> &str {
        thread::text(&self.project["workspaceRoot"])
    }
}

/// What a preparation made, to be removed when it is given up.
#[derive(Default)]
struct Made {
    folder: Option<String>,
    branch: Option<String>,
    is_recorded: bool,
}

fn is_temporary(branch: &str) -> bool {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&DATA.temporary_branch).expect("contract data"));
    PATTERN.is_match(branch)
}

fn flattened(branch: &str) -> String {
    let id: String = (branch.split_once(['/', '-']))
        .map(|(_, id)| id.chars().take(8).collect())
        .unwrap_or_default();
    format!("{}-{id}", DATA.temporary_prefix)
}

/// A prefix for branches as git takes it.
fn branch_prefix(prefix: &str) -> String {
    static OTHERS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^a-zA-Z0-9_-]+|-+").expect("a pattern"));
    let parts = prefix.split('/').map(|part| {
        let plain = fold(part);
        // Twice, as what was replaced can stand beside a dash.
        let plain = OTHERS.replace_all(&plain, "-");
        OTHERS.replace_all(&plain, "-").trim_matches('-').to_owned()
    });
    let parts: Vec<String> = parts.filter(|part| !part.is_empty()).collect();
    parts.join("/")
}

fn git_at(folder: &str) -> Git<'_> {
    Git {
        cwd: folder,
        ceiling: None,
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

impl Commands {
    fn receipt(&self, command: &str) -> Result<Option<Object>, Refusal> {
        self.read(|connection| {
            let rows = run(connection, &SQL.receipt, &[("commandId", &command.into())])?;
            Ok(rows.into_iter().next())
        })
    }

    /// The run that a command created.
    fn run_created_by(&self, command: &str) -> Result<Option<String>, Refusal> {
        self.read(|connection| {
            let mut found = connection.prepare(
                "SELECT json_extract(payload_json, '$.id') FROM orchestration_events
                 WHERE command_id = ?1 AND event_type = 'run.created'",
            )?;
            let mut rows = found.query([command])?;
            Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
        })
    }

    fn thread_now(&self, id: &str) -> Result<Value, Refusal> {
        self.read(|connection| threads::stored(connection, id))
    }

    fn run_now(&self, id: &str) -> Result<Value, Refusal> {
        self.read(|connection| Ok(turns::run_now(connection, id)?.unwrap_or_default()))
    }

    fn is_scratch(&self, root: &str) -> bool {
        let real = |path: &str| paths::real(path).unwrap_or_else(|_| path.to_owned());
        (self.scratch.get()).is_ok_and(|scratch| real(&scratch) == real(root))
    }

    /// A folder of its own for a thread without a project.
    fn scratch_folder(&self, thread: &str, text: &str) -> Result<String, Trouble> {
        let trouble = |error: std::io::Error| {
            let error = json!({ "name": "ScratchFolderError", "message": error.to_string() });
            Trouble::During(PROVISION, error)
        };
        let unavailable = |message: String| {
            let error = json!({ "name": "ScratchUnavailableError", "message": message });
            Trouble::During(PROVISION, error)
        };
        let root = self.scratch.get().map_err(unavailable)?;
        std::fs::create_dir_all(&root).map_err(trouble)?;
        let today = to_iso(now_millis());
        let plain = thread.to_lowercase();
        let id: String = plain.chars().filter(char::is_ascii_alphanumeric).collect();
        let named = |id: &str| format!("{root}/{}", words_folder(&today[..10], text, id));
        for attempt in 0.. {
            let folder = match attempt {
                0 => named(&id[id.len().saturating_sub(8)..]),
                1 => named(&id),
                _ => format!("{}-{}", named(&id), &Uuid::new_v4().to_string()[..8]),
            };
            match std::fs::create_dir(&folder) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                made => return made.map(|()| folder).map_err(trouble),
            }
        }
        unreachable!("a new name is free")
    }
}

impl Launcher {
    fn project(&self, id: &str) -> Result<Option<Value>, Refusal> {
        let mut projects = self.workspaces.projects()?.into_iter();
        Ok(projects.find(|project| project["id"] == id))
    }

    /// Whether a worktree of a project takes a folder with several.
    fn has_several(&self, project: &Value) -> bool {
        let root = paths::resolve(thread::text(&project["workspaceRoot"]), "");
        let tracked = folders::Folder::list(&project["trackedFolders"]);
        let listed = folders::merge(folders::discover(&root), &tracked);
        let is_other =
            |folder: &folders::Folder| folder.path != root && folders::state(&folder.path) == "git";
        listed.iter().any(is_other)
            || folders::project_file(&root).is_some_and(|file| !file["worktreeLayout"].is_null())
    }

    /// The name of the script that would run in a new worktree of a project.
    fn setup_script(&self, project: &Value) -> Option<String> {
        let settings = self.commands.settings();
        let id = thread::text(&project["id"]);
        let common = settings.get("defaultProjectScripts");
        let own = &settings.get("projectSettingsOverrides")[id]["defaultProjectScripts"];
        let earlier = settings.get("projectScriptOverrides").get(id);
        let scripts = match (own, earlier) {
            (own, _) if !own.is_null() => own,
            _ if settings.get("projectSettingsFolded") == true => common,
            (_, Some(earlier)) if !earlier.is_null() => earlier,
            (_, Some(_)) => common,
            _ if (project["scripts"].as_array()).is_some_and(|scripts| !scripts.is_empty()) => {
                &project["scripts"]
            }
            _ => common,
        };
        let mut scripts = scripts.as_array().into_iter().flatten();
        let script = scripts.find(|script| script["runOnWorktreeCreate"] == true)?;
        Some(thread::text(&script["name"]).to_owned())
    }

    /// What this server cannot prepare is refused before anything is written.
    fn refuse_unported(&self, project: &Value, strategy: &Value) -> Result<(), Trouble> {
        if strategy["type"] == "worktree" && self.has_several(project) {
            return Err(Trouble::unported(
                "making worktrees of a project with several repositories",
            ));
        }
        let has_folder = strategy["type"] != "root"
            || self
                .commands
                .is_scratch(thread::text(&project["workspaceRoot"]));
        match self.setup_script(project).filter(|_| has_folder) {
            Some(name) => Err(Trouble::unported(&format!(
                "running the setup script \"{name}\" in a new worktree"
            ))),
            None => Ok(()),
        }
    }

    /// A strategy as the server carries it out. Only a client may leave out
    /// what a worktree starts from.
    fn resolved(&self, sent: &Value, project: Option<&Value>) -> Result<Value, Trouble> {
        let mut strategy = sent["workspaceStrategy"].clone();
        if strategy["type"] != "worktree" {
            return Ok(strategy);
        }
        let fields = strategy.as_object_mut();
        let plain = fields.and_then(|fields| fields.shift_remove("plainProjectBaseRef"));
        let base = text(&strategy["baseRef"]).map(str::to_owned);
        let otherwise = || text(plain.as_ref()?).map(str::to_owned);
        let based = |base: String| {
            let mut fields = serde_json::Map::new();
            for (name, value) in strategy.as_object().into_iter().flatten() {
                if name != "baseRef" {
                    fields.insert(name.clone(), value.clone());
                }
            }
            fields.insert("baseRef".into(), base.into());
            Value::Object(fields)
        };
        let has_chosen = strategy["repositories"]
            .as_array()
            .is_some_and(|all| !all.is_empty());
        if let (Some(base), true) = (&base, has_chosen) {
            return Ok(based(base.clone()));
        }
        if let Some(project) = project
            && matches!(
                detect(&git_at(thread::text(&project["workspaceRoot"]))),
                Ok(Detected::None)
            )
        {
            if !has_chosen && !self.has_several(project) {
                return Ok(json!({ "type": "root" }));
            }
            let base = base.or_else(otherwise).unwrap_or_else(|| "HEAD".into());
            return Ok(based(base));
        }
        if let Some(base) = base {
            return Ok(based(base));
        }
        let command = thread::text(&sent["commandId"]);
        let (command, kind) = match sent["reuseExistingThread"] == true {
            true => (format!("{command}:initial-message"), "message.dispatch"),
            false => (command.to_owned(), "thread.create"),
        };
        let receipt = self.commands.receipt(&command).unwrap_or(None);
        let is_known = receipt.is_some_and(|receipt| {
            receipt["status"] == "accepted"
                && receipt["commandType"] == kind
                && (sent["threadId"].is_null() || receipt["aggregateId"] == sent["threadId"])
        });
        match is_known {
            true => Ok(based(otherwise().unwrap_or_else(|| "HEAD".into()))),
            false => Err(Trouble::Plain(
                "ThreadLaunchBaseRefRequiredError",
                "Select a base branch before sending in New worktree mode.".into(),
            )),
        }
    }

    /// Whether a name leads to something a worktree can start from, here or at
    /// the remote it is to be fetched from.
    fn leads_somewhere(git: &Git<'_>, strategy: &Value, base: &str) -> Result<bool, GitError> {
        if strategy["startFromOrigin"] == true
            && let Some(at) = git.base_remote(base)?
            && git.fetch_base(&at, None)?.is_some()
        {
            return Ok(true);
        }
        Ok(git.has_ref_named(base)? || !git.has_commit("HEAD")?)
    }

    /// Refuses a worktree that git would refuse to make.
    fn check_base(&self, project: &Value, strategy: &Value) -> Result<(), Trouble> {
        let root = thread::text(&project["workspaceRoot"]);
        let title = thread::text(&project["title"]);
        let git = git_at(root);
        let base = thread::text(&strategy["baseRef"]);
        let branch = text(&strategy["branch"]);
        match detect(&git) {
            Ok(Detected::None) => {
                return Err(Trouble::Plain(
                    "ThreadLaunchNotRepositoryError",
                    format!("Project \"{title}\" ({root}) is not a Git repository."),
                ));
            }
            Ok(Detected::Outside(detail)) => {
                return Err(Trouble::unported(&format!(
                    "using a repository that git refuses ({detail})"
                )));
            }
            Ok(Detected::Repository) | Err(_) => {}
        }
        // git reads `-` as what was checked out before, and `:/` as a search.
        let commit = if base == "-" { "@{-1}" } else { base };
        let resolves = base.starts_with(':')
            || git.has_commit(commit).unwrap_or(true)
            || Self::leads_somewhere(&git, strategy, base).unwrap_or(true);
        if !resolves {
            return Err(no_base(project, base));
        }
        let Some(branch) = branch else {
            return Ok(());
        };
        let branches = git.local_branches().unwrap_or_default();
        if branches.iter().any(|known| known == branch) {
            return Err(Trouble::Plain(
                "ThreadLaunchBranchExistsError",
                format!("Branch \"{branch}\" already exists in project \"{title}\"."),
            ));
        }
        let is_inside = |inner: &str, outer: &str| {
            (inner.strip_prefix(outer)).is_some_and(|rest| rest.starts_with('/'))
        };
        let other = branches
            .iter()
            .find(|known| is_inside(known, branch) || is_inside(branch, known));
        match other.filter(|_| !is_temporary(branch)) {
            Some(other) => Err(Trouble::Plain(
                "ThreadLaunchBranchConflictError",
                format!(
                    "Branch \"{branch}\" cannot be created in project \"{title}\": branch \"{other}\" exists."
                ),
            )),
            None => Ok(()),
        }
    }

    /// `orchestration.launchThread`.
    pub fn launch(&self, sent: &Value) -> Result<Value, Failure> {
        const METHOD: &str = "orchestration.launchThread";
        check_payload(METHOD, sent)?;
        let sent = thread::read_record(&format!("command:{METHOD}"), sent)
            .map_err(|reason| Failure::Die(misfit(&reason).into()))?;
        self.start(&sent)
            .map_err(|trouble| trouble.into_failure(&sent["commandId"], &sent["projectId"]))
    }

    fn start(&self, sent: &Value) -> Result<Value, Trouble> {
        let commands = &self.commands;
        let strategy = &sent["workspaceStrategy"];
        let checked_since = (strategy["type"] == "worktree" && strategy["baseRef"].is_null())
            .then(|| to_iso(now_millis()));
        let command = thread::text(&sent["commandId"]);
        let project_id = thread::text(&sent["projectId"]);
        let project = self.project(project_id).map_err(Trouble::of(PROJECT))?;
        let mut strategy = self.resolved(sent, project.as_ref())?;
        let receipt = commands
            .receipt(command)
            .map_err(Trouble::of("read-receipt"))?;
        let is_accepted = (receipt.as_ref()).is_some_and(|receipt| receipt["status"] == "accepted");
        let project =
            project.ok_or_else(|| Trouble::During(PROJECT, "Project not found.".into()))?;
        let root = thread::text(&project["workspaceRoot"]);
        let is_scratch = commands.is_scratch(root);
        if strategy["type"] == "worktree" && !is_scratch && !is_accepted {
            if self.has_several(&project) {
                self.refuse_unported(&project, &strategy)?;
            }
            self.check_base(&project, &strategy)?;
        }
        if strategy["type"] == "worktree" && is_scratch {
            strategy = json!({ "type": "root" });
        }
        let reuses = sent["reuseExistingThread"] == true;
        if reuses && sent["threadId"].is_null() {
            return Err(Trouble::During(
                UPDATE,
                "Reusing an existing thread requires a thread id.".into(),
            ));
        }
        let model = &sent["modelSelection"];
        let first = (!sent["initialMessage"].is_null()).then_some(&sent["initialMessage"]);
        if receipt.is_none() {
            let settings = commands.settings();
            let instance = thread::text(&model["instanceId"]);
            if !settings.allows(project_id, instance) {
                return Err(Trouble::Plain(
                    "ThreadManagementProviderInstanceDisabledError",
                    disabled(instance, project_id),
                ));
            }
            if let Some(first) = first {
                dispatch::refuse_unrunnable(&settings, model).map_err(Trouble::of(CREATE))?;
                dispatch::refuse_unported(first).map_err(Trouble::of(CREATE))?;
            }
        }
        let earlier = receipt
            .as_ref()
            .filter(|receipt| is_accepted && receipt["commandType"] == "thread.create");
        let earlier = earlier.and_then(|receipt| text(&receipt["aggregateId"]));
        let given = text(&sent["threadId"]);
        let id = match given.or(earlier) {
            Some(id) => id.to_owned(),
            None => format!("thread:{}", Uuid::now_v7()),
        };
        let thread = commands.thread_now(&id);
        if given.is_none() && earlier.is_some() {
            match &thread {
                Err(_) => return Err(Trouble::During(CREATE, "Thread not found.".into())),
                Ok(thread) if thread["projectId"] != project_id => {
                    return Err(Trouble::During(PROJECT, "Project identity changed.".into()));
                }
                Ok(_) => {}
            }
        }
        if reuses && receipt.is_none() {
            let thread = thread.map_err(|refusal| match refusal {
                Refusal::Told { cause, .. } => {
                    let cause = json!({
                        "name": "OrchestratorProjectionError",
                        "message": format!("Failed to load orchestration projection for thread {id}."),
                        "cause": match cause.get("cause") {
                            Some(cause) => cause,
                            None => &cause,
                        },
                    });
                    Trouble::During(UPDATE, cause)
                }
                refusal => Trouble::of(UPDATE)(refusal),
            })?;
            let is_used = commands
                .read(|connection| Ok(threads::is_used(connection, &id)?))
                .map_err(Trouble::of(UPDATE))?;
            let is_open = thread["archivedAt"].is_null() && thread["deletedAt"].is_null();
            if thread["projectId"] != project_id || !is_open || is_used {
                let only = "Only an empty active thread in the target project can change workspace during launch.";
                return Err(Trouble::During(UPDATE, only.into()));
            }
        }
        if receipt.is_none() {
            self.refuse_unported(&project, &strategy)?;
        }
        if strategy["type"] == "root" && receipt.is_none() && is_scratch {
            let said = first.map_or(&sent["title"], |first| &first["text"]);
            let folder = commands.scratch_folder(&id, thread::text(said))?;
            strategy = json!({ "type": "existing_worktree", "worktreePath": folder });
        }
        let message = first.map(|first| {
            let mut message = json!({
                "messageId": match &first["messageId"] {
                    Value::Null => format!("message:{}", Uuid::now_v7()).into(),
                    given => given.clone(),
                },
                "text": first["text"],
                "attachments": first["attachments"],
            });
            if !first["context"].is_null() {
                message["context"] = first["context"].clone();
            }
            if sent["generateTitle"] == true {
                message["titleSeed"] = sent["title"].clone();
            }
            message
        });
        let source = sent["creationSource"].as_str().unwrap_or("web");
        let claim = match reuses {
            true => json!({
                "type": "thread.metadata.update",
                "commandId": command,
                "threadId": id,
                "expectedEmpty": true,
            }),
            false => {
                let mut claim = json!({
                    "type": "thread.create",
                    "commandId": command,
                    "threadId": id,
                    "projectId": project_id,
                    "title": sent["title"],
                    "modelSelection": model,
                    "runtimeMode": sent["runtimeMode"],
                    "interactionMode": sent["interactionMode"],
                    "branch": self.branch_of(&strategy, root),
                    "worktreePath": match strategy["type"] == "existing_worktree" {
                        true => strategy["worktreePath"].clone(),
                        false => Value::Null,
                    },
                    "creationSource": source,
                });
                if !sent["group"].is_null() {
                    claim["group"] = sent["group"].clone();
                }
                if let Some(message) = &message {
                    claim["initialMessage"] = message.clone();
                    claim["initialMessage"]["workspaceStrategy"] = strategy.clone();
                }
                claim
            }
        };
        let operation = if reuses { UPDATE } else { CREATE };
        let claimed = commands.obey(&claim).map_err(Trouble::of(operation))?;
        let committed = commands.thread_now(&id).map_err(Trouble::of(PROJECT))?;
        if committed["projectId"] != project_id {
            return Err(Trouble::During(PROJECT, "Project identity changed.".into()));
        }
        let mut run = None;
        let mut sequence = None;
        let mut was_accepted = false;
        if let Some(message) = &message {
            let mut accepted = claimed;
            let mut by = command.to_owned();
            let made = commands.run_created_by(&by).map_err(Trouble::of(MESSAGE))?;
            run = made;
            if run.is_none() {
                by = format!("{command}:initial-message");
                was_accepted = commands
                    .receipt(&by)
                    .map_err(Trouble::of("read-receipt"))?
                    .is_some();
                let mut dispatched = message.clone();
                dispatched["type"] = "message.dispatch".into();
                dispatched["commandId"] = by.as_str().into();
                dispatched["threadId"] = id.as_str().into();
                dispatched["modelSelection"] = model.clone();
                dispatched["dispatchMode"] =
                    json!({ "type": "defer_start", "workspaceStrategy": strategy });
                dispatched["creationSource"] = source.into();
                accepted = commands.obey(&dispatched).map_err(Trouble::of(MESSAGE))?;
                run = commands.run_created_by(&by).map_err(Trouble::of(MESSAGE))?;
            }
            was_accepted |= accepted.is_replayed;
            sequence = Some(accepted.sequence);
            if run.is_none() {
                let none = "Initial message was accepted without a durable run.";
                return Err(Trouble::During(MESSAGE, none.into()));
            }
        }
        let resumes_empty = run.is_none()
            && receipt.is_some()
            && strategy["type"] == "worktree"
            && committed["worktreePath"].is_null();
        if (run.is_some() || receipt.is_none() || resumes_empty)
            && let Some(reserved) = Reserved::of(commands, command)
        {
            let job = Job {
                command: match resumes_empty {
                    true => format!("{command}:resume:{}", Uuid::new_v4()),
                    false => command.to_owned(),
                },
                thread: id.clone(),
                run: run.clone(),
                project,
                strategy,
                reused: None,
                has_message: message.is_some(),
                checked_since,
            };
            self.schedule(job, reserved, receipt.is_some())?;
        }
        let projection = thread::projection(&self.shell, &json!({ "threadId": id }))
            .map_err(Trouble::Refused)?;
        let mut answer = json!({
            "threadId": id,
            "projection": projection,
            "resumed": match message.is_some() {
                true => was_accepted,
                false => receipt.is_some() || claimed.is_replayed,
            },
        });
        if let Some(sequence) = sequence {
            answer["sequence"] = sequence.into();
        }
        Ok(answer)
    }

    /// The branch a thread is told to be on before its folder is prepared.
    fn branch_of(&self, strategy: &Value, root: &str) -> Value {
        match &strategy["branch"] {
            Value::Null if strategy["type"] == "root" => {
                git_at(root).current_branch().unwrap_or(None).into()
            }
            branch => branch.clone(),
        }
    }

    /// Prepares a folder, unless its run no longer waits for one.
    fn schedule(&self, mut job: Job, reserved: Reserved, is_repeat: bool) -> Result<(), Trouble> {
        let commands = &self.commands;
        let wrong = Trouble::of(UPDATE);
        let thread = commands.thread_now(&job.thread).map_err(&wrong)?;
        match &job.run {
            None if is_repeat && !thread["worktreePath"].is_null() => return Ok(()),
            None => {}
            Some(run) => {
                let run = commands.run_now(run).map_err(&wrong)?;
                if run["status"] != "preparing" {
                    return Ok(());
                }
                if is_repeat {
                    // As the accepted launch asked for it, not as this one does.
                    job.strategy = match &run["workspacePreparation"] {
                        Value::Null => job.strategy,
                        asked => asked.clone(),
                    };
                    if job.strategy["type"] == "root" && !thread["worktreePath"].is_null() {
                        let mut bound = json!({
                            "type": "existing_worktree",
                            "worktreePath": thread["worktreePath"],
                        });
                        if !job.strategy["branch"].is_null() {
                            bound["branch"] = job.strategy["branch"].clone();
                        }
                        job.strategy = bound;
                    }
                }
            }
        }
        self.prepare_later(job, reserved);
        Ok(())
    }

    fn prepare_later(&self, job: Job, reserved: Reserved) {
        let setups = &self.commands.setups;
        // Held from here on, so that a message sent next waits for the folder.
        let hold = job.is_tracked().then(|| setups.hold(&job.thread));
        let launcher = self.clone();
        tokio::task::spawn_blocking(move || {
            launcher.prepare(&job, hold);
            drop(reserved);
        });
    }

    fn is_waited_for(&self, job: &Job) -> bool {
        job.run.as_ref().is_none_or(|run| {
            (self.commands.run_now(run)).is_ok_and(|run| run["status"] == "preparing")
        })
    }

    fn prepare(&self, job: &Job, mut hold: Option<Hold>) {
        let setups = &self.commands.setups;
        let attempt = Attempt::new(job.run.as_deref());
        if job.is_tracked() {
            if !self.is_waited_for(job) {
                return;
            }
            let (stages, base) = match &job.reused {
                Some(base) => (&["setup-script", "agent"][..], base.clone()),
                None => (
                    &["fetch", "checkout", "submodules", "setup-script", "agent"][..],
                    job.strategy["baseRef"].clone(),
                ),
            };
            let begun = Begun {
                branch: job.strategy["branch"].clone(),
                base,
                stages,
                checked_since: job.checked_since.as_deref(),
            };
            setups.begin(&job.thread, &attempt, begun);
        }
        let mut made = Made::default();
        let done = self.carry_on(job, &attempt, &mut made, &mut hold);
        if let Err(trouble) = done {
            let is_over = |run: &String| {
                (self.commands.run_now(run)).is_ok_and(|run| {
                    matches!(thread::text(&run["status"]), "interrupted" | "cancelled")
                })
            };
            let is_cancelled =
                job.is_tracked() && (attempt.is_stopped() || job.run.as_ref().is_some_and(is_over));
            let detail = trouble.detail();
            match is_cancelled {
                true => setups.finish(&job.thread, "cancelled", None),
                false => setups.finish(&job.thread, "failed", Some(&detail)),
            }
            if job.is_tracked() && (is_cancelled || !made.is_recorded) {
                self.remove(job, &made);
            }
            self.fail(job, is_cancelled, detail);
        }
        drop(hold);
        setups.over(&job.thread, &attempt);
    }

    fn fail(&self, job: &Job, is_cancelled: bool, detail: String) {
        let Some(run) = &job.run else {
            eprintln!("preparing the folder of {}: {detail}", job.thread);
            if job.is_tracked() && !is_cancelled {
                self.commands.setups.fail(&job.thread, detail);
            }
            return;
        };
        let message = match is_cancelled {
            true => "Workspace preparation failed: Worktree setup cancelled.".to_owned(),
            false => detail,
        };
        let failed = self.commands.obey(&json!({
            "type": "prepared-run.fail",
            "commandId": format!("{}:fail", job.command),
            "threadId": job.thread,
            "runId": run,
            "failure": {
                "class": "validation_error",
                "message": message,
                "code": null,
                "retryable": false,
            },
        }));
        // A run that was stopped has its end already.
        if let Err(Refusal::Failed(error)) = failed {
            eprintln!("keeping why {run} was not prepared: {error}");
        }
    }

    /// Removes the worktree a given up preparation made, unless a thread of
    /// another chat uses it.
    fn remove(&self, job: &Job, made: &Made) {
        let Some(folder) = &made.folder else {
            return;
        };
        let used = self.workspaces.thread_ids(folder).unwrap_or_default();
        if used.iter().any(|id| *id != job.thread) {
            return;
        }
        let git = git_at(job.root());
        if let Err(error) = git.remove_worktree(folder, true) {
            eprintln!("removing {folder}: {}", error.error["detail"]);
            return;
        }
        if let Some(branch) = &made.branch {
            git.delete_branch(branch);
        }
        self.statuses.refs_moved(job.root());
        let expected = match made.is_recorded {
            true => folder.as_str().into(),
            false => Value::Null,
        };
        let _ = self.commands.obey(&json!({
            "type": "thread.metadata.update",
            "commandId": format!("{}:cancel-workspace", job.command),
            "threadId": job.thread,
            "expectedWorktreePath": expected,
            "worktreePath": null,
            "branch": null,
        }));
    }

    /// The name a worktree's branch has until someone names it.
    fn temporary_branch(&self, project: &str) -> String {
        let id = Uuid::new_v4().simple().to_string();
        let id = &id[..8];
        let settings = self.commands.settings();
        match text(settings.of_project(project, "branchNamingMode")) {
            Some("custom") => id.to_owned(),
            Some("static") => {
                let prefix = text(settings.of_project(project, "branchNamePrefix"));
                match branch_prefix(prefix.unwrap_or_default()) {
                    prefix if prefix.is_empty() => id.to_owned(),
                    prefix => format!("{prefix}/{id}"),
                }
            }
            _ => format!("{}/{id}", DATA.temporary_prefix),
        }
    }

    fn carry_on(
        &self,
        job: &Job,
        attempt: &Attempt,
        made: &mut Made,
        hold: &mut Option<Hold>,
    ) -> Result<(), Trouble> {
        let (commands, setups) = (&self.commands, &self.commands.setups);
        let tell = |operation: &'static str, name: &str, kind: &str, fields: Value| {
            let mut command = json!({
                "type": kind,
                "commandId": format!("{}:{name}", job.command),
                "threadId": job.thread,
            });
            for (name, value) in fields.as_object().into_iter().flatten() {
                command[name] = value.clone();
            }
            (commands.obey(&command))
                .map(|_| ())
                .map_err(Trouble::of(operation))
        };
        let go_on = || match attempt.is_stopped() {
            true => Err(Trouble::During(
                PROVISION,
                "Worktree setup cancelled.".into(),
            )),
            false => Ok(()),
        };
        let is_new = job.strategy["type"] == "worktree";
        let is_temporary_here = is_new && job.strategy["branch"].is_null();
        let mut folder = match job.strategy["type"] == "existing_worktree" {
            true => text(&job.strategy["worktreePath"]).map(str::to_owned),
            false => None,
        };
        let mut branch = match is_temporary_here {
            true => Some(self.temporary_branch(thread::text(&job.project["id"]))),
            false => text(&self.branch_of(&job.strategy, job.root())).map(str::to_owned),
        };
        if is_new {
            if let Some(run) = &job.run {
                let fields = json!({ "runId": run, "phase": "worktree" });
                tell(UPDATE, "progress:worktree", "prepared-run.progress", fields)?;
            }
            let wanted = branch.take().unwrap_or_default();
            let (path, name) = self.make(job, attempt, made, wanted)?;
            let shown = (path.clone(), name.clone());
            setups.update(&job.thread, |setup| {
                setup["worktreePath"] = shown.0.into();
                setup["branch"] = shown.1.into();
                for stage in setup["stages"].as_array_mut().into_iter().flatten() {
                    if stage["id"] == "submodules" && stage["status"] == "pending" {
                        stage["status"] = "skipped".into();
                        stage["detail"] = "none".into();
                    }
                }
            });
            setups.status(&job.thread, "checkout", "done", None);
            (folder, branch) = (Some(path), Some(name));
        }
        go_on()?;
        if job.reused.is_none() {
            let recorded = branch.clone().or_else(|| {
                let folder = folder.as_deref()?;
                git_at(folder).current_branch().unwrap_or(None)
            });
            let fields = json!({ "branch": recorded, "worktreePath": folder });
            tell(UPDATE, "workspace", "thread.metadata.update", fields)?;
        }
        made.is_recorded = true;
        if let (true, true, Some(branch), Some(_), Some(run)) = (
            job.reused.is_none(),
            job.has_message,
            &branch,
            &folder,
            &job.run,
        ) && (is_temporary_here || is_temporary(branch))
        {
            let noted = commands.record(None, |_, at| {
                let told = prepare::branch_kept(&job.thread, run, branch, at);
                let facts = vec![told];
                Ok((
                    commit::Plan {
                        facts,
                        ..commit::Plan::default()
                    },
                    (),
                ))
            });
            if let Err(reason) = noted {
                eprintln!("noting that {branch} kept its name: {reason}");
            }
        }
        go_on()?;
        if let (Some(run), Some(_)) = (&job.run, &folder) {
            let fields = json!({ "runId": run, "phase": "setup" });
            tell(UPDATE, "progress:setup", "prepared-run.progress", fields)?;
        }
        setups.status(&job.thread, "setup-script", "running", None);
        if folder.is_some()
            && let Some(name) = self.setup_script(&job.project)
        {
            // It was added after this launch was accepted.
            let reason = format!("The Rust server cannot run the setup script \"{name}\" yet.");
            return Err(Trouble::During("run-setup-script", reason.into()));
        }
        setups.status(&job.thread, "setup-script", "skipped", None);
        setups.keep_going(attempt);
        go_on()?;
        setups.status(&job.thread, "agent", "running", None);
        if let Some(run) = &job.run {
            let fields = json!({ "runId": run });
            tell(RELEASE, "release", "prepared-run.release", fields)?;
        }
        drop(hold.take());
        setups.status(&job.thread, "agent", "done", None);
        setups.finish(&job.thread, "done", None);
        Ok(())
    }

    /// Where a worktree starts, fetched first when that was asked for.
    fn start_of(&self, job: &Job, watch: &Watch<'_>) -> Result<Start, GitError> {
        let setups = &self.commands.setups;
        let git = git_at(job.root());
        let asked = thread::text(&job.strategy["baseRef"]);
        let mut start = Start {
            from: asked.to_owned(),
            base: asked.to_owned(),
        };
        let remote = match job.strategy["startFromOrigin"] == true {
            true => git.base_remote(asked)?,
            false => None,
        };
        let status = if remote.is_some() {
            "running"
        } else {
            "skipped"
        };
        setups.status(&job.thread, "fetch", status, None);
        let mut is_fetched = false;
        if let Some(at) = &remote {
            if let Some(fetched) = git.fetch_base(at, Some(watch))? {
                (start, is_fetched) = (fetched, true);
            }
            self.statuses.refs_moved(job.root());
            setups.status(&job.thread, "fetch", "done", None);
        }
        let commit = if asked == "-" { "@{-1}" } else { asked };
        if is_fetched || asked.starts_with(':') || git.has_commit(commit)? {
            return Ok(start);
        }
        let remote = match remote {
            Some(at) => Some(at.remote),
            None => git.primary_remote().unwrap_or(None),
        };
        let fallback = git.fallback_base(remote.as_deref(), Some(watch));
        if let Some(fallback) = fallback.unwrap_or(None) {
            let base = fallback.base.clone();
            setups.update(&job.thread, |setup| setup["baseRef"] = base.into());
            start = fallback;
        }
        Ok(start)
    }

    fn make(
        &self,
        job: &Job,
        attempt: &Attempt,
        made: &mut Made,
        mut branch: String,
    ) -> Result<(String, String), Trouble> {
        let setups = &self.commands.setups;
        let root = job.root();
        let git = git_at(root);
        let watch = Watch {
            stop: &attempt.stop,
            line: &|_| {},
        };
        let start = self.start_of(job, &watch).map_err(Trouble::of_git)?;
        let is_generated = job.strategy["branch"].is_null();
        if is_generated || is_temporary(&branch) {
            // git keeps branches as files, so one in the way takes the folder.
            for (at, _) in branch.clone().match_indices('/') {
                let parent = format!("refs/heads/{}", &branch[..at]);
                if git.has_commit(&parent).map_err(Trouble::of_git)? {
                    branch = match is_generated {
                        true => branch.replace('/', "-"),
                        false => flattened(&branch),
                    };
                    break;
                }
            }
        }
        setups.status(&job.thread, "checkout", "running", None);
        let claimed = Mutex::new(None);
        let thread = job.thread.as_str();
        let told = |step: Step<'_>| match step {
            Step::Claimed(folder) => {
                *claimed.lock().unwrap_or_else(PoisonError::into_inner) = Some(folder.to_owned());
            }
            Step::CheckedOut(percent) => setups.percent(thread, "checkout", percent),
            Step::SubmodulesOff(source) => {
                let detail = format!("disabled in {source}");
                setups.status(thread, "submodules", "skipped", Some(&detail));
            }
            Step::SubmodulesStarted => {
                setups.status(thread, "checkout", "done", None);
                setups.status(thread, "submodules", "running", None);
            }
            Step::Submodule(path) => setups.detail(thread, "submodules", path),
            Step::SubmodulesDone(None) => setups.status(thread, "submodules", "done", None),
            Step::SubmodulesDone(problem) => {
                setups.status(thread, "submodules", "warning", problem);
            }
        };
        let submodules = self.workspaces.setting_for(root, "worktreeSubmodules");
        let folder = self.workspaces.worktrees();
        let created = git.create_worktree(&NewWorktree {
            from: &start.from,
            branch: Some(&branch),
            base: Some(&start.base),
            path: None,
            folder: &folder,
            submodules: text(&submodules),
            progress: Some(Progress {
                stop: &attempt.stop,
                told: &told,
            }),
        });
        made.folder = claimed.into_inner().unwrap_or_else(PoisonError::into_inner);
        made.branch = made.folder.is_some().then(|| branch.clone());
        let created = created.map_err(|error| match error.error["reason"] == "ref_not_found" {
            true => no_base(&job.project, thread::text(&job.strategy["baseRef"])),
            false => Trouble::of_git(error),
        });
        // Also after a failure, which may have made and removed a branch.
        self.statuses.refs_moved(root);
        let created = created?;
        git.share_base(&branch);
        let (statuses, changed) = (self.statuses.clone(), root.to_owned());
        std::thread::spawn(move || statuses.changed(&changed));
        let worktree = &created["worktree"];
        Ok((
            thread::text(&worktree["path"]).to_owned(),
            thread::text(&worktree["refName"]).to_owned(),
        ))
    }

    /// `prepared-run.retry`: waits for what the last try leaves behind, then
    /// prepares the folder again.
    pub fn retry(&self, sent: &Value) -> Result<Value, Failure> {
        let sent = read_command(sent)?;
        let commands = &self.commands;
        let call = Call {
            command: thread::text(&sent["commandId"]),
            kind: thread::text(&sent["type"]),
            thread: thread::text(&sent["threadId"]),
        };
        let refused = |refusal| call.into_failure(refusal);
        let id = thread::text(&sent["runId"]);
        let run = commands.run_now(id).map_err(refused)?;
        let of_thread = run["threadId"] == call.thread;
        let thread = commands.thread_now(call.thread).map_err(refused)?;
        let project = self
            .project(thread::text(&thread["projectId"]))
            .map_err(refused)?;
        if let (true, Some(project)) = (of_thread, &project)
            && let Err(Trouble::Refused(failure)) =
                self.refuse_unported(project, &run["workspacePreparation"])
        {
            return Err(failure);
        }
        let mut was_stopped = false;
        if of_thread && run["status"] == "interrupted" {
            was_stopped = commands.setups.released_or_stopped(call.thread);
        }
        let done = commands
            .obey_unless(
                &sent,
                was_stopped.then_some("Workspace preparation retry was stopped."),
            )
            .map_err(refused)?;
        let again = || -> Result<(), Trouble> {
            let wrong = Trouble::of(UPDATE);
            let run = commands.run_now(id).map_err(&wrong)?;
            let strategy = &run["workspacePreparation"];
            if run["status"] != "preparing" || strategy.is_null() {
                return Ok(());
            }
            let thread = commands.thread_now(call.thread).map_err(&wrong)?;
            let Some(reserved) = Reserved::of(commands, call.command) else {
                return Ok(());
            };
            let has_folder = strategy["type"] == "worktree"
                && !thread["worktreePath"].is_null()
                && !thread["branch"].is_null();
            let project = project
                .clone()
                .ok_or_else(|| Trouble::During(PROJECT, "Project no longer exists.".into()))?;
            self.prepare_later(
                Job {
                    command: call.command.to_owned(),
                    thread: call.thread.to_owned(),
                    run: Some(id.to_owned()),
                    project,
                    strategy: match has_folder {
                        true => json!({
                            "type": "existing_worktree",
                            "worktreePath": thread["worktreePath"],
                            "branch": thread["branch"],
                        }),
                        false => strategy.clone(),
                    },
                    reused: has_folder.then(|| strategy["baseRef"].clone()),
                    has_message: true,
                    checked_since: None,
                },
                reserved,
            );
            Ok(())
        };
        if let Err(trouble) = again() {
            let job = Job {
                command: call.command.to_owned(),
                thread: call.thread.to_owned(),
                run: Some(id.to_owned()),
                project: Value::Null,
                strategy: Value::Null,
                reused: None,
                has_message: true,
                checked_since: None,
            };
            self.fail(&job, false, trouble.detail());
        }
        Ok(json!({ "sequence": done.sequence }))
    }
}

fn no_base(project: &Value, base: &str) -> Trouble {
    let title = thread::text(&project["title"]);
    let root = thread::text(&project["workspaceRoot"]);
    Trouble::Plain(
        "ThreadLaunchBaseRefError",
        format!(
            "Base ref \"{base}\" does not resolve to a commit in project \"{title}\" ({root})."
        ),
    )
}

pub(super) fn disabled(instance: &str, project: &str) -> String {
    format!("Provider instance \"{instance}\" is disabled for project {project}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_branches_nobody_chose_are_the_originals() {
        for (name, flat) in &DATA.flattened {
            assert!(is_temporary(name), "{name}");
            assert_eq!(flattened(name), *flat);
        }
        assert!(!is_temporary("t3/feature"));
        assert_eq!(branch_prefix("/Tëam one/--x--/ "), "Team-one/x");
    }
}
