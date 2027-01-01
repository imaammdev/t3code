//! Where a new worktree starts: what a name leads to, here and at a remote.

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use super::fetch::{QUIET, askpass};
use super::git::{Git, GitError, Input, Watch, failed, trim};
use super::refs::{fetch_detail, is_ref_lock, split_remote};
use crate::worktree_setup::DATA;

/// A branch of a remote.
#[derive(Clone, Debug, PartialEq)]
pub struct AtRemote {
    pub remote: String,
    pub branch: String,
}

/// What a worktree starts from, and what its branch is compared with.
#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    pub from: String,
    pub base: String,
}

/// Whether a remote can have a branch of this name.
fn is_branch_name(name: &str) -> bool {
    static REVISION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\x00-\x20\x7f~^:?*\[\\]|\.\.|@\{").expect("a valid pattern")
    });
    name != "HEAD" && !name.starts_with('-') && !REVISION.is_match(name)
}

fn was_dropped(stderr: &str) -> bool {
    static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        let patterns = DATA.fetch.dropped.iter();
        patterns
            .map(|pattern| Regex::new(&format!("(?i){pattern}")).expect("contract data"))
            .collect()
    });
    let mut lines = stderr.lines().map(str::trim);
    lines.any(|line| PATTERNS.iter().any(|pattern| pattern.is_match(line)))
}

