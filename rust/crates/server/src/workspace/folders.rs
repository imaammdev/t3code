//! Which folders a project works in besides its own: the repositories found
//! inside it, then the ones someone added.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{FileType, Metadata};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::contract_data::js_trim;
use crate::js_value::parse_lenient;
use crate::paths::{self, is_within, relative, resolve};
use crate::settings;

/// The most folders one project tracks.
pub static MAX_FOLDERS: LazyLock<usize> = LazyLock::new(|| super::limit("trackedFolders"));
/// What a folder's name may take.
const MAX_NAME: usize = 128;
/// Git reads no larger `.git` file.
const MAX_GITFILE: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub path: String,
    pub name: String,
    /// Found inside the project, rather than added by someone.
    pub discovered: bool,
}

impl Folder {
    pub fn read(value: &Value) -> Self {
        let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        Self {
            path: text("path"),
            name: text("name"),
            discovered: value["discovered"] == true,
        }
    }

    pub fn list(value: &Value) -> Vec<Self> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .map(Self::read)
            .collect()
    }

    pub fn to_json(&self) -> Value {
        let mut folder = json!({ "path": self.path, "name": self.name });
        if self.discovered {
            folder["discovered"] = true.into();
        }
        folder
    }
}

pub fn to_json(folders: &[Folder]) -> Value {
    folders.iter().map(Folder::to_json).collect()
}

fn bounded_name(name: &str) -> String {
    let name = js_trim(name);
    let mut length = 0;
    let kept = name.chars().take_while(|c| {
        length += c.len_utf16();
        length <= MAX_NAME
    });
    kept.collect::<String>().trim_end().to_owned()
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        None | Some(0) => "/",
        Some(at) => &path[..at],
    }
}

fn join(folder: &str, name: &str) -> String {
    resolve(folder, name)
}

fn stat(path: &str) -> Option<Metadata> {
    std::fs::metadata(path).ok()
}

fn real(path: &str) -> String {
    paths::real(path).unwrap_or_else(|_| path.to_owned())
}

/// Only a regular file is read: a pipe nobody writes to would hold it forever.
fn read_file(path: &str) -> Option<String> {
    let bytes = stat(path)
        .filter(Metadata::is_file)
        .and_then(|_| std::fs::read(path).ok())?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Where a `.git` file says the repository is.
pub fn gitfile_target(contents: &str) -> Option<&str> {
    let target = contents.strip_prefix("gitdir: ")?;
    let target = target.trim_end_matches(['\r', '\n']);
    (!target.is_empty()).then_some(target)
}

/// The paths of the submodules a `.gitmodules` file declares.
pub fn submodule_paths(text: &str) -> Vec<String> {
    static SECTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)^\s*\[((?:"(?:\\.|[^"\\])*"|[^\]"])*)\]"#).expect("a pattern")
    });
    static SUBMODULE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)^submodule(?:\.([a-z0-9.-]*))?(?:\s+"((?:\\.|[^"\\])*)")?$"#)
            .expect("a pattern")
    });
    static ENTRY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^\s*([a-z][a-z0-9-]*)\s*=(.*)$").expect("a pattern"));
    static ESCAPED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)\\(.)").expect("a pattern"));

    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut found: Vec<(String, String)> = Vec::new();
    let mut section: Option<String> = None;
    let mut at = 0;
    while at < lines.len() {
        let mut rest = lines[at];
        // Git allows a key, or another section, after a section's header.
        while let Some(header) = SECTION.captures(rest) {
            let named = SUBMODULE.captures(&header[1]);
            let dotted = named
                .as_ref()
                .and_then(|named| named.get(1))
                .map(|name| name.as_str().to_lowercase());
            let quoted = named
                .as_ref()
                .and_then(|named| named.get(2))
                .map(|name| ESCAPED.replace_all(name.as_str(), "$1").into_owned());
            section = match (dotted, quoted) {
                (Some(dotted), Some(quoted)) => Some(format!("{dotted}.{quoted}")),
                (dotted, quoted) => dotted.or(quoted),
            };
            rest = &rest[header[0].len()..];
        }
        if let Some(entry) = ENTRY.captures(rest) {
            let value = config_value(&entry[2], &lines, &mut at);
            if let Some(section) = &section
                && entry[1].eq_ignore_ascii_case("path")
            {
                let value = value.trim_end_matches('/').to_owned();
                match found.iter_mut().find(|(name, _)| name == section) {
                    Some(known) => known.1 = value,
                    None => found.push((section.clone(), value)),
                }
            }
        }
        at += 1;
    }
    let paths = found.into_iter().map(|(_, path)| path);
    paths.filter(|path| !path.is_empty()).collect()
}

