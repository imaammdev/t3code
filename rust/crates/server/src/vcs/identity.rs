//! Which repository a folder belongs to, told from its git remotes.

use std::collections::HashMap;
use std::hash::Hash;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::compare_names;
use super::git::{Git, Output, execute};
use super::remote::{self, pattern};
use super::source_control::{host_of, is_recognized, recognize};

const MOST: usize = 512;
const FOUND_FOR: Duration = Duration::from_secs(15 * 60);
const MISSING_FOR: Duration = Duration::from_secs(60);
const REMOTE_CONFIG: &str = r"^(remote\..*\.(url|gh-resolved)|include(if\..*)?\.path)$";

/// Git did not answer, so the repository is unknown and not missing.
#[derive(Debug)]
pub struct Unavailable;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Root {
    path: String,
    bare: bool,
}

#[derive(Clone)]
enum Answer {
    Known(Value),
    /// No usable remote, as the config files with this stamp say.
    Nothing(Option<String>),
}

/// Answers that are good for a while.
struct Kept<K, V>(Mutex<HashMap<K, (V, Instant)>>);

impl<K: Hash + Eq + Clone, V: Clone> Kept<K, V> {
    fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    fn get(&self, key: &K) -> Option<V> {
        let kept = self.0.lock().expect("no panics while held");
        let (value, until) = kept.get(key)?;
        (Instant::now() < *until).then(|| value.clone())
    }

    fn keep(&self, key: K, value: V, time: Duration) {
        let mut kept = self.0.lock().expect("no panics while held");
        if kept.len() >= MOST
            && !kept.contains_key(&key)
            && let Some(first) = kept
                .iter()
                .min_by_key(|(_, (_, until))| *until)
                .map(|(key, _)| key.clone())
        {
            kept.remove(&first);
        }
        kept.insert(key, (value, Instant::now() + time));
    }

    fn drop(&self, key: &K) {
        self.0.lock().expect("no panics while held").remove(key);
    }
}

pub struct Resolver {
    roots: Kept<String, Option<Root>>,
    answers: Kept<Root, Answer>,
    shared_config: OnceLock<Option<Vec<PathBuf>>>,
}

impl Default for Resolver {
    fn default() -> Self {
        Self {
            roots: Kept::new(),
            answers: Kept::new(),
            shared_config: OnceLock::new(),
        }
    }
}

fn git(cwd: &str, args: &[&str]) -> Result<Output, Unavailable> {
    let git = Git { cwd, ceiling: None };
    git.run("RepositoryIdentityResolver", args)
        .map_err(|_| Unavailable)
}

