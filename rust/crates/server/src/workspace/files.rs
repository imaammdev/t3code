//! Looking through folders: what the folder picker and the file tree show.

use std::collections::HashSet;
use std::fs::{FileType, symlink_metadata};
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use wire_rpc::{Failure, UnaryResult};

use super::limit;
use crate::paths::{self, is_network, is_within, node_error, resolve, within_root};
use crate::vcs::compare_names_with_numbers;
use crate::vcs::git::{Git, HARDENED, Input, Output};

const HEAD_BYTES: u64 = 512;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

type Cause = (&'static str, String, Option<Value>);

fn cause((name, message, inner): Cause) -> Value {
    match inner {
        Some(inner) => json!({ "name": name, "message": message, "cause": inner }),
        None => json!({ "name": name, "message": message }),
    }
}

/// The names in a folder with what each is, in the order Node lists them.
fn children(folder: &str) -> std::io::Result<Vec<(String, FileType)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        found.push((entry.file_name(), entry.file_type()?));
    }
    found.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let text = |(name, kind): (std::ffi::OsString, _)| (name.to_string_lossy().into_owned(), kind);
    Ok(found.into_iter().map(text).collect())
}

/// `filesystem.browse`: the folders whose path starts with what was typed.
pub fn browse(sent: &Value) -> UnaryResult {
    let partial = sent["partialPath"].as_str().unwrap_or_default();
    let cwd = sent["cwd"].as_str();
    let from = cwd.map(|cwd| format!(" from '{cwd}'")).unwrap_or_default();
    let refused = |failure: &str, details: Value, why: Cause| {
        let mut error = Map::new();
        error.insert("_tag".into(), "FilesystemBrowseError".into());
        error.insert("partialPath".into(), partial.into());
        if let Some(cwd) = cwd {
            error.insert("cwd".into(), cwd.into());
        }
        error.insert("failure".into(), failure.into());
        error.extend(details.as_object().cloned().unwrap_or_default());
        let message = format!("Failed to browse filesystem path '{partial}'{from}.");
        error.insert("message".into(), message.into());
        error.insert("cause".into(), cause(why));
        Failure::Fail(error.into())
    };

    static WINDOWS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:\\\\|[a-zA-Z]:(?:[/\\]|$))").expect("a valid pattern"));
    if WINDOWS.is_match(partial) {
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            other => other,
        };
        let message = format!(
            "Windows-style workspace path '{partial}' is not supported on '{platform}'{from}."
        );
        return Err(refused(
            "windows_path_unsupported",
            json!({ "platform": platform }),
            ("WorkspaceEntriesWindowsPathUnsupportedError", message, None),
        ));
    }
    let relative = matches!(partial, "." | "..")
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|start| partial.starts_with(start));
    let target = match (relative, cwd) {
        (true, None) => {
            let message = format!(
                "A current project is required to browse relative workspace path '{partial}'."
            );
            return Err(refused(
                "current_project_required",
                Value::Null,
                ("WorkspaceEntriesCurrentProjectRequiredError", message, None),
            ));
        }
        (true, Some(cwd)) => resolve(&paths::expand_home(cwd), partial),
        (false, _) => resolve(&paths::expand_home(partial), ""),
    };
    let whole = partial.ends_with(['/', '\\']) || partial == "~";
    let (parent, prefix) = match target.rsplit_once('/') {
        Some((parent, name)) if !whole => (
            if parent.is_empty() { "/" } else { parent },
            name.to_owned(),
        ),
        _ => (target.as_str(), String::new()),
    };
    let found = match children(parent) {
        Ok(found) => found,
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Vec::new(),
        Err(error) => {
            let mut details = json!({ "parentPath": parent });
            if error.kind() == ErrorKind::NotFound {
                details["pathMissing"] = true.into();
            }
            let message = format!(
                "Failed to read workspace directory '{parent}' while browsing '{partial}'{from}."
            );
            let inner =
                json!({ "name": "Error", "message": node_error(&error, "scandir", Some(parent)) });
            return Err(refused(
                "read_directory_failed",
                details,
                ("WorkspaceEntriesReadDirectoryError", message, Some(inner)),
            ));
        }
    };
    let hidden = whole || prefix.starts_with('.');
    let start = prefix.to_lowercase();
    let mut entries: Vec<(String, String)> = found
        .into_iter()
        .filter(|(name, kind)| {
            (kind.is_dir() || kind.is_symlink())
                && name.to_lowercase().starts_with(&start)
                && (hidden || !name.starts_with('.'))
                // A project's folder is trimmed when it is read back.
                && name.trim_end() == name
        })
        .map(|(name, kind)| (resolve(parent, &name), name, kind))
        .filter(|(path, _, kind)| kind.is_dir() || Path::new(path).is_dir())
        .map(|(path, name, _)| (name, path))
        .collect();
    entries.sort_by(|a, b| compare_names_with_numbers(&a.0, &b.0));
    let entries: Vec<Value> = entries
        .into_iter()
        .map(|(name, path)| json!({ "name": name, "fullPath": path }))
        .collect();
    Ok(json!({ "parentPath": parent, "entries": entries }))
}