/// A value in git's syntax. A backslash at a line's end goes on to the next.
fn config_value(raw: &str, lines: &[&str], at: &mut usize) -> String {
    let mut raw: Vec<char> = raw.chars().collect();
    let (mut value, mut blank) = (String::new(), String::new());
    let mut quoted = false;
    let mut index = 0;
    while index < raw.len() {
        let c = raw[index];
        if !quoted && matches!(c, ' ' | '\t' | '\r') {
            if !value.is_empty() {
                blank.push(c);
            }
            index += 1;
            continue;
        }
        if !quoted && matches!(c, '#' | ';') {
            break;
        }
        value.push_str(&std::mem::take(&mut blank));
        if c == '"' {
            quoted = !quoted;
        } else if c != '\\' {
            value.push(c);
        } else if index == raw.len() - 1 {
            *at += 1;
            raw.extend(lines.get(*at).copied().unwrap_or_default().chars());
        } else {
            index += 1;
            value.push(match raw[index] {
                'n' => '\n',
                't' => '\t',
                'b' => '\u{8}',
                other => other,
            });
        }
        index += 1;
    }
    value
}

/// A listing's names that may be folders. A link may lead to one.
fn folder_names(entries: &[(String, Option<FileType>)], hidden: bool) -> Vec<String> {
    let mut names: Vec<String> = entries
        .iter()
        .filter(|(_, kind)| kind.is_none_or(|kind| kind.is_dir() || kind.is_symlink()))
        .map(|(name, _)| name)
        .filter(|name| {
            *name != ".git" && *name != "node_modules" && (hidden || !name.starts_with('.'))
        })
        .cloned()
        .collect();
    sort(&mut names);
    names
}

/// The order JavaScript sorts text in.
pub fn sort(names: &mut [String]) {
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

fn list(folder: &str) -> Option<Vec<(String, Option<FileType>)>> {
    let entries = std::fs::read_dir(folder).ok()?.flatten();
    let named = entries.map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        (name, entry.file_type().ok())
    });
    Some(named.collect())
}

/// Reads each `.gitmodules` once.
#[derive(Default)]
struct Probe {
    declared: RefCell<HashMap<String, Vec<String>>>,
}

impl Probe {
    fn declared(&self, folder: &str) -> Vec<String> {
        let mut declared = self.declared.borrow_mut();
        let known = declared.entry(folder.to_owned()).or_insert_with(|| {
            let text = read_file(&join(folder, ".gitmodules"));
            submodule_paths(&text.unwrap_or_default())
        });
        known.clone()
    }

    /// A project can start below a repository's root, where its own scan
    /// cannot see the file that declares the submodules.
    fn is_declared_submodule(&self, folder: &str) -> bool {
        let mut above = parent(folder);
        loop {
            if stat(&join(above, ".git")).is_some() {
                return self.declared(above).contains(&relative(above, folder));
            }
            if above == "/" {
                return false;
            }
            above = parent(above);
        }
    }

    /// Whether a folder is a repository itself, not another one's worktree.
    fn owns_history(&self, folder: &str) -> bool {
        let Some(entry) = stat(&join(folder, ".git")) else {
            return false;
        };
        if entry.is_dir() {
            return true;
        }
        if !entry.is_file() || entry.len() > MAX_GITFILE {
            return false;
        }
        let Ok(contents) = std::fs::read(join(folder, ".git")) else {
            return false;
        };
        let contents = String::from_utf8_lossy(&contents);
        let Some(target) = gitfile_target(&contents) else {
            return false;
        };
        let checkout = real(folder);
        let git = resolve(&checkout, target);
        let is = |name: &str, kind: fn(&Metadata) -> bool| {
            stat(&join(&git, name)).is_some_and(|found| kind(&found))
        };
        stat(&join(&git, "commondir")).is_none()
            && is("HEAD", Metadata::is_file)
            && is("objects", Metadata::is_dir)
            && is("refs", Metadata::is_dir)
            && !self.is_declared_submodule(&checkout)
    }
}

