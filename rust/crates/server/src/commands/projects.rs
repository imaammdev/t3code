//! Adds, changes and removes projects.

use std::path::{Component, PathBuf};
use std::sync::Arc;

use super::commit::{self, Receipt};
use super::*;
use crate::auth::from_iso;
use crate::events::Event;
use crate::shell::{document, project_shell};

/// What of a project is kept in the settings, and under which name there.
const IN_SETTINGS: [(&str, &str); 4] = [
    ("scripts", "defaultProjectScripts"),
    ("defaultModelSelection", "defaultModelSelection"),
    ("defaultThreadEnvMode", "defaultThreadEnvMode"),
    ("autoPull", "defaultAutoPull"),
];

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

pub(super) fn mutate(commands: &Commands, payload: &Value) -> Result<Value, Failure> {
    let mutation = Mutation {
        command: thread::text(&payload["commandId"]),
        project: thread::text(&payload["projectId"]),
        payload,
        now: now_millis(),
    };
    // Outside the transaction, because it reads folders.
    let root = match payload["type"] == "project.create" {
        true => match new_root(&mutation) {
            Ok(root) => Some(root),
            Err(refusal) => return Err(mutation.into_failure(refusal)),
        },
        false => None,
    };
    let mut deleted = false;
    let done = commands.write(|database| {
        commit::whole(database, |connection| {
            let settings = &commands.settings;
            let events = match (payload["type"].as_str(), &root) {
                (Some("project.create"), Some(root)) => {
                    create(connection, &mutation, settings, root)?
                }
                (Some("project.update"), _) => update(connection, &mutation, settings)?,
                _ => delete(connection, &mutation, &mut deleted)?,
            };
            let row = mutation
                .row(connection)?
                .ok_or_else(|| mutation.missing())?;
            Ok((events, answer(&row)?))
        })
    });
    // Tidying up after the project, so its failure does not undo that.
    if done.is_ok()
        && deleted
        && let Err(error) = commands.settings.forget_project(mutation.project)
    {
        eprintln!("{} {:?}", error.message(), error);
    }
    done.map_err(|refusal| mutation.into_failure(refusal))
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
fn answer(row: &Object) -> Result<Value, ReadError> {
    let mut shell = project_shell(row)?;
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

/// An absolute path without `.`, `..` or a slash at its end.
fn resolved(path: &str) -> Option<PathBuf> {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let path = match path.strip_prefix('~') {
        Some("") => home()?,
        Some(rest) if rest.starts_with(['/', '\\']) => home()?.join(&rest[1..]),
        _ => std::env::current_dir().ok()?.join(path),
    };
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            part => resolved.push(part),
        }
    }
    Some(resolved)
}

/// The folder a new project stands for, made if asked.
fn new_root(mutation: &Mutation) -> Result<String, Refusal> {
    let payload = mutation.payload;
    let tracks = payload["trackedFolders"].as_array();
    if tracks.is_some_and(|folders| !folders.is_empty()) {
        return Err(Refusal::unported("tracking folders outside a project"));
    }
    let sent = thread::text(&payload["workspaceRoot"]);
    let root = resolved(sent)
        .ok_or_else(|| Refusal::unported(format!("finding the folder {sent} stands for")))?;
    let shown = root
        .to_str()
        .ok_or_else(|| Refusal::unported("a folder whose name is not text"))?
        .to_owned();
    let fail =
        |name: &str, message: String| mutation.failed("normalize-workspace", cause(name, message));
    if !root.exists() && payload["createWorkspaceRootIfMissing"] == true {
        std::fs::create_dir_all(&root).map_err(|error| {
            eprintln!("{shown}: {error}");
            let message = format!("Failed to create workspace root: {shown}");
            fail("WorkspaceRootCreateFailedError", message)
        })?;
    }
    if !root.exists() {
        let message = format!("Workspace root does not exist: {shown}");
        return Err(fail("WorkspaceRootNotExistsError", message));
    }
    if !root.is_dir() {
        let message = format!("Workspace root is not a directory: {shown}");
        return Err(fail("WorkspaceRootNotDirectoryError", message));
    }
    refuse_repositories_inside(&root)?;
    Ok(shown)
}

/// The original tracks the repositories it finds two folders deep, by rules
/// that are not ported. Without any, there is nothing to track.
fn refuse_repositories_inside(root: &Path) -> Result<(), Refusal> {
    let linked = std::fs::read_to_string(root.join(".git"))
        .is_ok_and(|text| text.trim_start().starts_with("gitdir:"));
    if linked {
        return Err(Refusal::unported("adding a git worktree as a project"));
    }
    let entries = |folder: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(folder)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    let is_open = |path: &PathBuf| path.file_name().is_some_and(|name| name != "node_modules");
    let inside = entries(root);
    let lists_folders = inside.iter().any(|path| {
        path.extension()
            .is_some_and(|kind| kind == "code-workspace")
    });
    let holds_repository = |path: &PathBuf| path.join(".git").exists();
    let nested = inside.iter().filter(|path| is_open(path)).any(|path| {
        path.is_dir() && (holds_repository(path) || entries(path).iter().any(holds_repository))
    });
    match lists_folders || nested {
        true => Err(Refusal::unported(
            "adding a folder that holds other repositories",
        )),
        false => Ok(()),
    }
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
    root: &str,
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
        let owner: Option<String> = connection
            .prepare_cached(
                "SELECT (SELECT project_id FROM projection_projects
                 WHERE workspace_root = ?1 AND deleted_at IS NULL
                 ORDER BY created_at ASC, project_id ASC LIMIT 1)",
            )?
            .query_row([root], |row| row.get(0))?;
        if let Some(owner) = owner {
            return Ok(Decided::Rejected(json!({
                "_tag": "ProjectWorkspaceConflictError",
                "workspaceRoot": root,
                "conflictingProjectId": owner,
            })));
        }
        save_settings(mutation, settings)?;
        let at = to_iso(mutation.now);
        let payload = json!({
            "projectId": project,
            "title": mutation.payload["title"],
            "workspaceRoot": root,
            "defaultModelSelection": sent["defaultModelSelection"],
            "faviconPath": null,
            "projectIcon": null,
            "scripts": sent.get("scripts").unwrap_or(&json!([])),
            "createdAt": at,
            "updatedAt": at,
        });
        Ok(Decided::Event("project.created", payload))
    })
}

fn update(
    connection: &Connection,
    mutation: &Mutation,
    settings: &SettingsStore,
) -> Result<Events, Refusal> {
    let kind = "project.meta.update";
    let sent = mutation.payload;
    let current = mutation
        .row(connection)?
        .filter(|row| row["deletedAt"].is_null())
        .ok_or_else(|| mutation.missing())?;
    let folders = ["trackedFolders", "trackFolders", "untrackFolders"];
    if folders.iter().any(|field| !sent[*field].is_null()) {
        return Err(Refusal::unported("tracking folders outside a project"));
    }
    if !sent["workspaceRoot"].is_null() && sent["workspaceRoot"] != current["workspaceRoot"] {
        return Err(Refusal::unported("moving a project to another folder"));
    }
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
        save_settings(mutation, settings)?;
        let at = Value::from(to_iso(mutation.now));
        let mut payload = json!({ "projectId": mutation.project });
        if !sent["title"].is_null() {
            payload["title"] = sent["title"].clone();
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
                ("trackedFolders", "[]".into()),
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
            for column in [
                "title",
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