/// What a script's first line says runs it.
fn interpreter_type(header: &str) -> Option<&'static str> {
    static SHEBANG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)^#![ \t]*([^ \t]+)(.*)").expect("a valid pattern"));
    static WORDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?:[^\s"']+|"[^"]*"|'[^']*')+"#).expect("a valid pattern"));
    static SPLIT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:-S|--split-string=)(.+)$").expect("a valid pattern"));
    static WITH_VALUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:-[iv0]*[uaCP]|--argv0|--unset|--chdir)$").expect("a valid pattern")
    });
    static TYPES: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
        let pattern = |text: &str| Regex::new(text).expect("a valid pattern");
        [
            (pattern(r"(?-u:\b)python[0-9.]*(?-u:\b)"), "text/x-python"),
            (
                pattern(r"(?-u:\b)(?:node|nodejs)(?-u:\b)"),
                "text/javascript",
            ),
            (pattern(r"(?-u:\b)ruby[0-9.]*(?-u:\b)"), "text/x-ruby"),
            (
                pattern(r"(?-u:\b)(?:sh|bash|zsh|fish)(?-u:\b)|^(?:ash|dash|ksh(?:88|93)?|mksh)$"),
                "text/x-shellscript",
            ),
        ]
    });
    let line = header.split('\n').next().unwrap_or_default();
    let line = match header.contains('\n') {
        true => line.strip_suffix('\r').unwrap_or(line),
        false => line,
    };
    let shebang = SHEBANG.captures(line)?;
    let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
    let mut interpreter = name(&shebang[1]);
    if interpreter == "env" {
        // `env` runs its first word that is neither an option nor `NAME=value`.
        let mut words: Vec<String> = WORDS
            .find_iter(&shebang[2])
            .map(|word| word.as_str().replace(['"', '\''], ""))
            .collect();
        let mut index = 0;
        while index < words.len() {
            let word = words[index].clone();
            if let Some(split) = SPLIT.captures(&word) {
                words[index] = split[1].to_owned();
            } else if word.starts_with('-') || word.contains('=') {
                index += if WITH_VALUE.is_match(&word) { 2 } else { 1 };
            } else {
                break;
            }
        }
        interpreter = name(words.get(index).map_or("", String::as_str));
    }
    let found = TYPES
        .iter()
        .find(|(pattern, _)| pattern.is_match(&interpreter));
    found.map(|(_, kind)| *kind)
}