impl Git<'_> {
    /// Whether a name leads to a commit.
    pub fn has_commit(&self, name: &str) -> Result<bool, GitError> {
        let commit = format!("{name}^{{commit}}");
        self.is(
            "GitVcsDriver.hasCommit",
            &["rev-parse", "--verify", "--quiet", &commit],
        )
    }

    /// Whether some ref has this name, whatever it leads to.
    pub fn has_ref_named(&self, name: &str) -> Result<bool, GitError> {
        if name.contains(['*', '?', '[', '\\']) {
            return Ok(false);
        }
        let pattern = format!("refs/**/{name}");
        let args = ["for-each-ref", "--count=1", "--format=%(refname)", &pattern];
        let found = self.check("GitWorkflowService.hasRefNamed", &args)?;
        Ok(!found.stdout.trim().is_empty())
    }

    pub fn local_branches(&self) -> Result<Vec<String>, GitError> {
        let args = [
            "branch",
            "--list",
            "--no-column",
            "--format=%(refname:lstrip=2)",
        ];
        let listed = self.check("GitVcsDriver.listLocalBranchNames", &args)?;
        let names = listed.stdout.lines().map(trim);
        Ok(names
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The remote's branch that a name stands for, if a remote can have it.
    pub fn base_remote(&self, name: &str) -> Result<Option<AtRemote>, GitError> {
        let remotes = self.remotes()?;
        let local = format!("refs/heads/{name}");
        let args = [
            "for-each-ref",
            "--format=%(refname)\t%(upstream:remotename)\t%(upstream:remoteref)",
            &local,
        ];
        let listed = self.check("GitVcsDriver.resolveWorktreeBaseRemote", &args)?;
        let mut lines = listed.stdout.lines().map(|line| line.split('\t'));
        // git also lists the branches below a name.
        let followed =
            lines.find_map(|mut fields| (fields.next() == Some(&local)).then_some(fields));
        let target = match followed {
            Some(mut fields) => {
                let remote = fields.next().unwrap_or_default();
                let branch = fields.next().and_then(|at| at.strip_prefix("refs/heads/"));
                branch.map(|branch| (remote.to_owned(), branch.to_owned()))
            }
            None => split_remote(name, &remotes).map(|(remote, at)| (remote, at.to_owned())),
        };
        let target = target.filter(|(remote, _)| remotes.contains(remote));
        let (remote, branch) = target.unwrap_or_else(|| ("origin".into(), name.to_owned()));
        let is_known = remotes.contains(&remote) && is_branch_name(&branch);
        Ok(is_known.then_some(AtRemote { remote, branch }))
    }

    /// The first remote to look at.
    pub fn primary_remote(&self) -> Result<Option<String>, GitError> {
        let remotes = self.remotes()?;
        let origin = remotes.iter().find(|name| *name == "origin");
        Ok(origin.or(remotes.first()).cloned())
    }

    /// Fetches one branch. `None` when the remote no longer has it.
    pub fn fetch_base(
        &self,
        at: &AtRemote,
        watch: Option<&Watch<'_>>,
    ) -> Result<Option<Start>, GitError> {
        const OPERATION: &str = "GitVcsDriver.fetchRemote";
        let AtRemote { remote, branch } = at;
        let spec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
        let args = ["fetch", "--quiet", "--no-tags", "--", remote, &spec];
        let askpass = askpass();
        let mut env = QUIET.to_vec();
        env.push(("GIT_ASKPASS", &askpass));
        let run = |before: &[&str]| {
            let input = Input {
                timeout: Some(Duration::from_secs(DATA.fetch.minutes * 60)),
                env: &env,
                watch,
                ..Input::default()
            };
            self.run_with(OPERATION, &[before, &args].concat(), input)
        };
        let limit = format!("http.lowSpeedLimit={}", DATA.fetch.slow_bytes);
        let time = format!("http.lowSpeedTime={}", DATA.fetch.slow_seconds);
        let mut done = run(&["-c", &limit, "-c", &time])?;
        if !done.ok() && (is_ref_lock(&done.stderr) || was_dropped(&done.stderr)) {
            // The remote may be slow rather than gone.
            done = run(&[])?;
        }
        if !done.ok() {
            let gone = format!("fatal: couldn't find remote ref refs/heads/{branch}");
            if done.stderr.lines().any(|line| line == gone) {
                return Ok(None);
            }
            let other = format!("git fetch {remote} failed");
            let detail = fetch_detail(&done.stderr).unwrap_or(&other);
            return Err(failed(OPERATION, self.cwd, &args, &done, Some(detail)));
        }
        let base = format!("refs/remotes/{remote}/{branch}");
        let commit = format!("{base}^{{commit}}");
        let found = self.run(
            "GitVcsDriver.fetchWorktreeBaseCommit",
            &["rev-parse", "--verify", "--quiet", &commit],
        )?;
        let from = found.stdout.trim().to_owned();
        Ok(found.ok().then_some(Start { from, base }))
    }

    /// Where a worktree starts when the branch it was to start from is gone.
    pub fn fallback_base(
        &self,
        remote: Option<&str>,
        watch: Option<&Watch<'_>>,
    ) -> Result<Option<Start>, GitError> {
        let same = |name: String| Start {
            from: name.clone(),
            base: name,
        };
        if let Some(remote) = remote
            && let Some(branch) = self.remote_default(remote)?
        {
            let known = format!("refs/remotes/{remote}/{branch}");
            let remote = remote.to_owned();
            match self.fetch_base(&AtRemote { remote, branch }, watch) {
                Ok(Some(start)) => return Ok(Some(start)),
                Err(_) if self.has_commit(&known)? => return Ok(Some(same(known))),
                _ => {}
            }
        }
        if let Some(branch) = self.current_branch()? {
            return Ok(Some(same(branch)));
        }
        Ok(self.has_commit("HEAD")?.then(|| same("HEAD".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revision_is_no_branch_of_a_remote() {
        for name in [
            "HEAD", "-x", "HEAD~1", "@{-1}", ":/text", "a..b", "a b", "a\\b",
        ] {
            assert!(!is_branch_name(name), "{name}");
        }
        for name in ["main", "feature/one", "v1.2", "a@b"] {
            assert!(is_branch_name(name), "{name}");
        }
    }

    #[test]
    fn a_dropped_connection_is_told_from_a_refused_one() {
        assert!(was_dropped(
            "x\nConnection closed by example.invalid port 22\n"
        ));
        assert!(was_dropped("error: RPC failed; curl 56 closed"));
        assert!(!was_dropped(
            "ssh: connect to host x port 22: Connection refused"
        ));
    }
}
