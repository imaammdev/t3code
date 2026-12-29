//! Adds, changes and removes projects.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use super::commit::{self, Receipt};
use super::*;
use crate::auth::from_iso;
use crate::events::Event;
use crate::paths;
use crate::shell::{document, project_shell};
use crate::vcs;
use crate::workspace::folders::{self, Folder};

/// What of a project is kept in the settings, and under which name there.
const IN_SETTINGS: [(&str, &str); 4] = [
    ("scripts", "defaultProjectScripts"),
    ("defaultModelSelection", "defaultModelSelection"),
    ("defaultThreadEnvMode", "defaultThreadEnvMode"),
    ("autoPull", "defaultAutoPull"),
];

#[derive(Clone, Copy)]
struct Mutation<'a> {
    command: &'a str,
    project: &'a str,
    payload: &'a Value,
    now: EpochMillis,
}

fn cause(name: &str, message: String) -> Value {
    json!({ "name": name, "message": message })
}

impl Mutation<'_> {
    fn missing(&self) -> Refusal {
        let message = format!("Project {} was not found.", self.project);
        Refusal::told("ProjectNotFoundError", message)
    }

    fn invalid(&self, detail: impl Into<String>) -> Refusal {
        Refusal::told("ProjectInvalidError", detail.into())
    }

    fn failed(&self, operation: &str, why: Value) -> Refusal {
        let message = format!(
            "Project operation '{operation}' failed for {}.",
            self.project
        );
        let mut cause = cause("ProjectOperationError", message.clone());
        cause["cause"] = why;
        Refusal::Told { message, cause }
    }

    fn into_failure(self, refusal: Refusal) -> Failure {
        let cause = match refusal {
            Refusal::Unported(reason) => return Failure::Die(reason.into()),
            Refusal::Failed(error) => {
                eprintln!("command {}: {error}", self.command);
                let why = cause(
                    "ProjectStoreV2Error",
                    "The project could not be read.".into(),
                );
                match self.failed("read-project", why) {
                    Refusal::Told { cause, .. } => cause,
                    _ => Value::Null,
                }
            }
            Refusal::Told { cause, .. } => cause,
        };
        // Only these two say something a user can act on.
        let message = match thread::text(&cause["name"]) {
            "ProjectNotEmptyError" | "ProjectInvalidError" => cause["message"].clone(),
            _ => "Failed to mutate project.".into(),
        };
        Failure::Fail(json!({
            "_tag": "ProjectMutationError",
            "commandId": self.command,
            "message": message,
            "cause": cause,
        }))
    }

    fn row(&self, connection: &Connection) -> Result<Option<Object>, ReadError> {
        let bound = [("projectId", &self.project.into())];
        Ok(run(connection, &SQL.find_project, &bound)?.pop())
    }
}

/// The folders a project is about to have, read from disk before its row is
/// written.
#[derive(Default)]
struct Folders {
    /// The project's own, when the command names one.
    root: Option<String>,
    tracked: Option<Vec<Folder>>,
}

/// One command about projects at a time, and when each project's folders were
/// last compared with the disk.
#[derive(Default)]
pub(super) struct Projects {
    writing: Mutex<()>,
    compared: Mutex<HashMap<String, Instant>>,
}

impl Projects {
    fn write_alone(&self) -> MutexGuard<'_, ()> {
        self.writing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether a project's folders have not been looked at for a while. They
    /// are taken to be looked at now.
    fn is_due(&self, project: &str) -> bool {
        let mut compared = self
            .compared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        compared.retain(|_, at| at.elapsed() < COMPARE_EVERY);
        if compared.contains_key(project) {
            return false;
        }
        compared.insert(project.to_owned(), Instant::now());
        true
    }
}

const COMPARE_EVERY: Duration = Duration::from_secs(30);