/// The repository's folder, or nothing for a folder in none.
fn root_of(cwd: &str) -> Result<Option<Root>, Unavailable> {
    match std::fs::metadata(cwd) {
        Ok(found) if !found.is_dir() => return Ok(None),
        Err(cause) if cause.kind() == ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let top = git(cwd, &["rev-parse", "--show-toplevel"])?;
    if top.ok() {
        let path = top.stdout.strip_suffix('\n').unwrap_or(&top.stdout);
        return Ok((!path.is_empty()).then(|| Root {
            path: path.to_owned(),
            bare: false,
        }));
    }
    for (folder, entry) in [(".", "HEAD"), (".git", ".git")] {
        if std::fs::symlink_metadata(Path::new(cwd).join(entry)).is_err() {
            continue;
        }
        let folder = format!("--git-dir={folder}");
        let args = [
            &folder,
            "rev-parse",
            "--is-bare-repository",
            "--absolute-git-dir",
        ];
        let found = git(cwd, &args)?;
        if !found.ok() {
            continue;
        }
        let (bare, path) = found.stdout.split_once('\n').unwrap_or_default();
        let path = path.strip_suffix('\n').unwrap_or(path);
        // A checkout's own .git folder has remotes and is no project.
        return Ok((bare == "true" && !path.is_empty()).then(|| Root {
            path: path.to_owned(),
            bare: true,
        }));
    }
    Ok(None)
}

/// Changes whenever a file does, or nothing when that cannot be told.
fn stamp(file: &Path) -> Option<String> {
    match std::fs::metadata(file) {
        Ok(found) => {
            let millis = found.mtime() * 1000 + found.mtime_nsec() / 1_000_000;
            let kind = if found.is_file() { "file" } else { "other" };
            Some(format!("{kind}:{millis}:{}:{}", found.size(), found.ino()))
        }
        Err(cause) if cause.kind() == ErrorKind::NotFound => Some("missing".into()),
        Err(_) => None,
    }
}

/// The address the config gives each remote, before `insteadOf` rewrites it.
fn configured(config: &str, empty_clears: bool) -> HashMap<&str, &str> {
    let mut urls = HashMap::new();
    for line in config.split('\n') {
        let Some(found) = pattern!(r"^remote\.([^ ]+)\.url(?: (.*))?$").captures(line) else {
            continue;
        };
        let name = found.get(1).map_or("", |name| name.as_str());
        match found.get(2).map_or("", |url| url.as_str()) {
            "" if empty_clears => {
                urls.remove(name);
            }
            "" => {}
            url => {
                urls.entry(name).or_insert(url);
            }
        }
    }
    urls
}

/// A path on this computer says nothing about which repository it is.
fn is_local(url: &str) -> bool {
    if pattern!("(?i)^file:").is_match(url) {
        return true;
    }
    if pattern!(r"(?i)^[a-z][a-z0-9+.-]*://").is_match(url) {
        return false;
    }
    let slash = url.find(['/', '\\']);
    match url.find(':') {
        _ if pattern!(r"(?i)^[a-z]:[\\/]").is_match(url) => true,
        None => true,
        Some(colon) => slash.is_some_and(|slash| slash < colon),
    }
}

/// Like `github:owner/name`, which the config rewrites to a full address.
fn is_shorthand(url: &str) -> bool {
    !pattern!(r"(?i)^[a-z][a-z0-9+.-]*://").is_match(url)
        && host_of(url).is_some_and(|(_, hostname)| !hostname.contains('.'))
}

/// Where each remote is fetched from, in the order git lists them.
fn fetched(listed: &str, configured: &HashMap<&str, &str>) -> Vec<(String, String)> {
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in listed.lines() {
        let line = pattern!(r"^([^\t]+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$").captures(line);
        let Some(line) = line.filter(|line| &line[3] == "fetch") else {
            continue;
        };
        let (name, url) = (&line[1], &line[2]);
        let url = match configured.get(name) {
            Some(own) if is_recognized(own) && !(is_shorthand(own) && is_recognized(url)) => own,
            _ => url,
        };
        if is_local(url) {
            continue;
        }
        let url = remote::without_credentials(url);
        match remotes.iter_mut().find(|(known, _)| known == name) {
            Some(known) => known.1 = url,
            None => remotes.push((name.to_owned(), url)),
        }
    }
    remotes
}

/// The remote `gh repo set-default` marked, unless it marked several.
fn marked<'a>(
    remotes: &'a [(String, String)],
    config: &str,
) -> Option<(&'a (String, String), String)> {
    let mut marks = config.split('\n').filter_map(|line| {
        let found = pattern!(r"^remote\.(.+)\.gh-resolved\s+(\S+)$").captures(line.trim())?;
        let remote = remotes.iter().find(|(name, _)| *name == found[1])?;
        Some((remote, found[2].to_owned()))
    });
    let first = marks.next()?;
    marks.next().is_none().then_some(first)
}

fn primary<'a>(remotes: &'a [(String, String)], config: &str) -> Option<&'a (String, String)> {
    if let Some((remote, value)) = marked(remotes, config) {
        if value == "base" {
            return Some(remote);
        }
        let host = |url: &str| host_of(url).map(|(host, _)| host);
        let (wanted, path) = (host(&remote.1), value.to_lowercase());
        let named = remotes.iter().find(|(_, url)| {
            let key = remote::normalized(url);
            let named = key.split_once('/').map_or("", |(_, path)| path);
            host(url) == wanted && named == path
        });
        if named.is_some() {
            return named;
        }
    }
    let called = |wanted: &str| remotes.iter().find(|(name, _)| name == wanted);
    called("upstream")
        .or_else(|| called("origin"))
        .or_else(|| remotes.iter().min_by(|a, b| compare_names(&a.0, &b.0)))
}

fn is_public_forge(host: &str) -> bool {
    matches!(
        host.to_lowercase().as_str(),
        "github.com"
            | "gitlab.com"
            | "bitbucket.org"
            | "codeberg.org"
            | "git.cafe"
            | "source.tanstack.com"
            | "origin.cursor.com"
    )
}

