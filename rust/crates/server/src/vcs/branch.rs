//! What a branch is compared with, and how many lines it changed since.

use std::collections::HashSet;
use std::path::Path;

use super::git::{Git, GitError, HARDENED, Input, error, trim};
use super::numstat;

const MAX_UNTRACKED_FILES: usize = 5_000;
const MAX_UNTRACKED_BYTES: u64 = 256 * 1024 * 1024;

/// The base a client shows, and the full ref it stands for.
struct Base {
    shown: String,
    reference: String,
}

impl Base {
    fn remote(short: &str) -> Self {
        Self {
            shown: short.to_owned(),
            reference: format!("refs/remotes/{short}"),
        }
    }
}

impl Git<'_> {
    fn has_ref(&self, reference: &str) -> Result<bool, GitError> {
        self.is(
            "GitVcsDriver.showRef",
            &["show-ref", "--verify", "--quiet", reference],
        )
    }

    fn has_branch(&self, name: &str) -> Result<bool, GitError> {
        self.has_ref(&format!("refs/heads/{name}"))
    }

    fn config(&self, key: &str) -> Result<Option<String>, GitError> {
        let found = self.run("GitVcsDriver.readConfigValue", &["config", "--get", key])?;
        let value = trim(&found.stdout);
        Ok((found.ok() && !value.is_empty()).then(|| value.to_owned()))
    }

    pub fn remotes(&self) -> Result<Vec<String>, GitError> {
        let found = self.run("GitVcsDriver.listRemoteNames", &["remote"])?;
        if !found.ok() {
            return Err(error(
                "GitVcsDriver.listRemoteNames",
                self.cwd,
                "git remote failed.",
            ));
        }
        let names = found.stdout.lines().map(trim);
        Ok(names
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The branch a remote's HEAD names, if that branch still exists.
    fn remote_default(&self, remote: &str) -> Result<Option<String>, GitError> {
        let head = format!("refs/remotes/{remote}/HEAD");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            &head,
        ];
        let found = self.run("GitVcsDriver.resolveDefaultBranchName", &args)?;
        let name = trim(&found.stdout)
            .strip_prefix(&format!("refs/remotes/{remote}/"))
            .filter(|name| found.ok() && !name.is_empty() && *name != "HEAD");
        Ok(name.map(str::to_owned))
    }

    pub fn default_branch(&self, remotes: &[String]) -> Result<Option<String>, GitError> {
        let origin = self.remote_default("origin")?;
        match remotes.first() {
            Some(first) if origin.is_none() && !remotes.iter().any(|name| name == "origin") => {
                self.remote_default(first)
            }
            _ => Ok(origin),
        }
    }

    /// A base named in full, or by its remote.
    fn named_base(&self, name: &str) -> Result<Option<Base>, GitError> {
        let reference = if name.starts_with("refs/heads/") || name.starts_with("refs/remotes/") {
            name.to_owned()
        } else if name.contains('/') && !name.starts_with("refs/") {
            format!("refs/remotes/{name}")
        } else {
            return Ok(None);
        };
        Ok(self.has_ref(&reference)?.then(|| Base {
            shown: name.to_owned(),
            reference,
        }))
    }

    /// What a branch follows. A full ref, so a local branch or a tag with a
    /// similar name cannot stand in for it.
    fn tracked_base(&self, branch: &str) -> Result<Option<Base>, GitError> {
        let upstream = format!("{branch}@{{upstream}}");
        let found = self.run(
            "GitVcsDriver.resolveTrackedRemoteBaseRef",
            &["rev-parse", "--symbolic-full-name", &upstream],
        )?;
        let short = trim(&found.stdout).strip_prefix("refs/remotes/");
        Ok(short.filter(|_| found.ok()).map(Base::remote))
    }

    fn base_of(&self, branch: &str) -> Result<Option<Base>, GitError> {
        if let Some(configured) = self.config(&format!("branch.{branch}.t3-merge-base-ref"))?
            && configured.starts_with("refs/")
            && let Some(base) = self.named_base(&configured)?
        {
            let short = configured
                .strip_prefix("refs/remotes/")
                .unwrap_or(&configured);
            let shown = if self.has_branch(short)? {
                configured.clone()
            } else {
                short.to_owned()
            };
            return Ok(Some(Base { shown, ..base }));
        }

        let configured = match self.config(&format!("branch.{branch}.t3-merge-base"))? {
            Some(base) => base,
            None => self
                .config(&format!("branch.{branch}.gh-merge-base"))?
                .unwrap_or_default(),
        };
        if let Some(base) = self.named_base(&configured)? {
            if configured.contains('/')
                && !configured.starts_with("refs/")
                && self.has_branch(&configured)?
            {
                let reference = format!("refs/heads/{configured}");
                return Ok(Some(Base {
                    shown: reference.clone(),
                    reference,
                }));
            }
            return Ok(Some(base));
        }
        if !configured.is_empty()
            && configured != branch
            && let Some(base) = self.tracked_base(&configured)?
        {
            return Ok(Some(base));
        }

        let remotes = self.remotes()?;
        let origin = remotes.iter().find(|name| *name == "origin");
        let primary = origin.or(remotes.first());
        let default = match primary {
            Some(primary) => self.remote_default(primary)?,
            None => None,
        };
        let candidates = [
            Some(configured),
            default,
            Some("main".into()),
            Some("master".into()),
        ];
        for candidate in candidates.into_iter().flatten() {
            let name = candidate
                .strip_prefix("origin/")
                .or_else(|| candidate.strip_prefix(primary?)?.strip_prefix('/'))
                .unwrap_or(&candidate);
            if name.is_empty() {
                continue;
            }
            if name == branch
                && let Some(base) = self.tracked_base(branch)?
            {
                return Ok(Some(base));
            }
            if let Some(primary) = primary {
                let base = Base::remote(&format!("{primary}/{name}"));
                if self.has_ref(&base.reference)? {
                    return Ok(Some(base));
                }
            }
            if name != branch && self.has_branch(name)? {
                return Ok(Some(Base {
                    shown: name.to_owned(),
                    reference: format!("refs/heads/{name}"),
                }));
            }
        }
        Ok(None)
    }

    /// The base to show, and the commit where the branch left it.
    fn merge_base(&self, branch: Option<&str>) -> Result<(Option<String>, String), GitError> {
        const OPERATION: &str = "GitVcsDriver.resolveReviewMergeBase";
        let from_head = || Ok((None, "HEAD".to_owned()));
        let base = branch.and_then(|branch| self.base_of(branch).unwrap_or(None));
        let Some(base) = base else {
            return from_head();
        };
        let args = ["merge-base", "--end-of-options", &base.reference, "HEAD"];
        let found = self.run(OPERATION, &args)?;
        let commit = found.stdout.trim();
        if found.ok() && !commit.is_empty() {
            return Ok((Some(base.shown), commit.to_owned()));
        }
        if !self.is(OPERATION, &["rev-parse", "--verify", "--quiet", "HEAD"])? {
            return from_head();
        }
        Err(error(OPERATION, self.cwd, "There is no common commit."))
    }

    /// The untracked files under some folders. A nested repository is listed
    /// as its folder, and one without a commit cannot be counted.
    fn untracked(&self, roots: &[String]) -> Result<Vec<String>, GitError> {
        const OPERATION: &str = "GitVcsDriver.review.listUntracked";
        let length: usize = roots.iter().map(|root| root.len() + 16).sum();
        let mut specs = Vec::new();
        if roots.len() <= 128 && length < 8_000 {
            specs.extend(roots.iter().map(|root| format!(":(top,literal){root}")));
        }
        let list = |command: &[&str]| -> Result<Vec<String>, GitError> {
            let args: Vec<&str> = (HARDENED.iter().chain(command).copied())
                .chain(specs.iter().map(String::as_str))
                .collect();
            let found = self.run(OPERATION, &args)?;
            if !found.ok() {
                return Err(error(OPERATION, self.cwd, "Could not list files."));
            }
            let names = found.stdout.split('\0').filter(|name| !name.is_empty());
            Ok(names.map(str::to_owned).collect())
        };
        let mut files = list(&["ls-files", "--others", "--exclude-standard", "-z", "--"])?;
        // Adding a file back would hide that its deletion is staged.
        let deleted = list(&[
            "diff",
            "--cached",
            "--no-renames",
            "--name-only",
            "--diff-filter=D",
            "-z",
            "HEAD",
            "--",
        ])
        .unwrap_or_default();
        let deleted: HashSet<String> = deleted.into_iter().collect();
        files.retain(|file| {
            let nested_without_commit = file.ends_with('/')
                && !self
                    .at(&format!("{}/{file}", self.cwd))
                    .is(OPERATION, &["rev-parse", "--verify", "--quiet", "HEAD"])
                    .unwrap_or(false);
            !deleted.contains(file) && !nested_without_commit
        });
        Ok(files)
    }

    /// Lines added and removed since the branch left its base, with
    /// uncommitted work and untracked files.
    pub fn branch_changes(
        &self,
        branch: Option<&str>,
        untracked_roots: &[String],
        head: Option<&str>,
        index: &Path,
        working_tree: Option<(u64, u64)>,
    ) -> Result<(Option<String>, u64, u64), GitError> {
        const OPERATION: &str = "GitVcsDriver.readBranchChangeTotals";
        let (mut shown, mut commit) = self.merge_base(branch)?;
        // A branch renamed since its status was read has a guessed base.
        if let Some(branch) = branch
            && !self.has_branch(branch)?
        {
            (shown, commit) = (None, "HEAD".to_owned());
        }
        if let Some((added, removed)) = working_tree
            && untracked_roots.is_empty()
            && (commit == "HEAD" || Some(commit.as_str()) == head)
        {
            return Ok((shown, added, removed));
        }

        let failed = |detail: &str| error(OPERATION, self.cwd, detail);
        let files = if untracked_roots.is_empty() {
            Vec::new()
        } else {
            self.untracked(untracked_roots)?
        };
        if files.len() > MAX_UNTRACKED_FILES {
            return Err(failed("Too many untracked files to count."));
        }
        let size = |file: &String| {
            std::fs::symlink_metadata(Path::new(self.cwd).join(file))
                .map_or(0, |found| if found.is_file() { found.len() } else { 0 })
        };
        if files.iter().map(size).sum::<u64>() > MAX_UNTRACKED_BYTES {
            return Err(failed("Untracked files are too large to count."));
        }

        // git counts an untracked file once it is noted in an index, so it is
        // noted in a copy, which leaves the repository's own alone.
        let copy = (!files.is_empty()).then(TemporaryIndex::new);
        if let Some(copy) = &copy {
            let unreadable = |_| failed("Could not prepare the review index.");
            std::fs::create_dir(&copy.folder).map_err(unreadable)?;
            if index.exists() {
                std::fs::copy(index, copy.file()).map_err(unreadable)?;
            }
            let mut args = HARDENED.to_vec();
            args.extend([
                "-c",
                "core.splitIndex=false",
                "-c",
                "splitIndex.sharedIndexExpire=never",
                "-c",
                "core.preloadIndex=false",
                "--literal-pathspecs",
                "add",
                "--sparse",
                "--intent-to-add",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ]);
            let input = Input {
                stdin: Some(format!("{}\0", files.join("\0"))),
                index: Some(&copy.file()),
            };
            if !self.run_with(OPERATION, &args, input)?.ok() {
                return Err(failed("Untracked files changed while they were counted."));
            }
        }
        let index = copy.as_ref().map(TemporaryIndex::file);
        let (added, removed) = numstat(self, &commit, index.as_deref())?
            .iter()
            .fold((0, 0), |(added, removed), file| {
                (added + file.added, removed + file.removed)
            });
        Ok((shown, added, removed))
    }
}

/// An index of its own folder, removed when the count is done.
struct TemporaryIndex {
    folder: std::path::PathBuf,
}

impl TemporaryIndex {
    fn new() -> Self {
        let name = format!("t3code-review-index-{}", uuid::Uuid::new_v4());
        Self {
            folder: std::env::temp_dir().join(name),
        }
    }

    fn file(&self) -> std::path::PathBuf {
        self.folder.join("index")
    }
}

impl Drop for TemporaryIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}
