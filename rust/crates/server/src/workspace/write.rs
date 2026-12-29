//! `projects.writeFile`: saves one file in a folder the server knows.
//!
//! A path may not leave the project by its text or through a link, nor reach
//! into a git folder, whose config and hooks name programs to run.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use wire_rpc::{Failure, UnaryResult};

use super::{Workspaces, limit};
use crate::paths::{self, is_within, node_error, resolve, within_root};
use crate::project_file;

const BOM: &str = "\u{feff}";

/// One turn at a time for whoever names the same thing.
#[derive(Default)]
pub struct Locks(Mutex<HashMap<String, Arc<Mutex<()>>>>);

impl Locks {
    pub fn with<T>(&self, key: &str, work: impl FnOnce() -> T) -> T {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry(key.to_owned()).or_default().clone()
        };
        let _turn = lock.lock().unwrap_or_else(PoisonError::into_inner);
        work()
    }
}

struct Save<'a> {
    cwd: &'a str,
    path: &'a str,
    contents: &'a str,
    base64: bool,
    revisions: Option<Vec<&'a str>>,
}

struct Target {
    relative: String,
    real: String,
}

/// Names a file's text: its length as JavaScript counts it, then its hash.
fn revision(text: &str) -> String {
    let hash = hex::encode(Sha256::digest(text));
    format!("{}:{hash}", text.encode_utf16().count())
}

/// Whether a path leads into a repository's own files, including those of a
/// bare repository with any name.
fn is_in_git_folder(path: &str) -> std::io::Result<bool> {
    let is_git = |name: &str| {
        let name = name.split(':').next().unwrap_or_default();
        let name = name.trim_end_matches(['.', ' ']).to_uppercase();
        name == ".GIT" || name == "GIT~1"
    };
    if path.split('/').any(is_git) {
        return Ok(true);
    }
    for folder in Path::new(path).ancestors().skip(1) {
        let found = |name: &str| match folder.join(name).symlink_metadata() {
            Ok(found) => Ok(Some(found)),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        };
        if found("HEAD")?.is_some()
            && (found("commondir")?.is_some()
                || (found("objects")?.is_some() && found("refs")?.is_some()))
        {
            return Ok(true);
        }
        // A linked worktree may sit inside a bare repository.
        if found(".git")?.is_some_and(|found| found.is_file()) {
            return Ok(false);
        }
    }
    Ok(false)
}

/// Writes over a file in place, so its links and permissions stay. When that
/// fails partway the old text is put back.
fn replace(path: &str, contents: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o666)
        .open(path)
        .map_err(|error| node_error(&error, "open", Some(path)))?;
    let failed = |error: std::io::Error| node_error(&error, "write", None);
    let size = file.metadata().map_err(failed)?.len();
    let length = contents.len() as u64;
    let mut old = Vec::new();
    Read::by_ref(&mut file)
        .take(size.min(length))
        .read_to_end(&mut old)
        .map_err(failed)?;
    let overwrite = |file: &mut File| {
        file.rewind()?;
        file.write_all(contents)?;
        if size > length {
            file.set_len(length)
        } else {
            Ok(())
        }
    };
    overwrite(&mut file).map_err(|error| {
        let restored = file
            .set_len(size)
            .and_then(|()| file.rewind())
            .and_then(|()| file.write_all(&old));
        match restored {
            Ok(()) => failed(error),
            Err(_) => "The write failed and the old text could not be put back, so the file may hold part of the new text.".into(),
        }
    })
}