/// `git`, `plain` or `missing`.
pub fn state(folder: &str) -> &'static str {
    let exists = |path: &str| Path::new(path).exists();
    match () {
        () if exists(&join(folder, ".git")) => "git",
        () if exists(folder) => "plain",
        () => "missing",
    }
}

/// The folders a `.code-workspace` file lists, unless it does not read.
fn workspace_file(root: &str, name: &str) -> Option<Vec<(String, String)>> {
    let document = parse_lenient(&read_file(&join(root, name))?)?;
    let mut folders = Vec::new();
    for folder in document["folders"].as_array()? {
        let field = |key: &str| match folder.as_object()?.get(key) {
            None => Some(None),
            Some(value) => value.as_str().map(Some),
        };
        let (path, name) = (field("path")?, field("name")?);
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            continue;
        };
        let path = resolve(root, path);
        if path != js_trim(&path) {
            continue;
        }
        let name = match bounded_name(name.unwrap_or_default()) {
            name if name.is_empty() => bounded_name(base_name(&path)),
            name => name,
        };
        folders.push((path, name));
    }
    Some(folders)
}

struct Found {
    path: String,
    name: String,
    from_file: bool,
    is_git: bool,
}

struct Scan {
    root: String,
    file: Option<String>,
    folders: Vec<Found>,
}

/// The repositories up to two folders deep, and what a workspace file lists.
/// Nothing when the folder cannot be read.
fn scan(probe: &Probe, workspace_root: &str) -> Result<Scan, String> {
    let root = resolve(&paths::expand_home(js_trim(workspace_root)), "");
    let entries = list(&root).ok_or_else(|| format!("Could not read {root}."))?;
    let mut files: Vec<String> = entries
        .iter()
        .filter(|(name, _)| name.ends_with(".code-workspace"))
        .map(|(name, _)| name.clone())
        .collect();
    sort(&mut files);
    // The first that reads is used: a broken one must not hide a valid one.
    let listed = files
        .iter()
        .find_map(|name| Some((name.clone(), workspace_file(&root, name)?)));
    let (file, listed) = listed.map_or((None, vec![]), |(name, folders)| (Some(name), folders));

    // Mix clones what a project depends on into `deps`.
    let is_mix = entries.iter().any(|(name, _)| name == "mix.exs");
    let mut children = Vec::new();
    for name in folder_names(&entries, true) {
        if is_mix && name == "deps" {
            continue;
        }
        let folder = join(&root, &name);
        if stat(&join(&folder, ".git")).is_some() {
            if probe.owns_history(&folder) {
                children.push(folder);
            }
            continue;
        }
        if name.starts_with('.') {
            continue;
        }
        let nested = folder_names(&list(&folder).unwrap_or_default(), false);
        let nested = nested.iter().map(|name| join(&folder, name));
        children.extend(nested.filter(|folder| probe.owns_history(folder)));
    }
    let submodules = probe.declared(&root);
    let real_root = real(&root);
    let listed = listed.into_iter().map(|(path, name)| (path, name, true));
    let children = children.into_iter().map(|path| {
        let name = bounded_name(base_name(&path));
        (path, name, false)
    });
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    for (path, name, from_file) in listed.chain(children) {
        let leads_to = real(&path);
        // The folder itself and the ones around it are never tracked.
        if is_within(&real_root, &leads_to) || !seen.insert(leads_to) {
            continue;
        }
        if submodules.contains(&relative(&root, &path)) {
            continue;
        }
        let is_git = match state(&path) {
            "missing" => continue,
            state => state == "git",
        };
        folders.push(Found {
            path,
            name,
            from_file,
            is_git,
        });
    }
    Ok(Scan {
        root,
        file,
        folders,
    })
}