/// The address with the host that SSH's own config gives an alias.
fn behind_alias(url: &str) -> String {
    let parts =
        pattern!(r"(?s)^((?:ssh://)?)((?:[^-@/:][^@/:]*@)?)([A-Za-z0-9][A-Za-z0-9._-]*)([:/].*)$")
            .captures(url.trim())
            .filter(|_| remote::is_ssh(url));
    let Some(parts) = parts.filter(|parts| !is_public_forge(&parts[3])) else {
        return url.to_owned();
    };
    let (user, host) = (&parts[2], &parts[3]);
    // Prints the settings SSH would use and connects to nothing.
    let mut ssh = Command::new("ssh");
    ssh.args(["-G", &format!("{user}{host}")]);
    let said = execute(&mut ssh, None, Duration::from_secs(5), Some(64_000));
    let real = said.ok().filter(Output::ok).and_then(|said| {
        let named = |line: &str| line.strip_prefix("hostname ").map(str::to_owned);
        let name = said.stdout.lines().find_map(named)?;
        Some(name.trim().to_lowercase())
    });
    match real {
        Some(name)
            if pattern!(r"^[a-z0-9][a-z0-9.-]*$").is_match(&name)
                && !pattern!(r"^[\d.]+$").is_match(&name)
                && name != host.to_lowercase()
                && (!host.contains('.') || is_public_forge(&name)) =>
        {
            format!("{}{user}{name}{}", &parts[1], &parts[4])
        }
        _ => url.to_owned(),
    }
}

/// The identity as clients read it.
fn describe(
    root: &str,
    (name, url): &(String, String),
    key_url: &str,
    origin: Option<(&str, &str)>,
) -> Value {
    let key = remote::key(key_url);
    let path = remote::display_path(&key, url);
    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let mut identity = Map::new();
    let mut put = |field: &str, value: Value| identity.insert(field.to_owned(), value);
    put("canonicalKey", key.as_str().into());
    put(
        "locator",
        json!({ "source": "git-remote", "remoteName": name, "remoteUrl": url }),
    );
    put("rootPath", root.into());
    if !path.is_empty() {
        put("displayName", path.as_str().into());
    }
    let provider = recognize(url);
    if let Some(provider) = &provider {
        put("provider", provider["kind"].clone());
    }
    if let (Some(owner), Some(name)) = (segments.first(), segments.last()) {
        put("owner", (*owner).into());
        put("name", (*name).into());
    }
    if let Some((origin, origin_key)) = origin {
        let origin_key = remote::key(origin_key);
        if origin_key != key {
            let path = remote::display_path(&origin_key, origin);
            let mut origin = json!({ "canonicalKey": origin_key, "remoteUrl": origin });
            if !path.is_empty() {
                origin["displayName"] = path.into();
            }
            put("origin", origin);
        }
    }
    if provider.is_some_and(|provider| provider["kind"] == "cursor-origin")
        && let Some((_, repository)) = key.split_once('/')
    {
        let web = format!("https://cursor.com/codebase/{repository}");
        put("webUrl", web.into());
    }
    identity.into()
}

pub fn git_is_at_least(version: &str, minor: u32) -> bool {
    pattern!(r"^git version (\d+)\.(\d+)")
        .captures(version)
        .is_some_and(|found| {
            let number = |index: usize| found[index].parse::<u32>().unwrap_or(0);
            number(1) > 2 || (number(1) == 2 && number(2) >= minor)
        })
}

impl Resolver {
    /// The repository of a folder, or nothing where it has none that a remote names.
    pub fn resolve(&self, cwd: &str, refresh: bool) -> Result<Option<Value>, Unavailable> {
        let key = cwd.to_owned();
        if refresh {
            self.roots.drop(&key);
        }
        let root = match self.roots.get(&key) {
            Some(root) => root,
            None => {
                let root = root_of(cwd)?;
                let time = if root.is_some() {
                    FOUND_FOR
                } else {
                    MISSING_FOR
                };
                self.roots.keep(key, root.clone(), time);
                root
            }
        };
        let Some(root) = root else {
            return Ok(None);
        };
        match self.answers.get(&root).filter(|_| !refresh) {
            Some(Answer::Known(identity)) => return Ok(Some(identity)),
            Some(Answer::Nothing(None)) => return Ok(None),
            Some(Answer::Nothing(stamp)) if stamp == self.config_stamp(&root) => return Ok(None),
            _ => {}
        }
        // Before git reads the files, so that a write meanwhile is noticed.
        let stamp = self.config_stamp(&root);
        let answer = read(&root, stamp)?;
        let time = match &answer {
            Answer::Nothing(None) => MISSING_FOR,
            _ => FOUND_FOR,
        };
        self.answers.keep(root, answer.clone(), time);
        Ok(match answer {
            Answer::Known(identity) => Some(identity),
            Answer::Nothing(_) => None,
        })
    }