impl Save<'_> {
    fn error(&self, failure: &str, details: Value, name: &str, message: String) -> Failure {
        let mut error = Map::new();
        error.insert("_tag".into(), "ProjectWriteFileError".into());
        error.insert("cwd".into(), self.cwd.into());
        error.insert("relativePath".into(), self.path.into());
        error.insert("failure".into(), failure.into());
        error.extend(details.as_object().cloned().unwrap_or_default());
        let message_for_user = format!(
            "Failed to write workspace file '{}' in '{}'.",
            self.path, self.cwd
        );
        error.insert("message".into(), message_for_user.into());
        error.insert("cause".into(), json!({ "name": name, "message": message }));
        Failure::Fail(error.into())
    }

    fn operation(&self, operation: &str, at: &str, resolved: &str, cause: String) -> Failure {
        let details =
            json!({ "resolvedPath": resolved, "operation": operation, "operationPath": at });
        let message = format!(
            "Workspace file operation '{operation}' failed at '{at}' for resolved path \
             '{resolved}' (requested as '{}' in '{}').",
            self.path, self.cwd
        );
        let name = "WorkspaceFileSystemOperationError";
        let mut failure = self.error("operation_failed", details, name, message);
        if let Failure::Fail(error) = &mut failure {
            error["cause"]["cause"] = json!({ "name": "Error", "message": cause });
        }
        failure
    }

    fn unknown(&self, cause: Option<String>) -> Failure {
        let message = format!(
            "'{}' is not a registered project, a tracked folder, a managed worktree, or a thread's worktree.",
            self.cwd
        );
        let name = "UnknownWorkspaceError";
        let mut failure = self.error("workspace_path_outside_root", Value::Null, name, message);
        if let (Failure::Fail(error), Some(cause)) = (&mut failure, cause) {
            error["cause"]["cause"] = json!({ "name": "PlatformError", "message": cause });
        }
        failure
    }

    fn outside_root(&self) -> Failure {
        let message = format!(
            "Workspace file path must be relative to the project root: {}",
            self.path
        );
        let name = "WorkspacePathOutsideRootError";
        self.error("workspace_path_outside_root", Value::Null, name, message)
    }

    fn target(&self) -> Result<Target, Failure> {
        let named = within_root(self.cwd, self.path).ok_or_else(|| self.outside_root())?;
        let root = resolve(self.cwd, "");
        let root = paths::real(&root).map_err(|error| {
            let cause = node_error(&error, "realpath", Some(&root));
            self.operation("realpath-workspace-root", self.cwd, &named.absolute, cause)
        })?;
        let named_target = resolve(&root, &named.relative);
        let unresolved =
            |cause| self.operation("realpath-target", &named.absolute, &named.absolute, cause);
        let real = self.nearest(&root, &named.relative).map_err(unresolved)?;
        let in_git = |path: &str| {
            is_in_git_folder(path).map_err(|error| {
                self.operation("stat", path, &real, node_error(&error, "lstat", None))
            })
        };
        if !is_within(&real, &root) || in_git(&real)? || in_git(&named_target)? {
            return Err(self.error(
                "resolved_path_outside_root",
                json!({ "resolvedPath": real, "resolvedWorkspaceRoot": root }),
                "WorkspaceFilePathEscapeError",
                format!(
                    "Workspace file '{}' resolves outside workspace root '{}': {real}",
                    self.path, self.cwd
                ),
            ));
        }
        Ok(Target {
            relative: named.relative,
            real,
        })
    }

    /// Where the file is to be, through the links on the way that exist. One
    /// that leads nowhere is an error, or the file would be made through it.
    fn nearest(&self, root: &str, relative: &str) -> Result<String, String> {
        let steps: Vec<&str> = relative.split('/').collect();
        for depth in (1..=steps.len()).rev() {
            let candidate = resolve(root, &steps[..depth].join("/"));
            match paths::real(&candidate) {
                Ok(real) => return Ok(resolve(&real, &steps[depth..].join("/"))),
                Err(error) => {
                    let exists = std::fs::symlink_metadata(&candidate).is_ok();
                    if error.kind() != ErrorKind::NotFound || exists {
                        return Err(node_error(&error, "realpath", Some(&candidate)));
                    }
                }
            }
        }
        Ok(resolve(root, relative))
    }

    /// Whether the file still holds a text the client has seen, or the new one.
    fn is_unchanged(
        &self,
        state_dir: &Path,
        real: &str,
        revisions: &[&str],
    ) -> Result<bool, Failure> {
        if paths::is_server_internal(state_dir, real) {
            return Err(self.outside_root());
        }
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(real);
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                let cause = node_error(&error, "open", Some(real));
                return Err(self.operation("open", real, real, cause));
            }
        };
        let read = |error| self.operation("read", real, real, node_error(&error, "read", None));
        let found = file.metadata().map_err(read)?;
        if !found.is_file() {
            let message = format!(
                "Workspace path '{}' in '{}' is not a file: {real}",
                self.path, self.cwd
            );
            let details = json!({ "resolvedPath": real });
            return Err(self.error(
                "path_not_file",
                details,
                "WorkspacePathNotFileError",
                message,
            ));
        }
        let most = limit("compareBytes") as u64;
        if found.len() > most {
            return Ok(false);
        }
        let mut bytes = Vec::new();
        file.take(most).read_to_end(&mut bytes).map_err(read)?;
        let text = match self.base64 {
            true => Some(STANDARD.encode(&bytes)),
            false => project_file::text(&bytes, false),
        };
        let now = text.map(|text| revision(&text));
        Ok(now
            .is_some_and(|now| revisions.contains(&now.as_str()) || now == revision(self.contents)))
    }

    fn write(&self, state_dir: &Path, target: &Target, exists: bool) -> UnaryResult {
        let real = target.real.as_str();
        // Reading leaves the byte order mark out, so a save puts it back.
        let keeps_mark = !self.base64 && exists && !self.contents.starts_with(BOM) && {
            let mut start = [0; 3];
            let opened = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(real);
            let read = opened.and_then(|mut file| file.read_exact(&mut start));
            read.is_ok() && start == *BOM.as_bytes()
        };
        if let Some(revisions) = &self.revisions
            && !self.is_unchanged(state_dir, real, revisions)?
        {
            let message = format!(
                "Workspace file '{}' in '{}' changed on disk and was not written: {real}",
                self.path, self.cwd
            );
            let details = json!({ "resolvedPath": real });
            let name = "WorkspaceFileChangedError";
            return Err(self.error("changed_on_disk", details, name, message));
        }
        let parent = real.rsplit_once('/').map_or("/", |(parent, _)| parent);
        let parent = if parent.is_empty() { "/" } else { parent };
        std::fs::create_dir_all(parent).map_err(|error| {
            let cause = node_error(&error, "mkdir", Some(parent));
            self.operation("make-directory", parent, real, cause)
        })?;
        let failed = |cause| self.operation("write-file", real, real, cause);
        let bytes = match self.base64 {
            true => STANDARD
                .decode(self.contents)
                .map_err(|_| failed("Invalid Base64 string".into()))?,
            false if keeps_mark => format!("{BOM}{}", self.contents).into_bytes(),
            false => self.contents.as_bytes().to_vec(),
        };
        replace(real, &bytes).map_err(failed)?;
        Ok(json!({ "relativePath": target.relative }))
    }
}

