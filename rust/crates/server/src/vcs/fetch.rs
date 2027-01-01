//! The fetch behind a status that is watched: quiet, never asking for a
//! password, and leaving nothing in the repository when it fails.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;

use super::git::{Git, GitError, Input, error, trim};

const OPERATION: &str = "GitVcsDriver.fetchRemoteForStatus";
/// How long a status waits before it goes on with what was fetched before.
const WAIT: Duration = Duration::from_secs(5);
const LIMIT: Duration = Duration::from_secs(5 * 60);
const FRESH: Duration = Duration::from_secs(15);
const HEAD_FRESH: Duration = Duration::from_secs(5 * 60);
const COOLDOWN: Duration = Duration::from_secs(30);
const MAX_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Keeps git and ssh from asking a person who is not there.
pub(super) const QUIET: [(&str, &str); 4] = [
    ("GCM_INTERACTIVE", "never"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

#[derive(Default)]
struct Remote {
    running: bool,
    /// Counts the fetches that ended.
    ended: u64,
    next: Option<Instant>,
    failures: u32,
    head_asked: Option<Instant>,
}

/// What was fetched when, for every remote that a watched branch follows.
#[derive(Default)]
pub struct Fetches {
    remotes: Mutex<HashMap<(String, String), Remote>>,
    done: Condvar,
    /// Counts, by repository, the fetches that moved a ref.
    moved: Mutex<HashMap<String, u64>>,
}

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Fetches {
    /// A number that grows whenever a fetch moves a ref of the repository.
    pub fn revision(&self, common_dir: &str) -> u64 {
        let mut moved = held(&self.moved);
        let next = moved.values().max().map_or(1, |last| last + 1);
        *moved.entry(common_dir.to_owned()).or_insert(next)
    }

    pub fn bump(&self, common_dir: &str) {
        let mut moved = held(&self.moved);
        let next = moved.values().max().map_or(1, |last| last + 1);
        moved.insert(common_dir.to_owned(), next);
    }

    /// Fetches a remote unless that was just done, and waits a little for it.
    pub fn refresh(self: &Arc<Self>, common_dir: &str, remote: &str) {
        let key = (common_dir.to_owned(), remote.to_owned());
        let mut remotes = held(&self.remotes);
        let entry = remotes.entry(key.clone()).or_default();
        if entry.next.is_some_and(|next| Instant::now() < next) {
            return;
        }
        let before = entry.ended;
        if !entry.running {
            entry.running = true;
            let (fetches, key) = (self.clone(), key.clone());
            // Its own thread, as a slow fetch outlasts who asked for it.
            std::thread::spawn(move || fetches.run(&key));
        }
        let deadline = Instant::now() + WAIT;
        while remotes.get(&key).is_some_and(|entry| entry.ended == before) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let waited = self.done.wait_timeout(remotes, left);
            remotes = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn run(&self, key: &(String, String)) {
        let (common_dir, remote) = key;
        let head_due =
            |entry: &Remote| entry.head_asked.is_none_or(|at| at.elapsed() >= HEAD_FRESH);
        let ask_head = held(&self.remotes).get(key).is_some_and(head_due);
        let parent = common_dir
            .strip_suffix("/.git")
            .filter(|parent| !parent.is_empty());
        let git = Git {
            cwd: parent.unwrap_or(common_dir),
            ceiling: None,
        };
        let fetched = fetch(&git, common_dir, remote);
        if !matches!(fetched, Ok((false, _))) {
            self.bump(common_dir);
        }
        if let Ok((_, ssh)) = &fetched
            && ask_head
            && refresh_head(&git, common_dir, remote, ssh).unwrap_or(false)
        {
            self.bump(common_dir);
        }
        let mut remotes = held(&self.remotes);
        let entry = remotes.entry(key.clone()).or_default();
        entry.running = false;
        entry.ended += 1;
        if ask_head {
            entry.head_asked = Some(Instant::now());
        }
        let pause = match &fetched {
            Ok(_) => {
                entry.failures = 0;
                FRESH
            }
            Err(failure) => {
                eprintln!("A background fetch failed: {}", failure.error["detail"]);
                let doubled = COOLDOWN * 2u32.saturating_pow(entry.failures.min(8));
                entry.failures += 1;
                doubled.min(MAX_COOLDOWN)
            }
        };
        entry.next = Some(Instant::now() + pause);
        self.done.notify_all();
    }
}

/// Which ssh to use. The person's own settings count and the repository's do
/// not, as those name a program to run.
fn ssh(git: &Git<'_>, git_dir: &str) -> Result<[(&'static str, String); 2], GitError> {
    const SSH: &str = "GitVcsDriver.statusFetchSshEnv";
    let pattern = r"^(core\.sshcommand|ssh\.variant)$";
    let args = [
        git_dir,
        "config",
        "--includes",
        "--null",
        "--show-scope",
        "--get-regexp",
        pattern,
    ];
    let listed = git.run(SSH, &args)?;
    if !listed.ok() && listed.code != 1 {
        let detail = "Could not read SSH settings for background Git fetch.";
        return Err(error(SSH, git.cwd, detail));
    }
    let fields: Vec<&str> = listed.stdout.split('\0').collect();
    let named = |key: &str| {
        let pairs = fields.chunks_exact(2);
        let own = pairs.filter(|pair| matches!(pair[0], "system" | "global" | "command"));
        let mut values = own.filter_map(|pair| pair[1].split_once('\n'));
        let found = values.rfind(|(name, _)| *name == key);
        found.map(|(_, value)| value.to_owned())
    };
    let inherited = |name: &str| std::env::var(name).ok();
    let command = inherited("GIT_SSH_COMMAND").or_else(|| named("core.sshcommand"));
    let command = command.unwrap_or_else(|| {
        let program = inherited("GIT_SSH").unwrap_or_else(|| "ssh".into());
        let plain = |c: char| c.is_ascii_alphanumeric() || "_./:+-".contains(c);
        match program.chars().all(plain) && !program.is_empty() {
            true => program,
            false => quoted(&program),
        }
    });
    let variant = inherited("GIT_SSH_VARIANT").or_else(|| named("ssh.variant"));
    Ok([
        ("GIT_SSH_COMMAND", command),
        ("GIT_SSH_VARIANT", variant.unwrap_or_else(|| "auto".into())),
    ])
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn environment<'a>(
    ssh: &'a [(&'static str, String); 2],
    askpass: &'a str,
) -> Vec<(&'a str, &'a str)> {
    let mut env = QUIET.to_vec();
    env.push(("GIT_ASKPASS", askpass));
    env.extend(ssh.iter().map(|(name, value)| (*name, value.as_str())));
    env
}