pub(super) fn mutate(commands: &Arc<Commands>, payload: &Value) -> Result<Value, Failure> {
    let mutation = Mutation {
        command: thread::text(&payload["commandId"]),
        project: thread::text(&payload["projectId"]),
        payload,
        now: now_millis(),
    };
    let row = change(commands, &mutation).map_err(|refusal| mutation.into_failure(refusal))?;
    if row["deletedAt"].is_null() {
        let commands = commands.clone();
        let project = thread::text(&row["projectId"]).to_owned();
        if commands.projects.is_due(&project) {
            std::thread::spawn(move || compare_folders(&commands, &project));
        }
    }
    answer(commands, &row).map_err(|error| mutation.into_failure(error.into()))
}

fn change(commands: &Commands, mutation: &Mutation) -> Result<Object, Refusal> {
    let payload = mutation.payload;
    let _alone = commands.projects.write_alone();
    let before = commands.read(|connection| Ok(mutation.row(connection)?))?;
    let root_before = before.as_ref().map(|row| row["workspaceRoot"].clone());
    let folders = match payload["type"].as_str() {
        Some("project.create") => folders_of_new(mutation)?,
        Some("project.update") => folders_of_changed(mutation, before)?,
        _ => Folders::default(),
    };
    let mut deleted = false;
    let row = commands.write(|database| {
        commit::whole(database, |connection| {
            let settings = &commands.settings;
            let events = match payload["type"].as_str() {
                Some("project.create") => create(connection, mutation, settings, &folders)?,
                Some("project.update") => update(connection, mutation, settings, &folders)?,
                _ => delete(connection, mutation, &mut deleted)?,
            };
            let row = mutation
                .row(connection)?
                .ok_or_else(|| mutation.missing())?;
            Ok((events, row))
        })
    })?;
    // Tidying up after the project, so its failure does not undo that.
    if deleted && let Err(error) = commands.settings.forget_project(mutation.project) {
        eprintln!("{} {:?}", error.message(), error);
    }
    let root = &row["workspaceRoot"];
    let moved = root_before.as_ref().is_some_and(|before| before != root);
    if payload["type"] != "project.update" || moved || payload.get("faviconPath").is_some() {
        let before = root_before.as_ref().unwrap_or(root);
        let roots = [thread::text(before), thread::text(root)];
        commands.identities.forget(&roots);
    }
    Ok(row)
}

/// Brings the folders a project keeps in step with the repositories in it.
fn compare_folders(commands: &Commands, project: &str) {
    let command = format!("project-folders:{project}:{}", now_millis());
    let mutation = Mutation {
        command: &command,
        project,
        payload: &json!({ "type": "project.update" }),
        now: now_millis(),
    };
    let compared = (|| {
        let find = || commands.read(|connection| Ok(mutation.row(connection)?));
        let Some(seen) = find()? else {
            return Ok(());
        };
        let root = thread::text(&seen["workspaceRoot"]).to_owned();
        let discovered = folders::discover(&root);
        let _alone = commands.projects.write_alone();
        let Some(now) = find()?.filter(|now| now["deletedAt"].is_null()) else {
            return Ok(());
        };
        let tracked = Folder::list(&document(&now["trackedFolders"], "tracked folders")?);
        let merged = folders::merge(discovered, &tracked);
        if now["workspaceRoot"] != *root || merged == tracked {
            return Ok(());
        }
        let folders = Folders {
            root: None,
            tracked: Some(merged),
        };
        commands.write(|database| {
            commit::whole(database, |connection| {
                let events = update(connection, &mutation, &commands.settings, &folders)?;
                Ok((events, ()))
            })
        })
    })();
    if let Err(refusal) = compared {
        eprintln!("comparing the folders of {project}: {refusal:?}");
    }
}

/// Saves what the settings keep of a project. Just before the command commits,
/// so that a failure commits nothing and sending it again saves it again.
fn save_settings(mutation: &Mutation, settings: &SettingsStore) -> Result<(), Refusal> {
    let sent = IN_SETTINGS.iter().filter_map(|(field, key)| {
        Some(((*key).to_owned(), mutation.payload.get(*field)?.clone()))
    });
    let changes: Object = sent.collect();
    if changes.is_empty() {
        return Ok(());
    }
    let saved = settings.update_project(mutation.project, changes);
    saved.map(|_| ()).map_err(|error| {
        let why = error.to_cause();
        mutation.failed("dispatch-project-command", why)
    })
}