    /// The config files every repository reads, where git can name them.
    fn shared_config(&self) -> Option<&Vec<PathBuf>> {
        let named = |name: &str| {
            let found = git("/", &["var", name]).ok()?;
            let files = found.stdout.lines().filter(|line| !line.is_empty());
            matches!(found.code, 0 | 1).then(|| files.map(PathBuf::from).collect::<Vec<_>>())
        };
        let read = || {
            let mut files = named("GIT_CONFIG_GLOBAL")?;
            files.extend(named("GIT_CONFIG_SYSTEM")?);
            files.iter().all(|file| file.is_absolute()).then_some(files)
        };
        self.shared_config.get_or_init(read).as_ref()
    }

    fn config_stamp(&self, root: &Root) -> Option<String> {
        let folder = match root.bare {
            true => PathBuf::from(&root.path),
            false => Path::new(&root.path).join(".git"),
        };
        let own = stamp(&folder.join("config")).filter(|own| own.starts_with("file:"))?;
        let mut stamps = vec![own, stamp(&folder.join("config.worktree"))?];
        for file in self.shared_config()? {
            stamps.push(stamp(file)?);
        }
        Some(stamps.join("|"))
    }
}

fn read(root: &Root, stamp: Option<String>) -> Result<Answer, Unavailable> {
    let run = |args: &[&str]| {
        let mut all = if root.bare {
            vec!["--git-dir=."]
        } else {
            Vec::new()
        };
        all.extend(args);
        git(&root.path, &all)
    };
    let listed = run(&["remote", "-v"])?;
    if !listed.ok() {
        return Ok(Answer::Nothing(None));
    }
    let config = run(&["config", "--get-regexp", REMOTE_CONFIG]);
    // Exits 1 when nothing matches.
    let is_read = config
        .as_ref()
        .is_ok_and(|config| matches!(config.code, 0 | 1));
    let config = config
        .ok()
        .filter(Output::ok)
        .map(|config| config.stdout)
        .unwrap_or_default();
    let has = |pattern: &regex::Regex| config.split('\n').any(|line| pattern.is_match(line));
    let empty_clears = has(pattern!(r"^remote\.[^ ]+\.url ?$"))
        && run(&["version"]).is_ok_and(|version| git_is_at_least(&version.stdout, 46));
    let remotes = fetched(&listed.stdout, &configured(&config, empty_clears));
    let Some(remote) = primary(&remotes, &config) else {
        // The stamp does not cover a file that an include reads.
        let covered = is_read && !has(pattern!(r"^include(?:if\..*)?\.path(?: |$)"));
        return Ok(Answer::Nothing(stamp.filter(|_| covered)));
    };
    let origin = remotes.iter().find(|(name, _)| name == "origin");
    let key_url = behind_alias(&remote.1);
    let origin_key = match origin {
        Some((_, url)) if *url != remote.1 => behind_alias(url),
        _ => key_url.clone(),
    };
    let origin = origin.map(|(_, url)| (url.as_str(), origin_key.as_str()));
    Ok(Answer::Known(describe(
        &root.path, remote, &key_url, origin,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_make_the_identity_the_original_makes_of_them() {
        let cases: Value = serde_json::from_str(contract::GIT_CASES_JSON).unwrap();
        let cases = cases["identities"].as_array().unwrap();
        assert!(cases.len() > 100);
        for case in cases {
            let text = |field: &str| case[field].as_str().unwrap();
            let config = text("config");
            let own = configured(config, case["emptyClears"] == true);
            let remotes = fetched(text("stdout"), &own);
            let origin = remotes.iter().find(|(name, _)| name == "origin");
            let found = primary(&remotes, config).map_or(Value::Null, |remote| {
                let origin = origin.map(|(_, url)| (url.as_str(), url.as_str()));
                describe("/repo", remote, &remote.1, origin)
            });
            assert_eq!(found.to_string(), case["identity"].to_string(), "{case}");
        }
    }
}