pub(super) fn askpass() -> String {
    match std::env::var("T3CODE_GIT_PRESERVE_ASKPASS").as_deref() {
        Ok("1") => std::env::var("GIT_ASKPASS").unwrap_or_default(),
        _ => String::new(),
    }
}

/// A folder removed again however the fetch ends.
struct Private(String);

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Ssh = [(&'static str, String); 2];

/// Fetches into a folder of its own, from which a hook of ours adopts the
/// objects once git has locked the refs. Tells whether a ref moved.
fn fetch(git: &Git<'_>, common_dir: &str, remote: &str) -> Result<(bool, Ssh), GitError> {
    let unusable = |_| {
        let detail = "Background Git fetch could not use its object directory.";
        let mut failure = error(OPERATION, git.cwd, detail);
        failure.error["command"] = "git fetch".into();
        failure
    };
    let objects = format!("{common_dir}/objects");
    let name = uuid::Uuid::new_v4().simple().to_string();
    // Named like git's own quarantine, so that `git gc` removes a leftover.
    let private = Private(format!("{objects}/tmp_objdir-t3code-{}", &name[..6]));
    std::fs::create_dir(&private.0).map_err(unusable)?;
    let git_dir = format!("--git-dir={common_dir}");
    let ssh = ssh(git, &git_dir)?;
    let alternates = match Path::new(&format!("{objects}/info/alternates")).exists() {
        true => {
            let operation = "GitVcsDriver.fetchRemoteForStatus.alternates";
            git.check(operation, &[&git_dir, "count-objects", "-v"])?
                .stdout
        }
        false => String::new(),
    };
    let list_entry = |path: &str| match path.starts_with('"') {
        true => path.to_owned(),
        false => format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")),
    };
    let alternates: Vec<String> = std::iter::once(objects.as_str())
        .chain(
            alternates
                .lines()
                .filter_map(|line| line.strip_prefix("alternate: ")),
        )
        .map(list_entry)
        .collect();
    let alternates = alternates.join(":");

    let hooks = format!("{}/hooks", private.0);
    let moved = format!("{hooks}/refs-moved");
    std::fs::create_dir(&hooks).map_err(unusable)?;
    let hook = format!("{hooks}/reference-transaction");
    std::fs::write(&hook, adopting_hook(&private.0, &objects, &moved)).map_err(unusable)?;
    let runnable = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&hook, runnable).map_err(unusable)?;

    let askpass = askpass();
    let mut env = environment(&ssh, &askpass);
    env.push(("GIT_OBJECT_DIRECTORY", &private.0));
    env.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alternates));
    let input = Input {
        timeout: Some(LIMIT),
        env: &env,
        ..Input::default()
    };
    let hooks_path = format!("core.hooksPath={hooks}");
    let args = [
        "-c",
        &hooks_path,
        &git_dir,
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--",
        remote,
    ];
    let detail = Some("Background Git fetch exited with a non-zero status.");
    let done = git.check_with(OPERATION, &args, input, detail);
    adopt(&private.0, &objects);
    done?;
    Ok((Path::new(&moved).exists(), ssh))
}