/// Why scripts cannot be saved: one that is new has an ID no shortcut can name.
fn unusable_script(sent: &Value, saved: &Value) -> Option<String> {
    let ids = |scripts: &Value| -> Vec<String> {
        let scripts = scripts.as_array().into_iter().flatten();
        scripts
            .map(|script| thread::text(&script["id"]).to_owned())
            .collect()
    };
    let saved = ids(saved);
    let sent = ids(sent);
    let new = sent
        .iter()
        .find(|id| !saved.contains(id) && !is_script_id(id))?;
    Some(format!(
        "Script IDs must be 1-{MAX_SCRIPT_ID_LENGTH} lowercase letters, digits or hyphens, starting with a letter or digit (got {} characters).",
        new.encode_utf16().count()
    ))
}

const MAX_SCRIPT_ID_LENGTH: usize = 24;

fn is_script_id(id: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=MAX_SCRIPT_ID_LENGTH).contains(&id.len())
        && id.starts_with(plain)
        && id.chars().all(|c| plain(c) || c == '-')
}

/// The project as this method answers it, in the field order of its contract.
fn answer(commands: &Commands, row: &Object) -> Result<Value, ReadError> {
    let mut shell = project_shell(row)?;
    let root = thread::text(&row["workspaceRoot"]);
    let known = match row["deletedAt"].is_null() {
        true => commands.identities.available(root),
        false => commands.identities.peek(root),
    };
    shell["repositoryIdentity"] = known.identity;
    shell["deletedAt"] = row["deletedAt"].clone();
    let fields = [
        "id",
        "title",
        "workspaceRoot",
        "repositoryIdentity",
        "faviconPath",
        "projectIcon",
        "defaultModelSelection",
        "defaultThreadEnvMode",
        "autoPull",
        "scripts",
        "trackedFolders",
        "pinnedAt",
        "archivedAt",
        "createdAt",
        "updatedAt",
        "deletedAt",
    ];
    let of = |field: &&str| ((*field).to_owned(), shell[*field].clone());
    Ok(Value::Object(fields.iter().map(of).collect()))
}

/// The folder a project stands for, made if asked.
fn normalize_root(mutation: &Mutation, sent: &str, create: bool) -> Result<String, Refusal> {
    let root = paths::resolve(&paths::expand_home(js_trim(sent)), "");
    let fail =
        |name: &str, message: String| mutation.failed("normalize-workspace", cause(name, message));
    let stat = |phase: &str| match std::fs::metadata(&root) {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => {
            let message = format!("Failed to stat workspace root '{root}' during '{phase}'.");
            Err(fail("WorkspaceRootStatFailedError", message))
        }
    };
    let mut found = stat("validate-existing")?;
    if found.is_none() && create {
        std::fs::create_dir_all(&root).map_err(|error| {
            eprintln!("{root}: {error}");
            let message = format!("Failed to create workspace root: {root}");
            fail("WorkspaceRootCreateFailedError", message)
        })?;
        found = stat("verify-created")?;
    }
    let Some(found) = found else {
        let message = format!("Workspace root does not exist: {root}");
        return Err(fail("WorkspaceRootNotExistsError", message));
    };
    if !found.is_dir() {
        let message = format!("Workspace root is not a directory: {root}");
        return Err(fail("WorkspaceRootNotDirectoryError", message));
    }
    Ok(root)
}

fn refuse_worktree_container(mutation: &Mutation, root: &str) -> Result<(), Refusal> {
    match vcs::is_worktree_container(root) {
        false => Ok(()),
        true => Err(mutation.invalid(format!(
            "{root} holds a repository's worktrees but is not a checkout itself. Add one of its worktrees as the project instead."
        ))),
    }
}

