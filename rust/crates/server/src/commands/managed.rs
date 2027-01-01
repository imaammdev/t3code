//! Projects whose folder the server makes: new ones asked for by name, and
//! the one that holds threads without a project.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock};

use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;
use wire_rpc::Failure;

use super::thread;
use super::{Commands, Refusal};
use crate::contract_data::js_trim;
use crate::paths;
use crate::vcs::actions::fold;
use crate::vcs::git::{Git, Input};

static DATA: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::MANAGED_JSON).expect("contract data"));

fn data(name: &str) -> &'static str {
    DATA[name].as_str().expect("contract data")
}

const NO_FOLDER: &str = "Failed to create the project folder.";
const NO_PROJECT: &str = "Failed to create the project.";
const NO_SCRATCH_FOLDER: &str = "Failed to create the folder for threads without a project.";
const NO_SCRATCH_PROJECT: &str = "Failed to create the project for threads without a project.";

fn failed(name: &str, message: &str, why: Value) -> Failure {
    let mut cause = json!({ "name": name, "message": message });
    if !why.is_null() {
        cause["cause"] = why;
    }
    Failure::Fail(json!({
        "_tag": "OrchestrationDispatchCommandError",
        "message": message,
        "cause": cause,
    }))
}

fn why(failure: Failure) -> Result<Value, Failure> {
    match failure {
        Failure::Fail(error) => Ok(json!({
            "name": error["_tag"],
            "message": error["message"],
        })),
        // Not ported, or out of order: told as it is.
        defect => Err(defect),
    }
}

fn folder_name(name: &str) -> String {
    static RESERVED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^(con|prn|aux|nul|com[1-9]|lpt[1-9])$").expect("a pattern"));
    static OTHERS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9]+").expect("a pattern"));
    let plain = fold(name).to_lowercase();
    let slug = OTHERS.replace_all(&plain, "-");
    let slug = slug.trim_start_matches('-');
    let slug = slug[..slug.len().min(64)].trim_end_matches('-');
    match slug {
        "" => "project".into(),
        slug if RESERVED.is_match(slug) => format!("{slug}-project"),
        slug => slug.to_owned(),
    }
}

/// The name of a folder for a thread without a project: the day, the first
/// words of what was asked, and the thread.
pub(super) fn words_folder(day: &str, text: &str, id: &str) -> String {
    let plain = fold(text).to_lowercase();
    let words =
        plain.split(|letter: char| !letter.is_ascii_lowercase() && !letter.is_ascii_digit());
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).take(5).collect();
    let words = words.join("-");
    let words = words[..words.len().min(48)].trim_end_matches('-');
    let parts = [day, words, id].into_iter().filter(|part| !part.is_empty());
    parts.collect::<Vec<_>>().join("-")
}

fn icon(name: &str) -> String {
    static BETWEEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("a pattern"));
    let words = BETWEEN.split(name).filter(|word| !word.is_empty());
    let initials: String = words
        .take(2)
        .filter_map(|word| word.chars().next())
        .collect();
    let mut initials = initials.to_uppercase();
    if initials.is_empty() {
        initials = js_trim(name).chars().next().unwrap_or('?').to_string();
    }
    let hash = name.chars().fold(0u32, |hash, letter| {
        hash.wrapping_mul(31).wrapping_add(u32::from(letter))
    });
    let backgrounds = DATA["backgrounds"].as_array().expect("contract data");
    let background = &backgrounds[hash as usize % backgrounds.len()];
    let size = match initials.encode_utf16().count() {
        0 | 1 => "32",
        _ => "26",
    };
    let shown = initials
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    data("icon")
        .replace("{background}", background.as_str().expect("contract data"))
        .replace("{size}", size)
        .replace("{initials}", &shown)
}

fn commit_failure(stderr: &str) -> String {
    static NO_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)identity unknown|tell me who you are|no (name|email) was given")
            .expect("a pattern")
    });
    if NO_IDENTITY.is_match(stderr) {
        return data("noIdentity").to_owned();
    }
    let last = stderr.lines().map(js_trim).rfind(|line| !line.is_empty());
    last.unwrap_or(data("noCommit")).to_owned()
}