fn adopting_hook(private: &str, objects: &str, moved: &str) -> String {
    let target = quoted(objects);
    [
        "#!/bin/sh",
        "test \"$1\" = prepared || exit 0",
        "read -r _ || exit 0",
        "cat >/dev/null",
        &format!(": > {} || exit 1", quoted(moved)),
        &format!("cd {} || exit 1", quoted(private)),
        // A pack's index goes last, as git reads a pack once it sees that.
        "for f in pack/pack-*.pack pack/pack-*.rev pack/pack-*.promisor [0-9a-f][0-9a-f]/* pack/pack-*.idx; do",
        "  test -f \"$f\" || continue",
        &format!("  test -e {target}/\"$f\" && continue"),
        &format!("  t={target}/\"${{f%/*}}/tmp_t3code_${{f##*/}}\""),
        &format!("  mkdir -p {target}/\"${{f%/*}}\" || exit 1"),
        &format!("  ln \"$f\" {target}/\"$f\" 2>/dev/null || {{ cp \"$f\" \"$t\" && mv \"$t\" {target}/\"$f\"; }} || exit 1"),
        "done",
        "",
    ]
    .join("\n")
}

/// Keeps what a failed fetch finished downloading.
fn adopt(private: &str, objects: &str) {
    let names = |folder: &str| -> Vec<String> {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    };
    let is_object_folder = |name: &String| {
        name == "pack" || (name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    for folder in names(private).into_iter().filter(is_object_folder) {
        let mut files = names(&format!("{private}/{folder}"));
        files.retain(|name| !name.starts_with("tmp_"));
        files.sort_by_key(|name| name.ends_with(".idx"));
        if files.is_empty() || std::fs::create_dir_all(format!("{objects}/{folder}")).is_err() {
            continue;
        }
        for name in files {
            let target = format!("{objects}/{folder}/{name}");
            if !Path::new(&target).exists() {
                let _ = std::fs::rename(format!("{private}/{folder}/{name}"), target);
            }
        }
    }
}

/// Follows a remote that changed its default branch, which a fetch does not.
fn refresh_head(
    git: &Git<'_>,
    common_dir: &str,
    remote: &str,
    ssh: &Ssh,
) -> Result<bool, GitError> {
    const HEAD: &str = "GitVcsDriver.refreshRemoteHead";
    static NAMED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^ref: refs/heads/(.+)\tHEAD$").expect("a valid pattern"));
    static OBJECT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^([0-9a-f]+)\tHEAD$").expect("a valid pattern"));
    let git_dir = format!("--git-dir={common_dir}");
    let key = format!("remote.{remote}.followRemoteHEAD");
    let follow = git.run(HEAD, &[&git_dir, "config", "--get", &key])?;
    let follow = trim(&follow.stdout);
    if matches!(follow, "never" | "warn") || follow.starts_with("warn-if-not-") {
        return Ok(false);
    }
    let before = git.remote_default(remote)?;
    let askpass = askpass();
    let env = environment(ssh, &askpass);
    let asking = || Input {
        timeout: Some(WAIT),
        env: &env,
        ..Input::default()
    };
    let args = [&git_dir, "ls-remote", "--symref", "--", remote, "HEAD"];
    let told = git.run_with(HEAD, &args, asking())?;
    if !told.ok() {
        return Ok(false);
    }
    if let Some(named) = NAMED.captures(&told.stdout) {
        if before.as_deref() == Some(&named[1]) {
            return Ok(false);
        }
        git.run(
            HEAD,
            &[&git_dir, "remote", "set-head", "--", remote, &named[1]],
        )?;
    } else {
        let Some(object) = OBJECT.captures(&told.stdout) else {
            return Ok(false);
        };
        let head = format!("refs/remotes/{remote}/HEAD");
        let here = git.run(HEAD, &[&git_dir, "rev-parse", "--verify", "--quiet", &head])?;
        if before.is_some() && here.ok() && trim(&here.stdout) == &object[1] {
            return Ok(false);
        }
        let args = [&git_dir, "remote", "set-head", "--auto", "--", remote];
        git.run_with(HEAD, &args, asking())?;
    }
    Ok(git.remote_default(remote)? != before)
}