impl Workspaces {
    /// Saves a file, unless it is outside what the server knows or has changed
    /// since the client read it.
    pub fn write_file(&self, sent: &Value) -> UnaryResult {
        let text = |field: &str| sent[field].as_str().unwrap_or_default();
        let revisions = sent.get("ifRevisions").and_then(Value::as_array);
        let save = Save {
            cwd: text("cwd"),
            path: text("relativePath"),
            contents: text("contents"),
            base64: sent["encoding"] == "base64",
            revisions: revisions
                .map(|revisions| revisions.iter().filter_map(Value::as_str).collect()),
        };
        let cwd = resolve(save.cwd, "");
        let real = paths::real(&cwd).map_err(|error| {
            save.unknown(Some(match error.kind() {
                ErrorKind::NotFound => format!("NotFound: FileSystem.realPath ({cwd})"),
                _ => format!("Unknown: FileSystem.realPath ({cwd})"),
            }))
        })?;
        if !self.contains(&real) {
            return Err(save.unknown(None));
        }
        let target = save.target()?;
        self.locks.with(&target.real, || {
            let found = std::fs::metadata(&target.real).ok();
            let write = || save.write(&self.state_dir, &target, found.is_some());
            match &found {
                // A file with several names is still one file.
                Some(file) if file.nlink() > 1 => {
                    let key = format!("{}:{}", file.dev(), file.ino());
                    self.locks.with(&key, write)
                }
                _ => write(),
            }
        })
    }
}