/// Makes the repository and its first commit. What keeps the commit from being
/// made is only told: the project works without.
fn scaffold(folder: &str, name: &str) -> Result<Option<String>, Value> {
    let git = Git {
        cwd: folder,
        ceiling: None,
    };
    let input = |seconds: u64| Input {
        timeout: Some(std::time::Duration::from_secs(seconds)),
        ..Input::default()
    };
    let run = |operation: &str, args: &[&str]| {
        let done = git.check_with(
            &format!("ManagedProjectFolders.{operation}"),
            args,
            input(10),
            None,
        );
        done.map_err(|error| error.error)
    };
    let disk = |error: std::io::Error| json!({ "name": "Error", "message": error.to_string() });
    let branch = git.config("init.defaultBranch").unwrap_or(None);
    let branch = branch.unwrap_or_else(|| "main".into());
    run("init", &["init", &format!("--initial-branch={branch}")])?;
    let at = |file: &str| Path::new(folder).join(file);
    std::fs::write(at("README.md"), data("readme").replace("{name}", name)).map_err(disk)?;
    std::fs::create_dir(at("assets")).map_err(disk)?;
    std::fs::write(at("assets/icon.svg"), icon(name)).map_err(disk)?;
    let add = ["-c", "core.safecrlf=false", "add", "--force", "--"];
    run(
        "add",
        &[&add[..], &["README.md", "assets/icon.svg"]].concat(),
    )?;
    let commit = ["commit", "--message", "Initial commit"];
    let committed = git.run_with("ManagedProjectFolders.commit", &commit, input(30));
    Ok(match committed {
        Ok(done) if done.ok() => None,
        Ok(done) => Some(commit_failure(&done.stderr)),
        Err(error) => Some(crate::vcs::actions::message_of(&error.error)),
    })
}

/// Where threads without a project keep their folders. Not inside another
/// repository, whose status and history they would share.
pub struct ScratchRoot {
    base: String,
    /// The repository around the data folder. `None` where git cannot tell.
    repository: OnceLock<Option<Option<String>>>,
}

impl ScratchRoot {
    pub fn of(state_dir: &Path) -> Self {
        let base = state_dir.parent().unwrap_or(state_dir);
        Self {
            base: paths::resolve(&base.to_string_lossy(), ""),
            repository: OnceLock::new(),
        }
    }

    pub fn get(&self) -> Result<String, String> {
        let found = self.repository.get_or_init(|| {
            let git = Git {
                cwd: &self.base,
                ceiling: None,
            };
            git.root().ok()
        });
        match found {
            Some(None) => Ok(paths::resolve(&self.base, "scratch")),
            Some(Some(repository)) => Err(data("scratchInRepository")
                .replace("{baseDir}", &self.base)
                .replace("{repositoryRoot}", repository)),
            None => Err(data("noScratch").to_owned()),
        }
    }
}

impl Commands {
    fn project_at(&self, root: &str) -> Result<Option<String>, Refusal> {
        self.read(|connection| {
            let mut found = connection.prepare(
                "SELECT project_id FROM projection_projects
                 WHERE workspace_root = ?1 AND deleted_at IS NULL",
            )?;
            let mut rows = found.query([root])?;
            Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
        })
    }

