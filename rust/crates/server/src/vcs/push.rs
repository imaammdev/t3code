//! Pushes the checked-out branch to where it belongs.

use std::time::Duration;

use serde_json::{Value, json};

use super::git::{Git, GitError, Input, error, trim};
use super::refs::split_remote;
use super::watched::Heard;

const PUSH: &str = "GitVcsDriver.pushCurrentBranch";
const REMOTE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// What a branch follows, by the remote's name (`.` for a local branch).
struct Upstream {
    remote: String,
    branch: String,
    reference: String,
}

struct Destination {
    remote: String,
    branch: String,
    /// Not only an update of the branch already followed.
    publishes: bool,
    upstream: Option<Upstream>,
    /// Set when the branch is pushed to another remote than it is pulled from.
    push_remote: Option<String>,
}

/// How the checked-out branch stands to what it follows.
pub struct Standing {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub is_default: bool,
    ahead: u64,
    behind: u64,
}

/// Whether a branch and what it follows are the same branch, as `origin/x` is
/// for a remote's `x`.
fn is_alias(branch: &str, upstream: &str, reference: &str) -> bool {
    branch == upstream
        || (branch.ends_with(&format!("/{upstream}")) && reference.ends_with(&format!("/{branch}")))
}

fn published_name(branch: &str, remote: &str) -> String {
    let inside = branch.strip_prefix(&format!("{remote}/"));
    let inside = inside.filter(|name| !name.is_empty());
    inside.unwrap_or(branch).to_owned()
}