/// `workspace.scanFolders`.
pub fn scan_folders(workspace_root: &str) -> Result<Value, String> {
    let scan = scan(&Probe::default(), workspace_root)?;
    let folders = scan.folders.iter().take(*MAX_FOLDERS).map(|folder| {
        json!({
            "path": folder.path,
            "name": folder.name,
            "isGitRepository": folder.is_git,
            "source": if folder.from_file { "code-workspace" } else { "child" },
        })
    });
    Ok(json!({
        "workspaceRoot": scan.root,
        "isGitRepository": Path::new(&join(&scan.root, ".git")).exists(),
        "codeWorkspaceFile": scan.file.map(|name| join(&scan.root, &name)),
        "folders": folders.collect::<Vec<_>>(),
    }))
}

/// `t3.json` in a project folder, unless it is missing or does not fit.
pub fn project_file(root: &str) -> Option<Value> {
    read_project_file(&read_file(&join(root, "t3.json"))?)
}

pub fn read_project_file(text: &str) -> Option<Value> {
    settings::payload("projectFile", &parse_lenient(text)?).ok()
}

/// The repositories inside a project folder, less those `t3.json` leaves out.
pub fn discover(workspace_root: &str) -> Vec<Folder> {
    let root = resolve(&paths::expand_home(js_trim(workspace_root)), "");
    let ignored: Vec<String> = project_file(&root)
        .iter()
        .flat_map(|file| file["ignoreRepositories"].as_array().into_iter().flatten())
        .map(|entry| resolve(&root, entry.as_str().unwrap_or_default()))
        .collect();
    let is_ignored = |path: &str| ignored.iter().any(|entry| is_within(path, entry));
    if is_ignored(&root) {
        return vec![];
    }
    let probe = Probe::default();
    let Ok(scan) = scan(&probe, workspace_root) else {
        return vec![];
    };
    let real_root = real(&root);
    let inside = scan.folders.into_iter().filter(|folder| {
        let leads_to = real(&folder.path);
        folder.is_git
            && !is_ignored(&folder.path)
            && probe.owns_history(&folder.path)
            && leads_to != real_root
            && is_within(&leads_to, &real_root)
    });
    inside
        .map(|folder| Folder {
            path: folder.path,
            name: folder.name,
            discovered: true,
        })
        .collect()
}

/// The found repositories, then the added folders. The found ones give way
/// when both do not fit.
pub fn merge(discovered: Vec<Folder>, tracked: &[Folder]) -> Vec<Folder> {
    let mut added: Vec<Folder> = Vec::new();
    for folder in tracked {
        if added.len() == *MAX_FOLDERS {
            break;
        }
        if !folder.discovered && added.iter().all(|known| known.path != folder.path) {
            added.push(folder.clone());
        }
    }
    let mut available = *MAX_FOLDERS - added.len();
    let mut found = Vec::new();
    for folder in discovered {
        match added.iter().position(|known| known.path == folder.path) {
            Some(at) => drop(added.remove(at)),
            None if available == 0 => break,
            None => available -= 1,
        }
        found.push(folder);
    }
    found.extend(added);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submodules_are_read_as_git_reads_its_config() {
        let text = "[submodule \"a\"]\n\tpath = libs/a/ # note\n\turl = x\n\
                    [submodule \"b\"] path = \"sp ace\\\"\"\r\n[core]\npath = no\n\
                    [submodule.C]\npath = one\\\ntwo ; no\n[submodule \"a\"]\npath=again\n";
        assert_eq!(submodule_paths(text), ["again", "sp ace\"", "onetwo"]);
    }

    fn folder(path: &str, discovered: bool) -> Folder {
        Folder {
            path: path.into(),
            name: path.into(),
            discovered,
        }
    }

    #[test]
    fn added_folders_keep_their_place_when_too_many_are_found() {
        let most = *MAX_FOLDERS;
        let found = |count: usize| {
            (0..count)
                .map(|n| folder(&format!("/f{n}"), true))
                .collect()
        };
        let merged = merge(
            found(most + 5),
            &[folder("/f3", false), folder("/x", false)],
        );
        assert_eq!(merged.len(), most);
        assert_eq!(merged.last(), Some(&folder("/x", false)));
        assert_eq!(merged[3], folder("/f3", true));
    }
}