/// The folders to track: those found in the project, and the ones asked for.
fn normalize_tracked(
    mutation: &Mutation,
    root: &str,
    asked: &[Folder],
    known: &[Folder],
) -> Result<Vec<Folder>, Refusal> {
    let real = |path: &str| paths::real(path).unwrap_or_else(|_| path.to_owned());
    let real_root = real(root);
    let mut added: Vec<Folder> = Vec::new();
    let mut seen = HashSet::new();
    for folder in asked.iter().filter(|folder| !folder.discovered) {
        if !folder.path.starts_with('/') {
            return Err(mutation.invalid(format!(
                "Tracked folder '{}' must be an absolute path.",
                folder.path
            )));
        }
        let path = paths::resolve(&folder.path, "");
        // Compared by where a link leads, so that it cannot pass for another folder.
        let leads_to = real(&path);
        if paths::is_within(root, &path) || paths::is_within(&real_root, &leads_to) {
            let is_own = path == root || leads_to == real_root;
            return Err(mutation.invalid(match is_own {
                true => {
                    "The project's own folder is always part of it; track other folders.".to_owned()
                }
                false => format!("Tracked folder '{path}' contains the project's own folder."),
            }));
        }
        if !seen.insert(leads_to) {
            return Err(mutation.invalid(format!("Tracked folder '{path}' is listed twice.")));
        }
        added.push(Folder {
            path,
            name: folder.name.clone(),
            discovered: false,
        });
    }
    let most = *folders::MAX_FOLDERS;
    if added.len() > most {
        return Err(mutation.invalid(format!(
            "A project tracks at most {most} added folders; {} were given.",
            added.len()
        )));
    }
    // One that is tracked already may have gone missing since.
    let new = added
        .iter()
        .filter(|folder| known.iter().all(|known| known.path != folder.path));
    for folder in new {
        if !Path::new(&folder.path).is_dir() {
            return Err(mutation.invalid(format!(
                "'{}' is not a folder on this machine.",
                folder.path
            )));
        }
    }
    Ok(folders::merge(folders::discover(root), &added))
}

fn folders_of_new(mutation: &Mutation) -> Result<Folders, Refusal> {
    let sent = mutation.payload;
    let create = sent["createWorkspaceRootIfMissing"] == true;
    let root = normalize_root(mutation, thread::text(&sent["workspaceRoot"]), create)?;
    refuse_worktree_container(mutation, &root)?;
    let asked = Folder::list(&sent["trackedFolders"]);
    let tracked = normalize_tracked(mutation, &root, &asked, &[])?;
    Ok(Folders {
        root: Some(root),
        tracked: Some(tracked),
    })
}

fn folders_of_changed(mutation: &Mutation, before: Option<Object>) -> Result<Folders, Refusal> {
    let sent = mutation.payload;
    let before = before
        .filter(|row| row["deletedAt"].is_null())
        .ok_or_else(|| mutation.missing())?;
    let root_before = thread::text(&before["workspaceRoot"]);
    let root = match sent["workspaceRoot"].as_str() {
        Some(sent) => Some(normalize_root(mutation, sent, false)?),
        None => None,
    };
    let root = root.filter(|root| root != root_before);
    if let Some(root) = &root {
        refuse_worktree_container(mutation, root)?;
    }
    let untrack: Vec<&str> = sent["untrackFolders"]
        .as_array()
        .into_iter()
        .flatten()
        .map(thread::text)
        .collect();
    let track = Folder::list(&sent["trackFolders"]);
    if sent["trackedFolders"].is_null() && untrack.is_empty() && track.is_empty() && root.is_none()
    {
        return Ok(Folders::default());
    }
    let same = |a: &str, b: &str| paths::resolve(a, "") == paths::resolve(b, "");
    let known = Folder::list(&document(&before["trackedFolders"], "tracked folders")?);
    let mut asked = match &sent["trackedFolders"] {
        Value::Null => known.clone(),
        listed => Folder::list(listed),
    };
    asked.retain(|folder| {
        !folder.discovered && !untrack.iter().any(|path| same(path, &folder.path))
    });
    let new: Vec<Folder> = track
        .into_iter()
        .filter(|folder| !asked.iter().any(|kept| same(&kept.path, &folder.path)))
        .collect();
    asked.extend(new);
    let at = root.as_deref().unwrap_or(root_before);
    let tracked = normalize_tracked(mutation, at, &asked, &known)?;
    Ok(Folders {
        root,
        tracked: Some(tracked),
    })
}