    /// `projects.createNew`.
    pub fn create_new_project(self: &Arc<Self>, sent: &Value) -> Result<Value, Failure> {
        let name = thread::text(&sent["name"]);
        let folder_failed = |why: Value| failed("NamedProjectFolderError", NO_FOLDER, why);
        let disk = |error: std::io::Error| {
            folder_failed(json!({ "name": "Error", "message": error.to_string() }))
        };
        let projects = paths::resolve(&self.scratch.base, "projects");
        std::fs::create_dir_all(&projects).map_err(disk)?;
        let wanted = folder_name(name);
        let mut claimed = None;
        for attempt in 1..=DATA["attempts"].as_u64().expect("contract data") {
            let folder = match attempt {
                1 => format!("{projects}/{wanted}"),
                _ => format!("{projects}/{wanted}-{attempt}"),
            };
            match std::fs::create_dir(&folder) {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                made => made.map_err(disk)?,
            }
            // A project whose folder was deleted still has its place.
            match self.project_at(&folder) {
                Ok(None) => {
                    claimed = Some(folder);
                    break;
                }
                owned => {
                    let _ = std::fs::remove_dir(&folder);
                    if owned.is_err() {
                        return Err(folder_failed(Value::Null));
                    }
                }
            }
        }
        let Some(root) = claimed else {
            let taken = format!("Every folder name for \"{wanted}\" is taken.");
            return Err(folder_failed(taken.into()));
        };
        let commit_error = scaffold(&root, name).map_err(|error| {
            let _ = std::fs::remove_dir_all(&root);
            folder_failed(error)
        })?;
        let id = Uuid::new_v4().to_string();
        let created = self.mutate_project(&json!({
            "type": "project.create",
            "commandId": format!("named-project:{id}"),
            "projectId": id,
            "title": name,
            "workspaceRoot": root,
        }));
        if let Err(failure) = created {
            if matches!(self.project_at(&root), Ok(None)) {
                let _ = std::fs::remove_dir_all(&root);
            }
            return Err(failed("NamedProjectCreateError", NO_PROJECT, why(failure)?));
        }
        let mut answer = json!({ "projectId": id, "workspaceRoot": root });
        if let Some(error) = commit_error {
            answer["commitError"] = error.into();
        }
        Ok(answer)
    }

    /// `projects.ensureScratch`.
    pub fn ensure_scratch(self: &Arc<Self>) -> Result<Value, Failure> {
        let root = self
            .scratch
            .get()
            .map_err(|message| failed("ScratchUnavailableError", &message, Value::Null))?;
        std::fs::create_dir_all(&root).map_err(|error| {
            let why = json!({ "name": "Error", "message": error.to_string() });
            failed("ScratchFolderError", NO_SCRATCH_FOLDER, why)
        })?;
        let broken = |why: Value| failed("ScratchProjectError", NO_SCRATCH_PROJECT, why);
        let unread = |_| broken(Value::Null);
        // A linked folder's project may live at either end of the link.
        let real = paths::real(&root).unwrap_or_else(|_| root.clone());
        for place in [&real, &root] {
            if let Some(id) = self.project_at(place).map_err(unread)? {
                return Ok(json!({ "projectId": id }));
            }
        }
        if self.is_scratch_moved(&real).map_err(unread)? {
            let reason =
                "Moving the No project to a new data folder is not ported to the Rust server yet.";
            return Err(Failure::Die(reason.into()));
        }
        let id = Uuid::new_v4().to_string();
        let created = self.mutate_project(&json!({
            "type": "project.create",
            "commandId": format!("scratch-project:{id}"),
            "projectId": id,
            "title": "No project",
            "workspaceRoot": root,
        }));
        if let Err(failure) = created {
            // Another client may have been quicker.
            if let Ok(Some(id)) = self.project_at(&root) {
                return Ok(json!({ "projectId": id }));
            }
            return Err(broken(why(failure)?));
        }
        let iconed = self.mutate_project(&json!({
            "type": "project.update",
            "commandId": format!("scratch-project-icon:{id}"),
            "projectId": id,
            "projectIcon": { "kind": "lucide", "name": "message-square-dashed", "color": "gray" },
        }));
        match iconed {
            Ok(_) => Ok(json!({ "projectId": id })),
            Err(failure) => Err(broken(why(failure)?)),
        }
    }

    /// Whether the No project's folder went with the data folder, so that the
    /// project is to follow it. One still in its old place is left alone.
    fn is_scratch_moved(&self, real: &str) -> Result<bool, Refusal> {
        let roots: Vec<String> = self.read(|connection| {
            let mut found = connection.prepare(
                "SELECT project.workspace_root FROM projection_projects AS project
                 JOIN orchestration_command_receipts AS receipt
                   ON receipt.command_id = 'scratch-project:' || project.project_id
                 WHERE project.deleted_at IS NULL AND receipt.status = 'accepted'",
            )?;
            let rows = found.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        Ok(roots.iter().any(|root| {
            root.ends_with("/scratch")
                && match paths::real(root) {
                    Ok(found) => found == real,
                    Err(error) => error.kind() == ErrorKind::NotFound,
                }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_and_icons_are_the_originals() {
        for case in DATA["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            assert_eq!(folder_name(name), case["folder"], "{name}");
            assert_eq!(icon(name), case["icon"], "{name}");
        }
    }
}
