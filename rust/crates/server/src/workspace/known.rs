//! Which folders the server knows: projects, their tracked folders, and the
//! worktrees made for threads. Only in these may a client write.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use wire_rpc::{Failure, UnaryResult};

use super::folders::{self, Folder};
use super::sql;
use super::write::Locks;
use crate::paths::{self, is_network, is_within, resolve};
use crate::settings::SettingsStore;
use crate::shell::{ReadError, ShellStore, rows};
use crate::vcs::git::Git;
use crate::vcs::registered_worktree;

pub struct Workspaces {
    pub(super) state_dir: PathBuf,
    shell: Arc<ShellStore>,
    settings: Arc<SettingsStore>,
    pub(super) locks: Locks,
}

/// A path as written and as it resolves, where that differs.
fn spellings(path: &str) -> Vec<String> {
    let mut both = vec![path.to_owned()];
    both.extend(paths::real(path).ok().filter(|real| real != path));
    both
}

/// Where a path leads: its nearest existing folder's, then what is missing.
fn real_location(path: &str) -> String {
    match (paths::real(path), path.rsplit_once('/')) {
        (Ok(real), _) => real,
        (Err(_), Some((parent, name))) if !parent.is_empty() => {
            format!("{}/{name}", real_location(parent).trim_end_matches('/'))
        }
        _ => path.to_owned(),
    }
}

fn ancestors(path: &str) -> impl Iterator<Item = String> {
    let ancestors = Path::new(path).ancestors();
    ancestors.map(|path| path.to_string_lossy().into_owned())
}