/// The project another folder's path belongs to, as its command is refused.
fn conflict(
    connection: &Connection,
    mutation: &Mutation,
    root: &str,
) -> Result<Option<Decided>, Refusal> {
    let owner: Option<String> = connection
        .prepare_cached(
            "SELECT (SELECT project_id FROM projection_projects
             WHERE workspace_root = ?1 AND deleted_at IS NULL
             ORDER BY created_at ASC, project_id ASC LIMIT 1)",
        )?
        .query_row([root], |row| row.get(0))?;
    let other = owner.filter(|owner| owner != mutation.project);
    Ok(other.map(|owner| {
        Decided::Rejected(json!({
            "_tag": "ProjectWorkspaceConflictError",
            "workspaceRoot": root,
            "conflictingProjectId": owner,
        }))
    }))
}

/// What a project's command came to: an event, or why there is none.
enum Decided {
    Event(&'static str, Value),
    /// The refusal as its receipt keeps it.
    Rejected(Value),
}

fn invariant(kind: &str, detail: String) -> Decided {
    Decided::Rejected(json!({
        "_tag": "ProjectCommandInvariantError",
        "commandType": kind,
        "detail": detail,
    }))
}

fn create(
    connection: &Connection,
    mutation: &Mutation,
    settings: &SettingsStore,
    folders: &Folders,
) -> Result<Events, Refusal> {
    let kind = "project.create";
    commit(connection, mutation, kind, || {
        let project = mutation.project;
        if mutation.row(connection)?.is_some() {
            let detail = format!("Project '{project}' already exists and cannot be created twice.");
            return Ok(invariant(kind, detail));
        }
        let sent = mutation.payload;
        if let Some(detail) = unusable_script(&sent["scripts"], &Value::Null) {
            return Ok(invariant(kind, detail));
        }
        let root = folders.root.as_deref().unwrap_or_default();
        if let Some(conflict) = conflict(connection, mutation, root)? {
            return Ok(conflict);
        }
        save_settings(mutation, settings)?;
        let at = to_iso(mutation.now);
        let mut payload = json!({
            "projectId": project,
            "title": mutation.payload["title"],
            "workspaceRoot": root,
            "defaultModelSelection": sent["defaultModelSelection"],
            "faviconPath": null,
            "projectIcon": null,
            "scripts": sent.get("scripts").unwrap_or(&json!([])),
        });
        if let Some(tracked) = folders.tracked.as_ref().filter(|found| !found.is_empty()) {
            payload["trackedFolders"] = folders::to_json(tracked);
        }
        payload["createdAt"] = at.clone().into();
        payload["updatedAt"] = at.into();
        Ok(Decided::Event("project.created", payload))
    })
}

fn update(
    connection: &Connection,
    mutation: &Mutation,
    settings: &SettingsStore,
    folders: &Folders,
) -> Result<Events, Refusal> {
    let kind = "project.meta.update";
    let sent = mutation.payload;
    let current = mutation
        .row(connection)?
        .filter(|row| row["deletedAt"].is_null())
        .ok_or_else(|| mutation.missing())?;
    commit(connection, mutation, kind, || {
        let icon = &sent["projectIcon"];
        if icon["kind"] == "monogram" {
            let detail = "Project monograms must contain at most two characters.";
            match threads::check_monogram(thread::text(&icon["text"]), || mutation.invalid(detail))
            {
                Err(Refusal::Told { .. }) => return Ok(invariant(kind, detail.into())),
                checked => checked?,
            }
        }
        let saved = document(&current["scripts"], "a project's scripts")?;
        if let Some(detail) = unusable_script(&sent["scripts"], &saved) {
            return Ok(invariant(kind, detail));
        }
        if let Some(root) = &folders.root
            && let Some(conflict) = conflict(connection, mutation, root)?
        {
            return Ok(conflict);
        }
        save_settings(mutation, settings)?;
        let at = Value::from(to_iso(mutation.now));
        let mut payload = json!({ "projectId": mutation.project });
        if !sent["title"].is_null() {
            payload["title"] = sent["title"].clone();
        }
        if let Some(root) = &folders.root {
            payload["workspaceRoot"] = root.as_str().into();
        }
        for field in [
            "defaultModelSelection",
            "defaultThreadEnvMode",
            "autoPull",
            "faviconPath",
            "projectIcon",
            "scripts",
        ] {
            if let Some(value) = sent.get(field) {
                payload[field] = value.clone();
            }
        }
        if let Some(tracked) = &folders.tracked {
            payload["trackedFolders"] = folders::to_json(tracked);
        }
        for (field, column) in [("pinned", "pinnedAt"), ("archived", "archivedAt")] {
            payload[column] = match (&sent[field], &current[column]) {
                (Value::Bool(false), _) => Value::Null,
                (Value::Bool(true), Value::Null) => at.clone(),
                // Repeating one keeps the original time.
                (Value::Bool(true), since) => since.clone(),
                _ => continue,
            };
        }
        payload["updatedAt"] = at;
        Ok(Decided::Event("project.meta-updated", payload))
    })
}

fn delete(
    connection: &Connection,
    mutation: &Mutation,
    deleted: &mut bool,
) -> Result<Events, Refusal> {
    let kind = "project.delete";
    let current = mutation
        .row(connection)?
        .ok_or_else(|| mutation.missing())?;
    let mut events = Events::new();
    let is_first = current["deletedAt"].is_null();
    if is_first {
        events = delete_threads(connection, mutation)?;
    }
    let done = commit(connection, mutation, kind, || {
        if !is_first {
            return Ok(Decided::Rejected(json!({
                "_tag": "ProjectCommandMissingProjectError",
                "commandType": kind,
                "projectId": mutation.project,
            })));
        }
        let payload = json!({
            "projectId": mutation.project,
            "deletedAt": to_iso(mutation.now),
        });
        Ok(Decided::Event("project.deleted", payload))
    })?;
    events.extend(done);
    *deleted = is_first;
    Ok(events)
}

/// Deletes the threads of a project, each as a command of its own.
fn delete_threads(connection: &Connection, mutation: &Mutation) -> Result<Events, Refusal> {
    let bound = [&Value::from(mutation.project)];
    let rows = crate::shell::rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_threads
         WHERE project_id = ? AND deleted_at IS NULL
         ORDER BY archived_at IS NOT NULL, updated_at, thread_id",
        &bound,
    )?;
    let mut threads = rows
        .iter()
        .map(|row| document(&row["payload_json"], "a thread"))
        .collect::<Result<Vec<_>, _>>()?;
    let payload = mutation.payload;
    if !threads.is_empty() && payload["force"] != true {
        let message = format!("Project {} is not empty.", mutation.project);
        return Err(Refusal::told("ProjectNotEmptyError", message));
    }
    if let (Some(expected), Some(seen)) = (
        payload["expectedThreadIds"].as_array(),
        payload["snapshotSequence"].as_i64(),
    ) {
        for thread in &threads {
            let lineage = &thread["lineage"];
            // Clients neither hold nor count the threads that hang from others.
            let is_listed = thread["archivedAt"].is_null()
                && lineage["relationshipToParent"] != "subagent"
                && lineage["sideChat"] != true
                && lineage["workflowStep"] != true;
            if !is_listed || expected.contains(&thread["id"]) {
                continue;
            }
            let id = thread::text(&thread["id"]);
            if thread::latest_sequence(connection, id)? > seen {
                return Err(mutation.invalid(
                    "The project has new threads since removal was confirmed. Review them and try again.",
                ));
            }
        }
    }
    // Newest first: a source deleted while its fork lives keeps what the fork shows.
    threads.sort_by_key(|thread| {
        std::cmp::Reverse(from_iso(thread::text(&thread["createdAt"])).unwrap_or(0))
    });
    let mut events = Events::new();
    let at = Value::from(to_iso(mutation.now));
    for thread in threads {
        let id = thread::text(&thread["id"]);
        let command = format!("{}:delete-thread:{id}", mutation.command);
        let call = Call {
            command: &command,
            kind: "thread.delete",
            thread: id,
        };
        let bound = [("commandId", &command.as_str().into())];
        if !run(connection, &SQL.receipt, &bound)?.is_empty() {
            return Err(Refusal::unported(
                "going on with a deletion that was cut short",
            ));
        }
        let mut plan = commit::Plan::default();
        let stored = threads::stored(connection, id)?;
        super::delete::push(connection, &mut plan, &command, stored, mutation.now)?;
        let receipt = Receipt {
            call,
            aggregate: "thread",
            at: &at,
        };
        events.extend(commit::write_plan(connection, &receipt, &plan)?.0);
    }
    Ok(events)
}