/// A file's type from its first bytes, for one whose name does not say.
fn header_type(bytes: &[u8]) -> Option<&'static str> {
    let signatures: [(&[u8], &str); 8] = [
        (
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            "image/png",
        ),
        (&[0xff, 0xd8, 0xff], "image/jpeg"),
        (b"GIF87a", "image/gif"),
        (b"GIF89a", "image/gif"),
        (b"PK\x03\x04", "application/zip"),
        (b"PK\x05\x06", "application/zip"),
        (b"%PDF-", "application/pdf"),
        (b"SQLite format 3\0", "application/vnd.sqlite3"),
    ];
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    let signed = signatures
        .iter()
        .find(|(start, _)| bytes.starts_with(start));
    signed
        .map(|(_, kind)| *kind)
        .or_else(|| interpreter_type(&String::from_utf8_lossy(bytes)))
}

/// `filesystem.getMetadata`: what each path is, or null for one that is not there.
pub fn metadata(state_dir: &Path, sent: &Value) -> Value {
    let about = |path: &str| -> Option<Value> {
        let path = paths::expand_home(path);
        if !path.starts_with('/') || is_network(&path) {
            return None;
        }
        let found = std::fs::metadata(&path).ok()?;
        if paths::is_server_internal(state_dir, &path) {
            return None;
        }
        if found.is_dir() {
            return Some(json!({ "kind": "directory" }));
        }
        if !found.is_file() {
            return Some(json!({ "kind": "other" }));
        }
        let mut entry = json!({ "kind": "file", "byteLength": found.len() });
        if Path::new(&path).extension().is_none() && found.len() > 0 {
            let mut head = Vec::new();
            let read = std::fs::File::open(&path)
                .and_then(|file| file.take(HEAD_BYTES).read_to_end(&mut head));
            if let (Ok(_), Some(kind)) = (read, header_type(&head)) {
                entry["mimeType"] = kind.into();
            }
        }
        Some(entry)
    };
    let paths = sent["paths"].as_array().into_iter().flatten();
    let entries: Vec<Value> = paths
        .map(|path| about(path.as_str().unwrap_or_default()).into())
        .collect();
    json!({ "entries": entries })
}

fn list_error(cwd: &str, failure: &str, details: Value, why: Cause) -> Failure {
    let mut error = Map::new();
    error.insert("_tag".into(), "ProjectListEntriesError".into());
    error.insert("cwd".into(), cwd.into());
    error.insert("failure".into(), failure.into());
    error.extend(details.as_object().cloned().unwrap_or_default());
    let message = format!("Failed to list workspace entries in '{cwd}'.");
    error.insert("message".into(), message.into());
    error.insert("cause".into(), cause(why));
    Failure::Fail(error.into())
}

/// A project's folder in full, if it is one.
fn root_of(cwd: &str) -> Result<String, Failure> {
    let root = resolve(&paths::expand_home(cwd.trim()), "");
    let normalized = json!({ "normalizedCwd": root });
    match std::fs::metadata(&root) {
        Ok(found) if found.is_dir() => Ok(root),
        Ok(_) => {
            let message = format!("Workspace root is not a directory: {root}");
            let why = ("WorkspaceRootNotDirectoryError", message, None);
            Err(list_error(
                cwd,
                "workspace_root_not_directory",
                normalized,
                why,
            ))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let message = format!("Workspace root does not exist: {root}");
            let why = ("WorkspaceRootNotExistsError", message, None);
            Err(list_error(cwd, "workspace_root_not_found", normalized, why))
        }
        Err(error) => {
            let message =
                format!("Failed to stat workspace root '{root}' during 'validate-existing'.");
            let inner =
                json!({ "name": "Error", "message": node_error(&error, "stat", Some(&root)) });
            let why = ("WorkspaceRootStatFailedError", message, Some(inner));
            let details = json!({ "normalizedCwd": root, "detail": "validate-existing" });
            Err(list_error(cwd, "workspace_root_stat_failed", details, why))
        }
    }
}

