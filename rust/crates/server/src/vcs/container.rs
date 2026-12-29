//! Folders that only hold a repository's worktrees.

use std::path::Path;

use super::git::Git;
use crate::paths::{is_within, real, resolve};
use crate::workspace::folders::gitfile_target;

/// The worktrees of a repository as git lists them, one list of lines each.
pub fn worktree_records(git: &Git<'_>, operation: &str) -> Option<Vec<Vec<String>>> {
    let list = |args: &[&str]| git.run(operation, args).ok().filter(|output| output.ok());
    let listed = list(&["worktree", "list", "--porcelain", "-z"]).map(|output| output.stdout);
    // Older versions of git know no `-z`.
    let listed = listed.or_else(|| {
        let output = list(&["worktree", "list", "--porcelain"])?;
        Some(output.stdout.replace('\n', "\0"))
    })?;
    let records = listed.split("\0\0").map(|record| {
        let lines = record.split('\0').filter(|line| !line.is_empty());
        lines.map(str::to_owned).collect::<Vec<_>>()
    });
    Some(records.filter(|record| !record.is_empty()).collect())
}

/// Whether a folder's `.git` leads to a repository inside it, with a worktree
/// inside it too, and the folder itself is no checkout.
pub fn is_worktree_container(folder: &str) -> bool {
    let Ok(gitfile) = std::fs::read(Path::new(folder).join(".git")) else {
        return false;
    };
    let gitfile = String::from_utf8_lossy(&gitfile);
    let Some(target) = gitfile_target(&gitfile) else {
        return false;
    };
    let (Ok(root), Ok(repository)) = (real(folder), real(&resolve(folder, target))) else {
        return false;
    };
    let is_inside = |path: &str| path != root && is_within(path, &root);
    if !is_inside(&repository) {
        return false;
    }
    let git = Git {
        cwd: folder,
        ceiling: None,
    };
    let says = |args: &[&str]| {
        let output = git.run("ProjectService.isWorktreeContainer", args).ok()?;
        output.ok().then_some(output.stdout)
    };
    let Some(bare) = says(&["rev-parse", "--is-bare-repository"]) else {
        return false;
    };
    if bare.trim() != "true"
        && (says(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"]).is_none()
            || Path::new(&repository).join("index").exists())
    {
        return false;
    }
    let worktrees = worktree_records(&git, "ProjectService.isWorktreeContainer");
    // The first is the repository's own folder.
    let linked = worktrees.unwrap_or_default().into_iter().skip(1);
    let mut paths =
        linked.filter_map(|record| Some(record[0].strip_prefix("worktree ")?.to_owned()));
    paths.any(|path| real(&path).is_ok_and(|path| is_inside(&path)))
}