/// Writes a project's event and receipt once, or its refusal.
fn commit(
    connection: &Connection,
    mutation: &Mutation,
    kind: &'static str,
    decide: impl FnOnce() -> Result<Decided, Refusal>,
) -> Result<Events, Refusal> {
    let dispatch = |why: Value| mutation.failed("dispatch-project-command", why);
    let bound = [("commandId", &mutation.command.into())];
    if let [receipt] = run(connection, &SQL.receipt, &bound)?.as_slice() {
        let of = |key: &str| thread::text(&receipt[key]);
        let command = mutation.command;
        if of("aggregateKind") != "project" {
            return Err(dispatch(commit::reused(command, "thread", 1)));
        }
        if of("aggregateId") != mutation.project || of("commandType") != kind {
            let reason = format!(
                "Command {command} was already used by {} for {}.",
                of("commandType"),
                of("aggregateId")
            );
            return Err(dispatch(reason.into()));
        }
        return match of("status") {
            "accepted" => Ok(Events::new()),
            _ => Err(rejection(
                mutation,
                &document(&receipt["error"], "a refusal")?,
            )),
        };
    }
    let decided = decide()?;
    let at = Value::from(to_iso(mutation.now));
    let receipt = Receipt {
        call: Call {
            command: mutation.command,
            kind,
            thread: mutation.project,
        },
        aggregate: "project",
        at: &at,
    };
    let (event, payload) = match decided {
        Decided::Event(event, payload) => (event, payload),
        Decided::Rejected(reason) => {
            let sequence = crate::shell::latest_sequence(connection)?;
            let error = reason.to_string();
            receipt.write(connection, &SQL.reserve, sequence, Some(&error))?;
            return Err(rejection(mutation, &reason));
        }
    };
    receipt.write(connection, &SQL.reserve, 0, None)?;
    let actor = match mutation.command.split_once(':') {
        Some((who @ ("provider" | "server"), _)) => who,
        _ => "client",
    };
    let binds = [
        ("eventId", &commit::event_id()),
        ("projectId", &mutation.project.into()),
        ("eventType", &event.into()),
        ("occurredAt", &at),
        ("commandId", &mutation.command.into()),
        ("actorKind", &actor.into()),
        ("eventPayload", &payload.to_string().into()),
        ("eventMetadata", &"{}".into()),
    ];
    let sequence = commit::sequence_of(&run(connection, &SQL.append_project, &binds)?)?;
    project(connection, mutation, event, &payload)?;
    receipt.write(connection, &SQL.settle, sequence, None)?;
    let event = Event::project(sequence, mutation.project, event);
    Ok(vec![Arc::new(event)])
}