impl Git<'_> {
    fn followed(&self, branch: &str) -> Option<String> {
        let args = [
            "rev-parse",
            "--symbolic-full-name",
            &format!("{branch}@{{upstream}}"),
        ];
        let found = self
            .run("GitVcsDriver.resolveCurrentUpstream", &args)
            .ok()?;
        let full = trim(&found.stdout);
        let short = full
            .strip_prefix("refs/remotes/")
            .or_else(|| full.strip_prefix("refs/heads/"));
        short
            .filter(|short| found.ok() && !short.is_empty())
            .map(str::to_owned)
    }

    /// Reads where the checkout stands. A push must know how far apart the two
    /// are; anyone else takes 0 for an answer git does not give.
    pub fn standing(&self, for_push: bool) -> Result<Standing, GitError> {
        const OPERATION: &str = "GitVcsDriver.statusDetailsRemote.divergence";
        let branch = self.current_branch()?;
        let upstream = branch.as_deref().and_then(|branch| self.followed(branch));
        let (mut ahead, mut behind) = (0, 0);
        match (&branch, &upstream) {
            (Some(branch), Some(upstream)) if for_push => {
                let range = format!("refs/heads/{branch}...{branch}@{{upstream}}");
                let args = ["rev-list", "--left-right", "--count", &range];
                let counted = self.run(OPERATION, &args)?;
                let mut counts = counted.stdout.split_whitespace().map(str::parse::<u64>);
                let (Some(Ok(left)), Some(Ok(right)), true) =
                    (counts.next(), counts.next(), counted.ok())
                else {
                    let detail = format!("Could not compare {branch} with {upstream}.");
                    return Err(super::git::refused(
                        OPERATION,
                        self.cwd,
                        &args[..3],
                        &counted,
                        &detail,
                    ));
                };
                (ahead, behind) = (left, right);
            }
            (Some(branch), None) if for_push => {
                ahead = super::live::ahead_of_base(self, branch, &format!("refs/heads/{branch}"));
            }
            _ => {}
        }
        let remotes = self.remotes().unwrap_or_default();
        let default = self.default_branch(&remotes).unwrap_or(None);
        let is_default = branch.as_deref().is_some_and(|name| match &default {
            Some(default) => name == default,
            None => matches!(name, "main" | "master"),
        });
        Ok(Standing {
            branch,
            upstream,
            is_default,
            ahead,
            behind,
        })
    }

    fn set_push_remote(&self, branch: &str) -> Result<Option<String>, GitError> {
        match self.config(&format!("branch.{branch}.pushRemote"))? {
            None => self.config("remote.pushDefault"),
            set => Ok(set),
        }
    }

    fn push_remote(&self, branch: &str, own: Option<&str>) -> Result<Option<String>, GitError> {
        if let Some(set) = self.set_push_remote(branch)? {
            return Ok(Some(set));
        }
        if let Some(own) = own {
            return Ok(Some(own.to_owned()));
        }
        let remotes = self.remotes().unwrap_or_default();
        let origin = remotes.iter().find(|name| *name == "origin");
        Ok(origin.or(remotes.first()).cloned())
    }

    fn destination(&self, branch: &str, follows: bool) -> Result<Option<Destination>, GitError> {
        let configured = self.config(&format!("branch.{branch}.remote"))?;
        if !follows {
            // The config of a deleted upstream stays. It names this branch's
            // own remote branch, or else the base it was cut from.
            let merge = self.config(&format!("branch.{branch}.merge"))?;
            let merge = merge
                .as_deref()
                .and_then(|name| name.strip_prefix("refs/heads/"));
            let gone = match (merge, configured.as_deref().filter(|name| *name != ".")) {
                (Some(merge), Some(remote)) if !merge.is_empty() => Some(Upstream {
                    remote: remote.to_owned(),
                    branch: merge.to_owned(),
                    reference: format!("{remote}/{merge}"),
                }),
                _ => None,
            };
            let (own, base) = match gone {
                Some(gone) if is_alias(branch, &gone.branch, &gone.reference) => (Some(gone), None),
                gone => (None, gone),
            };
            let remote = self.push_remote(branch, own.as_ref().map(|own| own.remote.as_str()))?;
            return Ok(remote.map(|remote| Destination {
                branch: match (own, configured.as_deref()) {
                    (Some(own), _) => own.branch,
                    (None, Some(".")) => branch.to_owned(),
                    _ => published_name(branch, &remote),
                },
                remote,
                publishes: true,
                upstream: base,
                push_remote: None,
            }));
        }
        let Some(followed) = self.followed(branch) else {
            return Ok(None);
        };
        if configured.as_deref() == Some(".") {
            // A local upstream is a base, so the branch goes by its own name.
            let remote = self.push_remote(branch, None).unwrap_or(None);
            return Ok(remote.map(|remote| Destination {
                remote,
                branch: branch.to_owned(),
                publishes: true,
                upstream: Some(Upstream {
                    remote: ".".into(),
                    branch: followed.clone(),
                    reference: followed,
                }),
                push_remote: None,
            }));
        }
        let remotes = self.remotes().unwrap_or_default();
        let split = split_remote(&followed, &remotes)
            .or_else(|| {
                let (remote, name) = followed.split_once('/')?;
                Some((remote.to_owned(), name))
            })
            .filter(|(remote, name)| !remote.is_empty() && !name.is_empty());
        let Some((remote, name)) = split else {
            return Ok(None);
        };
        let upstream = Upstream {
            remote,
            branch: name.to_owned(),
            reference: followed.clone(),
        };
        if is_alias(branch, &upstream.branch, &upstream.reference) {
            let push_remote = self.set_push_remote(branch).unwrap_or(None);
            let push_remote = push_remote.filter(|remote| *remote != upstream.remote);
            return Ok(Some(Destination {
                remote: push_remote
                    .clone()
                    .unwrap_or_else(|| upstream.remote.clone()),
                branch: upstream.branch.clone(),
                publishes: false,
                upstream: Some(upstream),
                push_remote,
            }));
        }
        let remote = self.push_remote(branch, None).unwrap_or(None);
        let remote = remote.unwrap_or_else(|| upstream.remote.clone());
        Ok(Some(Destination {
            branch: published_name(branch, &remote),
            remote,
            publishes: true,
            upstream: Some(upstream),
            push_remote: None,
        }))
    }

    /// Whether a fetch and a push reach the same place, so that what was
    /// fetched tells what is there.
    fn pushes_where_it_fetches(&self, remote: &str) -> bool {
        let ask = |operation: &str, more: &[&str]| {
            let mut args = vec!["remote", "get-url"];
            args.extend(more);
            args.extend(["--", remote]);
            let operation = format!("GitVcsDriver.pushesOnlyToFetchUrl.{operation}");
            Some(self.check(&operation, &args).ok()?.stdout)
        };
        let fetched = ask("fetchUrl", &[]);
        let one = fetched
            .as_ref()
            .and_then(|url| url.strip_suffix('\n'))
            .is_some_and(|url| !url.contains('\n'));
        one && fetched == ask("pushUrls", &["--push", "--all"])
    }

    /// Whether the remote itself says that it has no such branch.
    fn is_gone(&self, remote: &str, branch: &str) -> bool {
        let reference = format!("refs/heads/{branch}");
        let args = [
            "ls-remote",
            "--exit-code",
            "--heads",
            "--",
            remote,
            &reference,
        ];
        let input = Input {
            timeout: Some(REMOTE_TIMEOUT),
            ..Input::default()
        };
        let asked = self.run_with(&format!("{PUSH}.remoteBranchGone"), &args, input);
        asked.is_ok_and(|found| {
            let suffix = format!("\t{reference}");
            let listed = || found.stdout.split('\n').any(|line| line.ends_with(&suffix));
            found.code == 2 || (found.ok() && !listed())
        })
    }

    fn holds(&self, reference: &str, head: &str) -> bool {
        let reference = format!("refs/remotes/{reference}");
        let args = ["merge-base", "--is-ancestor", head, &reference];
        self.is(&format!("{PUSH}.publishContainsHead"), &args)
            .unwrap_or(false)
    }

    fn fetch_branch(&self, remote: &str, branch: &str) -> bool {
        let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
        let args = ["fetch", "--quiet", "--no-tags", "--", remote, &refspec];
        let input = Input {
            timeout: Some(REMOTE_TIMEOUT),
            ..Input::default()
        };
        self.run_with("GitVcsDriver.fetchRemoteTrackingBranch", &args, input)
            .is_ok_and(|found| found.ok())
    }

    /// Follows a branch from now on, as `push -u` does.
    fn follow_pushed(&self, branch: &str, remote: &str, published: &str) -> bool {
        let set = |name: &str, value: &str| {
            let key = format!("branch.{branch}.{name}");
            self.write_config("GitVcsDriver.writeConfigValue", &["config", &key, value])
        };
        let follow = || -> Result<(), GitError> {
            // Without a remote git ignores the merge ref, so it goes first.
            set("merge", &format!("refs/heads/{published}"))?;
            set("remote", remote)?;
            let rebases = self.config("branch.autoSetupRebase")?;
            if matches!(rebases.as_deref(), Some("always" | "remote")) {
                set("rebase", "true")?;
            }
            Ok(())
        };
        follow()
            .inspect_err(|error| {
                eprintln!(
                    "{branch} was pushed but follows nothing: {}",
                    error.error["detail"]
                )
            })
            .is_ok()
    }

    /// Keeps what the branch was compared with, which it stops following.
    fn keep_base(&self, branch: &str, upstream: &Upstream) -> Result<(), GitError> {
        let key = |name: &str| format!("branch.{branch}.{name}");
        if self.config(&key("t3-merge-base"))?.is_some()
            || self.config(&key("gh-merge-base"))?.is_some()
        {
            return Ok(());
        }
        let set = |name: &str, value: &str| {
            let args = ["config", &key(name), value];
            self.write_config("GitVcsDriver.writeConfigValue", &args)
        };
        set("t3-merge-base", &upstream.branch)?;
        if self.config(&key("t3-merge-base-ref"))?.is_none() {
            let reference = match upstream.remote.as_str() {
                "." => format!("refs/heads/{}", upstream.branch),
                _ => format!("refs/remotes/{}", upstream.reference),
            };
            set("t3-merge-base-ref", &reference)?;
        }
        Ok(())
    }

    /// Pushes the branch, unless its remote has everything already.
    pub fn push(
        &self,
        fallback: Option<&str>,
        expected: Option<&str>,
        heard: &mut dyn FnMut(Heard<'_>) -> bool,
    ) -> Result<Value, GitError> {
        let refuse = |detail: &str| {
            let mut refused = error(PUSH, self.cwd, detail);
            refused.error["argumentCount"] = 1.into();
            Err(refused)
        };
        let standing = self.standing(true)?;
        if let Some(expected) = expected
            && standing.branch.as_deref() != Some(expected)
        {
            return refuse(&format!(
                "{expected} is no longer checked out at {}. Nothing was pushed.",
                self.cwd
            ));
        }
        let Some(branch) = standing.branch.as_deref().or(fallback) else {
            return refuse("Cannot push from detached HEAD.");
        };
        // Pushed by name, so that a checkout meanwhile sends no other branch.
        let source = match &standing.branch {
            Some(branch) => format!("refs/heads/{branch}"),
            None => "HEAD".into(),
        };
        let follows = standing.upstream.is_some();
        let destination = self.destination(branch, follows)?;
        if standing.ahead == 0 && standing.behind == 0 {
            let has_all = |destination: &Destination| {
                self.pushes_where_it_fetches(&destination.remote)
                    && !self.is_gone(&destination.remote, &destination.branch)
            };
            let mut answer = json!({ "status": "skipped_up_to_date", "branch": branch });
            match &destination {
                Some(Destination {
                    remote,
                    branch: name,
                    push_remote: Some(push_remote),
                    ..
                }) if follows => {
                    let reference = format!("{remote}/{name}");
                    if self.pushes_where_it_fetches(remote)
                        && self.fetch_branch(remote, name)
                        && self.holds(&reference, &source)
                    {
                        answer["upstreamBranch"] = reference.into();
                        answer["pushRemote"] = push_remote.as_str().into();
                        return Ok(answer);
                    }
                }
                destination if follows => {
                    let is_up_to_date = destination.as_ref().is_none_or(|destination| {
                        let upstream = destination.upstream.as_ref();
                        upstream.is_none_or(|upstream| upstream.remote != ".")
                            && self.pushes_where_it_fetches(&destination.remote)
                            && (destination.publishes
                                || !self.is_gone(&destination.remote, &destination.branch))
                    });
                    if is_up_to_date {
                        if let Some(upstream) = &standing.upstream {
                            answer["upstreamBranch"] = upstream.as_str().into();
                        }
                        return Ok(answer);
                    }
                }
                destination => {
                    let base = self.base_of(branch, false).unwrap_or(None);
                    let is_up_to_date = base.is_some()
                        && destination.as_ref().is_none_or(|to| {
                            let reference = format!("{}/{}", to.remote, to.branch);
                            self.holds(&reference, &source) && has_all(to)
                        });
                    if is_up_to_date {
                        return Ok(answer);
                    }
                }
            }
        }
        let is_local = self.config(&format!("branch.{branch}.remote"))?.as_deref() == Some(".");
        let mut answer = json!({ "status": "pushed", "branch": branch });
        let Some(to) = destination else {
            if !follows || is_local {
                return refuse(
                    "Cannot push because no git remote is configured for this repository.",
                );
            }
            if let Some(expected) = expected {
                // A plain push sends whatever is checked out by then.
                return refuse(&format!(
                    "Could not resolve where to push {expected}. Nothing was pushed."
                ));
            }
            self.watched(&format!("{PUSH}.push"), &["push"], None, None, heard)?;
            if let Some(upstream) = &standing.upstream {
                answer["upstreamBranch"] = upstream.as_str().into();
            }
            answer["setUpstream"] = false.into();
            return Ok(answer);
        };
        let refspec = format!("{source}:refs/heads/{}", to.branch);
        let args = ["push", "--", &to.remote, &refspec];
        if to.publishes {
            if let Some(upstream) = &to.upstream {
                self.keep_base(branch, upstream)?;
            }
            let operation = match &to.upstream {
                Some(_) => "pushOwnBranch",
                None => "pushWithUpstream",
            };
            self.watched(&format!("{PUSH}.{operation}"), &args, None, None, heard)?;
            answer["upstreamBranch"] = format!("{}/{}", to.remote, to.branch).into();
            answer["setUpstream"] = self.follow_pushed(branch, &to.remote, &to.branch).into();
            return Ok(answer);
        }
        self.watched(&format!("{PUSH}.pushUpstream"), &args, None, None, heard)?;
        match (&to.push_remote, &to.upstream) {
            (Some(remote), _) => {
                answer["upstreamBranch"] = format!("{}/{}", to.remote, to.branch).into();
                answer["pushRemote"] = remote.as_str().into();
            }
            (None, Some(upstream)) => {
                answer["upstreamBranch"] = upstream.reference.as_str().into();
            }
            (None, None) => {}
        }
        answer["setUpstream"] = false.into();
        Ok(answer)
    }
}