struct Listing {
    entries: Vec<(String, &'static str)>,
    /// Folders on the way that are repositories of their own.
    nested: Vec<String>,
    /// git classifies nothing beyond a link.
    through_link: bool,
}

/// The files and folders of one folder in a project.
fn read_folder(root: &str, relative: &str) -> Result<Listing, String> {
    let real =
        |path: &str| paths::real(path).map_err(|error| node_error(&error, "realpath", Some(path)));
    let is_git = |path: &str| path.split('/').any(|part| part == ".git");
    let real_root = real(root)?;
    // A link may lead out of the project, but not to another host.
    let listable = |path: &str| match is_within(path, &real_root) {
        true => !is_git(&paths::relative(&real_root, path)),
        false => !is_network(path) && !is_git(path),
    };
    let folder = real(&resolve(root, relative))?;
    if !listable(&folder) || is_git(relative) {
        return Err("Directory must not be a network share or inside .git.".into());
    }
    let found = children(&folder).map_err(|error| node_error(&error, "scandir", Some(&folder)))?;
    let steps: Vec<&str> = relative
        .split('/')
        .filter(|step| !step.is_empty())
        .collect();
    let reached = |count: usize| steps[..count].join("/");
    let visited: Vec<String> = (0..=steps.len())
        .filter_map(|count| paths::real(&resolve(root, &reached(count))).ok())
        .collect();
    let linked = |name: &str| -> Option<&'static str> {
        let target = paths::real(&resolve(&folder, name)).ok()?;
        let found = std::fs::metadata(&target)
            .ok()
            .filter(|_| listable(&target))?;
        // "Expand all folders" must not go round in circles.
        let circles = visited.iter().any(|visited| is_within(visited, &target));
        match (found.is_file(), found.is_dir()) {
            (true, _) => Some("file"),
            (_, true) if !circles => Some("directory"),
            _ => None,
        }
    };
    let entries = found.iter().filter(|(name, _)| name != ".git");
    let entries = entries.filter_map(|(name, kind)| {
        let kind = match kind {
            kind if kind.is_dir() => "directory",
            kind if kind.is_file() => "file",
            kind if kind.is_symlink() => linked(name)?,
            _ => return None,
        };
        let path = match relative {
            "" => name.clone(),
            _ => format!("{relative}/{name}"),
        };
        Some((path, kind))
    });
    Ok(Listing {
        entries: entries.collect(),
        nested: (1..=steps.len())
            .map(reached)
            .filter(|step| symlink_metadata(resolve(root, &format!("{step}/.git"))).is_ok())
            .collect(),
        through_link: paths::relative(&real_root, &folder) != relative,
    })
}

fn is_glob(path: &str) -> bool {
    path.contains(['*', '?', '[', '\\'])
}

/// Asks git which of some paths its ignore rules leave out.
struct Ignored<'a> {
    root: &'a str,
    /// The repository that holds the folder, by its path in the project.
    repository: String,
}