/// How a refusal its receipt keeps is told.
fn rejection(mutation: &Mutation, reason: &Value) -> Refusal {
    let of = |key: &str| thread::text(&reason[key]);
    match of("_tag") {
        "ProjectWorkspaceConflictError" => Refusal::told(
            "ProjectConflictError",
            format!(
                "Workspace {} already belongs to project {}.",
                of("workspaceRoot"),
                of("conflictingProjectId")
            ),
        ),
        "ProjectCommandMissingProjectError" => mutation.missing(),
        _ => mutation.invalid(of("detail")),
    }
}

/// Brings the project's row up to its event.
fn project(
    connection: &Connection,
    mutation: &Mutation,
    event: &str,
    payload: &Value,
) -> Result<(), Refusal> {
    let mut row = match event {
        "project.created" => Object::new(),
        _ => mutation.row(connection)?.unwrap_or_default(),
    };
    let mut set = |column: &str, value: Value| row.insert(column.to_owned(), value);
    let as_text = |value: &Value| match value {
        Value::Null => Value::Null,
        value => value.to_string().into(),
    };
    match event {
        "project.created" => {
            for (column, value) in [
                ("hasCustomTitle", 0.into()),
                (
                    "defaultModelSelection",
                    as_text(&payload["defaultModelSelection"]),
                ),
                ("defaultThreadEnvMode", Value::Null),
                ("autoPull", 0.into()),
                ("projectIcon", Value::Null),
                ("scripts", payload["scripts"].to_string().into()),
                (
                    "trackedFolders",
                    payload
                        .get("trackedFolders")
                        .map_or("[]".into(), |folders| folders.to_string().into()),
                ),
                ("pinnedAt", Value::Null),
                ("archivedAt", Value::Null),
                ("deletedAt", Value::Null),
            ] {
                set(column, value);
            }
            for column in [
                "projectId",
                "title",
                "workspaceRoot",
                "faviconPath",
                "createdAt",
                "updatedAt",
            ] {
                set(column, payload[column].clone());
            }
        }
        "project.deleted" => {
            for column in ["deletedAt", "updatedAt"] {
                set(column, payload["deletedAt"].clone());
            }
        }
        _ => {
            if payload.get("title").is_some() {
                set("hasCustomTitle", 1.into());
            }
            if let Some(folders) = payload.get("trackedFolders") {
                set("trackedFolders", folders.to_string().into());
            }
            for column in [
                "title",
                "workspaceRoot",
                "faviconPath",
                "pinnedAt",
                "archivedAt",
                "updatedAt",
            ] {
                if let Some(value) = payload.get(column) {
                    set(column, value.clone());
                }
            }
            for column in ["defaultModelSelection", "projectIcon", "scripts"] {
                if let Some(value) = payload.get(column) {
                    set(column, as_text(value));
                }
            }
            if let Some(value) = payload.get("defaultThreadEnvMode") {
                set("defaultThreadEnvMode", value.clone());
            }
            if let Some(value) = payload.get("autoPull") {
                set("autoPull", i64::from(*value == true).into());
            }
        }
    }
    let binds = [
        ("project_id", &row["projectId"]),
        ("title", &row["title"]),
        ("has_custom_title", &row["hasCustomTitle"]),
        ("workspace_root", &row["workspaceRoot"]),
        (
            "default_model_selection_json",
            &row["defaultModelSelection"],
        ),
        ("default_thread_env_mode", &row["defaultThreadEnvMode"]),
        ("auto_pull", &row["autoPull"]),
        ("favicon_path", &row["faviconPath"]),
        ("project_icon_json", &row["projectIcon"]),
        ("scripts_json", &row["scripts"]),
        ("tracked_folders_json", &row["trackedFolders"]),
        ("pinned_at", &row["pinnedAt"]),
        ("archived_at", &row["archivedAt"]),
        ("created_at", &row["createdAt"]),
        ("updated_at", &row["updatedAt"]),
        ("deleted_at", &row["deletedAt"]),
    ];
    run(connection, &SQL.upsert_project, &binds)?;
    Ok(())
}
