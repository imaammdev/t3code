//! Tells which threads work in a checkout, as moving it moves them all.

use std::collections::HashSet;

use serde_json::Value;

use super::Workspaces;
use super::folders::{self, Folder};
use crate::paths::{self, is_within};
use crate::vcs::git::{Git, GitError};
use crate::vcs::refs::unrun;

fn real(path: &str) -> String {
    paths::real(path).unwrap_or_else(|_| path.to_owned())
}

fn same(a: &str, b: &str) -> bool {
    is_within(a, b) && is_within(b, a)
}

fn root(path: &str) -> Option<String> {
    let git = Git {
        cwd: path,
        ceiling: None,
    };
    git.root().ok().flatten()
}

fn detail(titles: &[&str]) -> String {
    let quoted: Vec<String> = titles.iter().map(|title| format!("'{title}'")).collect();
    let names = match quoted.len() {
        0..=2 => quoted.join(" and "),
        many => format!("{} and {} more", quoted[..2].join(", "), many - 2),
    };
    let (are, them) = match quoted.len() {
        1 => ("is", "it"),
        _ => ("are", "them"),
    };
    format!(
        "{names} {are} still working in this checkout. Wait for {them} to finish, or use a worktree for a separate branch."
    )
}

impl Workspaces {
    /// Refuses when a thread is at work in the checkout of `cwd`. What cannot
    /// be read does not count, as in the original.
    pub fn check_idle(&self, operation: &str, cwd: &str) -> Result<(), GitError> {
        let threads = self.shell().working().unwrap_or_default();
        if threads.is_empty() {
            return Ok(());
        }
        let root_paths: Vec<String> = match root(cwd) {
            Some(root) => vec![real(&root), root],
            None => vec![],
        };
        let mut checkouts = vec![cwd.to_owned(), real(cwd)];
        checkouts.extend(root_paths.iter().cloned());
        let mut held = checkouts.clone();
        for checkout in &checkouts {
            let task = self.task_folder(checkout).unwrap_or_default();
            if let Some(project) = task["projectPath"].as_str() {
                held.extend([project.to_owned(), real(project)]);
            }
        }
        let among = |path: &str, paths: &[String]| paths.iter().any(|other| same(path, other));
        // A folder below the root is the same checkout, unless it is a
        // repository of its own.
        let shares_root = |path: &str| {
            let below = (root_paths.iter()).any(|root| is_within(path, root) && !same(path, root));
            below
                && root(path)
                    .is_some_and(|own| among(&own, &root_paths) || among(&real(&own), &root_paths))
        };
        let works_here = |path: &str| {
            let real = real(path);
            among(path, &held) || among(&real, &held) || shares_root(&real)
        };
        let project_is_here = |project: &Value| {
            let workspace_root = project["workspaceRoot"].as_str().unwrap_or_default();
            let tracked = Folder::list(&project["trackedFolders"]);
            let mut named = vec![workspace_root.to_owned()];
            named.extend(tracked.iter().map(|folder| folder.path.clone()));
            let resolved: Vec<String> = named.iter().map(|path| real(path)).collect();
            let is_here = |paths: &[String]| paths.iter().any(|path| among(path, &checkouts));
            if is_here(&named) || is_here(&resolved) {
                return true;
            }
            let is_around = [&named[0], &resolved[0]].iter().any(|outer| {
                (root_paths.iter()).any(|root| is_within(root, outer) && !same(root, outer))
            });
            if is_around {
                // One cloned just now is on disk before the project lists it.
                let live = folders::merge(folders::discover(workspace_root), &tracked);
                let live: Vec<String> = live.into_iter().map(|folder| folder.path).collect();
                let resolved: Vec<String> = live.iter().map(|path| real(path)).collect();
                if is_here(&live) || is_here(&resolved) {
                    return true;
                }
            }
            resolved.iter().any(|path| shares_root(path))
        };
        let projects = self.projects().unwrap_or_default();
        let busy = threads
            .iter()
            .filter(|thread| match thread["worktreePath"].as_str() {
                Some(worktree) => works_here(worktree),
                None => projects
                    .iter()
                    .find(|project| project["id"] == thread["projectId"])
                    .is_some_and(project_is_here),
            });
        let mut seen = HashSet::new();
        let titles: Vec<&str> = busy
            .filter(|thread| seen.insert(thread["id"].to_string()))
            .map(|thread| thread["title"].as_str().unwrap_or_default())
            .collect();
        match titles.is_empty() {
            true => Ok(()),
            false => Err(unrun(operation, "git checkout", cwd, &detail(&titles))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::detail;

    #[test]
    fn busy_threads_are_named_as_the_original_names_them() {
        assert!(detail(&["A"]).starts_with("'A' is still working in this checkout. Wait for it"));
        assert!(detail(&["A", "B"]).starts_with("'A' and 'B' are still"));
        assert!(detail(&["A", "B", "C", "D"]).starts_with("'A', 'B' and 2 more are still"));
    }
}