impl Ignored<'_> {
    fn git(&self, args: &[&str], stdin: Option<String>, keep: Option<usize>) -> Option<Output> {
        let cwd = resolve(self.root, &self.repository);
        let git = Git {
            cwd: &cwd,
            ceiling: None,
        };
        let input = Input {
            stdin,
            keep,
            timeout: Some(GIT_TIMEOUT),
            ..Input::default()
        };
        git.run_with("WorkspaceEntries.list", args, input).ok()
    }

    fn inside<'p>(&self, path: &'p str) -> &'p str {
        match self.repository.is_empty() {
            true => path,
            false => &path[self.repository.len() + 1..],
        }
    }

    /// `./` keeps a leading `:` from being read as a pattern.
    fn check(&self, paths: &[&str]) -> Option<Output> {
        let names = paths
            .iter()
            .map(|path| format!("./{}\0", self.inside(path)));
        let args = [
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "-z",
            "--stdin",
        ];
        self.git(&args, Some(names.collect()), None)
    }

    fn enter(&mut self, nested: Vec<String>) {
        for nested in nested {
            // git answers for a clone inside a project, and refuses for a submodule.
            let answer = self.check(&[&format!("{nested}/.git")]);
            if answer.is_some_and(|answer| answer.code == 128) {
                self.repository = nested;
            }
        }
    }

    /// `check-ignore` takes a name such as `[id]` for a pattern; `status` can
    /// be told not to.
    fn globs(&self, paths: &[&str], ignored: &mut HashSet<String>) {
        let mut batches: Vec<Vec<&str>> = Vec::new();
        let mut length = usize::MAX;
        for path in paths {
            let path = self.inside(path);
            if length.saturating_add(path.len()) > limit("ignoreBatchCharacters") {
                batches.push(Vec::new());
                length = 0;
            }
            if let Some(batch) = batches.last_mut() {
                batch.push(path);
            }
            length += path.len() + 1;
        }
        if batches.is_empty() {
            return;
        }
        let prefix = self.git(&["rev-parse", "--show-prefix"], None, None);
        let Some(prefix) = prefix.filter(Output::ok) else {
            return;
        };
        let prefix = prefix.stdout.strip_suffix('\n').unwrap_or(&prefix.stdout);
        for batch in batches {
            let mut args = vec!["--no-optional-locks", "--literal-pathspecs"];
            args.extend(&HARDENED[..2]);
            args.extend([
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--ignored=matching",
                "--untracked-files=normal",
                "--",
            ]);
            args.extend(&batch);
            let Some(found) = self.git(&args, None, None).filter(Output::ok) else {
                continue;
            };
            let start = format!("!! {prefix}");
            let matched: HashSet<&str> = found
                .stdout
                .split('\0')
                .filter_map(|record| record.strip_prefix(&start))
                .collect();
            for path in batch {
                let parents = path.match_indices('/').map(|(at, _)| &path[..=at]);
                let own = [path.to_owned(), format!("{path}/")];
                if own.iter().any(|path| matched.contains(path.as_str()))
                    || parents.into_iter().any(|parent| matched.contains(parent))
                {
                    ignored.insert(match self.repository.as_str() {
                        "" => path.to_owned(),
                        repository => format!("{repository}/{path}"),
                    });
                }
            }
        }
    }

    fn among(&self, listing: &Listing, folder: &str) -> HashSet<String> {
        let chunk = limit("ignoreCheckChunk");
        let entries = &listing.entries;
        let folder_inside = if folder.len() > self.repository.len() {
            self.inside(folder)
        } else {
            ""
        };
        if entries.len() > chunk
            && !folder_inside.is_empty()
            && !listing.through_link
            && !is_glob(folder_inside)
            && self.check(&[folder]).is_some_and(|answer| answer.ok())
        {
            return entries.iter().map(|(path, _)| path.clone()).collect();
        }
        let mut ignored = HashSet::new();
        let (globs, mut plain): (Vec<_>, Vec<_>) =
            entries.iter().partition(|(path, _)| is_glob(path));
        let files = plain.iter().filter(|(_, kind)| *kind == "file").count();
        // Asking about a tracked file makes git walk its whole index.
        if !listing.through_link && files >= limit("trackedLookupFiles") {
            let spec = match folder_inside {
                "" => ":(glob)*".to_owned(),
                folder => format!(":(glob){folder}/*"),
            };
            let args = [
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "--cached",
                "--",
                &spec,
            ];
            let tracked = self.git(&args, None, Some(1024 * 1024));
            if let Some(tracked) = tracked.filter(|found| found.ok() && !found.truncated) {
                let tracked: HashSet<&str> = tracked.stdout.split('\0').collect();
                plain.retain(|(path, _)| !tracked.contains(self.inside(path)));
            }
        }
        let plain: Vec<&str> = plain.iter().map(|(path, _)| path.as_str()).collect();
        for paths in plain.chunks(chunk) {
            let Some(answer) = self
                .check(paths)
                .filter(|answer| matches!(answer.code, 0 | 1))
            else {
                break;
            };
            for path in answer.stdout.split('\0') {
                let path = path.strip_prefix("./").unwrap_or(path);
                ignored.insert(match self.repository.as_str() {
                    "" => path.to_owned(),
                    repository => format!("{repository}/{path}"),
                });
            }
        }
        let globs: Vec<&str> = globs.iter().map(|(path, _)| path.as_str()).collect();
        self.globs(&globs, &mut ignored);
        ignored
    }
}