impl Workspaces {
    pub fn new(state_dir: &Path, shell: Arc<ShellStore>, settings: Arc<SettingsStore>) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            shell,
            settings,
            locks: Locks::default(),
        }
    }

    fn base_dir(&self) -> &Path {
        self.state_dir.parent().unwrap_or(&self.state_dir)
    }

    fn default_worktrees(&self) -> String {
        self.base_dir()
            .join("worktrees")
            .to_string_lossy()
            .into_owned()
    }

    /// The folder a setting names, if this computer could use it.
    fn worktrees_at(&self, setting: &str) -> Option<String> {
        if setting.is_empty() {
            return Some(self.default_worktrees());
        }
        let expanded = paths::expand_home(setting);
        let named = expanded.starts_with('/').then(|| resolve(&expanded, ""))?;
        (named != "/").then_some(named)
    }

    /// Where new worktrees go.
    pub fn worktrees(&self) -> String {
        let settings = self.settings.get_or_careful();
        let setting = settings
            .get("worktreesDirectory")
            .as_str()
            .unwrap_or_default();
        self.worktrees_at(setting)
            .unwrap_or_else(|| self.default_worktrees())
    }

    fn all_worktrees(&self) -> Vec<String> {
        let settings = self.settings.get_or_careful();
        let earlier = settings.get("previousWorktreesDirectories");
        let named = std::iter::once(settings.get("worktreesDirectory"))
            .chain(earlier.as_array().into_iter().flatten())
            .filter_map(Value::as_str);
        let mut found = vec![self.default_worktrees()];
        for setting in named {
            found.extend(
                self.worktrees_at(setting)
                    .filter(|path| !found.contains(path)),
            );
        }
        found
    }

    pub fn setting(&self, name: &str) -> Value {
        self.settings.get_or_careful().get(name).clone()
    }

    pub fn locks(&self) -> &Locks {
        &self.locks
    }

    pub fn shell(&self) -> &ShellStore {
        &self.shell
    }

    /// A setting as the project at a folder has it.
    pub fn setting_for(&self, root: &str, name: &str) -> Value {
        let settings = self.settings.get_or_careful();
        let named = resolve(root, "");
        let projects = self.projects().unwrap_or_default();
        let project = projects
            .iter()
            .find(|project| project["workspaceRoot"] == named.as_str());
        let own = project.and_then(|project| {
            let overrides = &settings.get("projectSettingsOverrides")[project["id"].as_str()?];
            overrides.get(name).cloned()
        });
        own.unwrap_or_else(|| settings.get(name).clone())
    }

    pub fn projects(&self) -> Result<Vec<Value>, ReadError> {
        self.shell.project_rows()
    }

    fn project(&self, id: &Value) -> Result<Option<Value>, ReadError> {
        let mut projects = self.projects()?.into_iter();
        Ok(projects.find(|project| project["id"] == *id))
    }

    /// Whether a path, with its links resolved, is in a folder the server knows.
    pub fn contains(&self, path: &str) -> bool {
        // A folder that is gone still counts, as something may be saved there.
        let root = |path: &str| {
            let named = resolve(path, "");
            let real = match paths::real(&named) {
                Ok(real) => real,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => named,
                Err(_) => return None,
            };
            (real != "/").then_some(real)
        };
        let holds = |folder: &str| root(folder).is_some_and(|root| is_within(path, &root));
        let managed = self.all_worktrees();
        if managed.iter().any(|folder| holds(folder)) {
            return true;
        }
        let projects = self.projects().unwrap_or_default();
        let folder = |value: &Value, field: &str| holds(value[field].as_str().unwrap_or_default());
        if projects
            .iter()
            .any(|project| folder(project, "workspaceRoot"))
        {
            return true;
        }
        let mut tracked = projects
            .iter()
            .flat_map(|project| project["trackedFolders"].as_array().into_iter().flatten());
        if tracked.any(|tracked| folder(tracked, "path")) {
            return true;
        }
        let threads = self
            .shell
            .read(|connection| Ok(rows(connection, sql("projectWorktrees"), &[])?));
        threads.unwrap_or_default().iter().any(|thread| {
            let named = thread["worktreePath"].as_str().unwrap_or_default();
            // A client names these, so one counts only where the server makes
            // them or where git lists it for the project.
            let Some(real) = named
                .starts_with('/')
                .then(|| paths::real(named).ok())
                .flatten()
                .filter(|real| real != "/" && is_within(path, real))
            else {
                return false;
            };
            let named = resolve(named, "");
            managed.iter().any(|folder| is_within(&named, folder))
                || projects
                    .iter()
                    .filter(|project| project["id"] == thread["projectId"])
                    .filter_map(|project| project["workspaceRoot"].as_str())
                    .any(|root| registered_worktree(root, &real))
        })
    }

    /// `orchestration.getWorktreeThreadIds`: threads that work in a worktree,
    /// or in a folder inside it.
    pub fn thread_ids(&self, worktree: &str) -> Result<Vec<Value>, ReadError> {
        let threads = self
            .shell
            .read(|connection| Ok(rows(connection, sql("threadWorktrees"), &[])?))?;
        let real = |path: &str| match is_network(path) {
            true => path.to_owned(),
            false => paths::real(path).unwrap_or_else(|_| path.to_owned()),
        };
        let root = real(worktree);
        let inside = |path: &str, root: &str| {
            let root = root.trim_end_matches('/');
            path.trim_end_matches('/') == root || path.starts_with(&format!("{root}/"))
        };
        let used = threads.into_iter().filter(|thread| {
            let path = thread["worktree_path"].as_str().unwrap_or_default();
            inside(path, worktree) || inside(&real(path), &root)
        });
        Ok(used.map(|thread| thread["thread_id"].clone()).collect())
    }

    /// The project whose folder is in a worktree, which removing would break.
    pub fn project_inside(&self, worktree: &str) -> Result<Option<Value>, ReadError> {
        let removed = spellings(worktree);
        let mut projects = self.projects()?.into_iter();
        Ok(projects.find(|project| {
            let root = resolve(project["workspaceRoot"].as_str().unwrap_or_default(), "");
            let roots = spellings(&root);
            removed
                .iter()
                .any(|removed| roots.iter().any(|root| is_within(root, removed)))
        }))
    }

    /// The task folder that is, or contains, a path. Only the original makes
    /// these.
    pub fn task_folder(&self, path: &str) -> Result<Value, ReadError> {
        if !path.starts_with('/') {
            return Ok(Value::Null);
        }
        let named = resolve(path, "");
        let real = real_location(&named);
        let candidates: HashSet<String> = ancestors(&named).chain(ancestors(&real)).collect();
        let candidates = json!(candidates.into_iter().collect::<Vec<_>>());
        let sql = format!(
            "SELECT {} FROM task_folders
             WHERE root IN (SELECT value FROM json_each(?1))
                OR real_root IN (SELECT value FROM json_each(?1))
             ORDER BY length(root) DESC LIMIT 1",
            sql("taskFolderColumns")
        );
        let found = self
            .shell
            .read(|connection| Ok(rows(connection, &sql, &[&candidates])?))?;
        let Some(mut row) = found.into_iter().next() else {
            return Ok(Value::Null);
        };
        row["projectIsWorktree"] = (row["projectIsWorktree"] == 1).into();
        let repositories = row["repositories"].as_str().unwrap_or("[]");
        row["repositories"] = serde_json::from_str(repositories)
            .map_err(|error| ReadError::Document(format!("a task folder: {error}")))?;
        if row["baseBranch"].as_str().unwrap_or_default().is_empty() {
            row.shift_remove("baseBranch");
        }
        Ok(row.into())
    }

    /// Whether new worktrees of a project cover several repositories, which
    /// takes a task folder.
    pub fn tracks_folders(&self, root: &str) -> Result<bool, ReadError> {
        let named = resolve(root, "");
        Ok(self.projects()?.iter().any(|project| {
            project["workspaceRoot"] == named.as_str()
                && project["trackedFolders"]
                    .as_array()
                    .is_some_and(|folders| !folders.is_empty())
        }))
    }

    /// `workspace.listFolders`: the folders a project tracks, and their state.
    pub fn folders(&self, sent: &Value) -> UnaryResult {
        let failed = |detail: String| {
            Failure::Fail(json!({
                "_tag": "WorkspaceFoldersError",
                "operation": "list",
                "detail": detail,
            }))
        };
        let id = &sent["projectId"];
        let missing = || {
            failed(format!(
                "Project {} was not found.",
                id.as_str().unwrap_or_default()
            ))
        };
        let project = self
            .project(id)
            .map_err(|_| missing())?
            .ok_or_else(missing)?;
        let tracked = Folder::list(&project["trackedFolders"]);
        let root = project["workspaceRoot"].as_str().unwrap_or_default();
        let listed = folders::merge(folders::discover(root), &tracked);
        let folders = listed.iter().map(|folder| {
            let mut shown = folder.to_json();
            let state = folders::state(&folder.path);
            shown["state"] = state.into();
            if state == "git" {
                let git = Git {
                    cwd: &folder.path,
                    ceiling: None,
                };
                let args = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
                let found = git.run("WorkspaceFolders.list.hasCommits", &args);
                if found.is_ok_and(|found| found.code == 1) {
                    shown["hasCommits"] = false.into();
                }
            }
            shown
        });
        Ok(json!({ "folders": folders.collect::<Vec<_>>() }))
    }

    /// `workspace.scanFolders`: the repositories in a folder.
    pub fn scan(&self, sent: &Value) -> UnaryResult {
        folders::scan_folders(sent["workspaceRoot"].as_str().unwrap_or_default()).map_err(
            |detail| {
                Failure::Fail(json!({
                    "_tag": "WorkspaceFoldersError",
                    "operation": "scan",
                    "detail": detail,
                }))
            },
        )
    }
}