/// `projects.listEntries` for one folder. The whole project at once needs the
/// original's search index, which is not ported.
pub fn list(sent: &Value) -> UnaryResult {
    let cwd = sent["cwd"].as_str().unwrap_or_default();
    let root = root_of(cwd)?;
    let Some(asked) = sent.get("directoryPath").and_then(Value::as_str) else {
        let message = "projects.listEntries without a folder is not ported to the Rust server yet.";
        return Err(Failure::Die(message.into()));
    };
    let folder = match asked {
        "" => Some(String::new()),
        _ => within_root(&root, asked).map(|target| target.relative),
    };
    let listing = match &folder {
        Some(folder) => read_folder(&root, folder).map_err(|message| ("Error", message)),
        None => Err((
            "WorkspacePathOutsideRootError",
            format!("Workspace file path must be relative to the project root: {asked}"),
        )),
    };
    let listing = listing.map_err(|(name, reason)| {
        let message = format!(
            "Failed to read workspace directory '{}' while browsing '{asked}' from '{root}'.",
            resolve(&root, asked)
        );
        let details = json!({ "normalizedCwd": root, "detail": message });
        let inner = json!({ "name": name, "message": reason });
        let why = ("WorkspaceEntriesReadDirectoryError", message, Some(inner));
        list_error(cwd, "directory_list_failed", details, why)
    })?;
    let folder = folder.unwrap_or_default();
    let mut git = Ignored {
        root: &root,
        repository: String::new(),
    };
    git.enter(listing.nested.clone());
    let ignored = git.among(&listing, &folder);
    let entries: Vec<Value> = listing
        .entries
        .into_iter()
        .map(|(path, kind)| {
            let is_ignored = ignored.contains(&path);
            let mut entry = json!({ "path": path, "kind": kind });
            if is_ignored {
                entry["ignored"] = true.into();
            }
            entry
        })
        .collect();
    Ok(json!({ "entries": entries, "truncated": false }))
}

/// `projects.listIgnoredFiles`: files git's rules leave out, such as `.env`.
pub fn ignored_files(sent: &Value) -> UnaryResult {
    let root = root_of(sent["cwd"].as_str().unwrap_or_default())?;
    let query = sent["query"].as_str().unwrap_or_default().to_lowercase();
    let git = Git {
        cwd: &root,
        ceiling: None,
    };
    let mut args = HARDENED[..2].to_vec();
    args.extend([
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "--no-empty-directory",
        "-z",
    ]);
    let input = Input {
        timeout: Some(GIT_TIMEOUT),
        ..Input::default()
    };
    let found = git.run_with("WorkspaceEntries.listIgnoredFiles", &args, input);
    let Some(found) = found.ok().filter(Output::ok) else {
        return Ok(json!({ "files": [], "truncated": false }));
    };
    let mut names: Vec<&str> = found
        .stdout
        .split('\0')
        .filter(|name| !name.is_empty() && !name.ends_with('/'))
        .filter(|name| name.to_lowercase().contains(&query))
        .collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let most = limit("ignoredFiles");
    let truncated = names.len() > most;
    names.truncate(most);
    let files: Vec<Value> = names
        .into_iter()
        .filter_map(|name| {
            let found = symlink_metadata(resolve(&root, name)).ok()?;
            let size = found.len();
            found
                .is_file()
                .then(|| json!({ "path": name, "byteLength": size }))
        })
        .collect();
    Ok(json!({ "files": files, "truncated": truncated }))
}
