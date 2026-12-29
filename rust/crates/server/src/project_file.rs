//! `projects.readFile`: one file for the viewer.
//!
//! A relative path must stay inside the project by its text; where a link in
//! the project leads outside, the file is served read-only. An absolute path is
//! served as asked. The server's own secrets and databases never are.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};
use wire_rpc::{Failure, UnaryResult};

use crate::contract_data::{check_payload, trimmed};
use crate::paths::{self, is_network, is_within, resolve, within_root};

const MAX_BYTES: u64 = 1024 * 1024;

struct Request<'a> {
    cwd: &'a str,
    path: &'a str,
    allow_missing: bool,
    base64: bool,
}

struct Target {
    relative: String,
    /// Absent when the file does not exist and the caller allows that.
    real: Option<String>,
    outside_root: bool,
}

impl Request<'_> {
    fn error(&self, failure: &str, details: Value, name: &str, message: String) -> Failure {
        let mut error = Map::new();
        error.insert("_tag".into(), "ProjectReadFileError".into());
        error.insert("cwd".into(), self.cwd.into());
        error.insert("relativePath".into(), self.path.into());
        error.insert("failure".into(), failure.into());
        if let Value::Object(details) = details {
            error.extend(details);
        }
        error.insert(
            "message".into(),
            format!(
                "Failed to read workspace file '{}' in '{}'.",
                self.path, self.cwd
            )
            .into(),
        );
        error.insert("cause".into(), json!({ "name": name, "message": message }));
        Failure::Fail(Value::Object(error))
    }

    fn outside_root(&self) -> Failure {
        self.error(
            "workspace_path_outside_root",
            Value::Null,
            "WorkspacePathOutsideRootError",
            format!(
                "Workspace file path must be relative to the project root: {}",
                self.path
            ),
        )
    }

    fn operation(
        &self,
        operation: &str,
        operation_path: &str,
        resolved: &str,
        cause: String,
    ) -> Failure {
        let mut failure = self.error(
            "operation_failed",
            json!({
                "resolvedPath": resolved,
                "operation": operation,
                "operationPath": operation_path,
            }),
            "WorkspaceFileSystemOperationError",
            format!(
                "Workspace file operation '{operation}' failed at '{operation_path}' for \
                 resolved path '{resolved}' (requested as '{}' in '{}').",
                self.path, self.cwd
            ),
        );
        if let Failure::Fail(error) = &mut failure {
            error["cause"]["cause"] = json!({ "name": "Error", "message": cause });
        }
        failure
    }

    fn may_be_absent(&self, error: &std::io::Error) -> bool {
        self.allow_missing && error.kind() == ErrorKind::NotFound
    }

    fn target(&self) -> Result<Target, Failure> {
        let host_path = paths::expand_home(self.path);
        if is_network(&host_path) && !is_within(&resolve(&host_path, ""), &resolve(self.cwd, "")) {
            return Err(self.outside_root());
        }
        if host_path.starts_with('/') {
            // Only a network path is resolved first: elsewhere that would
            // change where `link/..` leads.
            let absolute = if is_network(&host_path) {
                resolve(&host_path, "")
            } else {
                host_path
            };
            let real = match paths::real(&absolute) {
                Ok(real) => Some(real),
                Err(error) if self.may_be_absent(&error) => None,
                Err(error) => {
                    let cause = node_error(&error, "realpath", Some(&absolute));
                    return Err(self.operation("realpath-target", &absolute, &absolute, cause));
                }
            };
            return Ok(Target {
                relative: self.path.to_owned(),
                real,
                outside_root: false,
            });
        }

        let target = within_root(self.cwd, self.path).ok_or_else(|| self.outside_root())?;
        let absolute = target.absolute;
        let named_root = resolve(self.cwd, "");
        let root = match paths::real(&named_root) {
            Ok(root) => root,
            Err(error) if self.may_be_absent(&error) => {
                return Ok(Target {
                    relative: target.relative,
                    real: None,
                    outside_root: false,
                });
            }
            Err(error) => {
                let cause = node_error(&error, "realpath", Some(&named_root));
                let operation = "realpath-workspace-root";
                return Err(self.operation(operation, self.cwd, &absolute, cause));
            }
        };
        let (real, exists) = self
            .real_or_nearest(&absolute)
            .map_err(|cause| self.operation("realpath-target", &absolute, &absolute, cause))?;
        let outside_root = !is_within(&real, &root);
        if outside_root && is_network(&real) {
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
            relative: target.relative,
            real: exists.then_some(real),
            outside_root,
        })
    }

    /// Where a path really leads. For one that may be missing, where its
    /// nearest existing folder does; a link that leads nowhere is an error.
    fn real_or_nearest(&self, absolute: &str) -> Result<(String, bool), String> {
        let mut candidate = Path::new(absolute);
        loop {
            let named = candidate.to_string_lossy();
            match paths::real(&named) {
                Ok(real) => {
                    let below = paths::relative(&named, absolute);
                    return Ok((resolve(&real, &below), below.is_empty()));
                }
                Err(error) => {
                    let failed = node_error(&error, "realpath", Some(&named));
                    if !self.may_be_absent(&error) {
                        return Err(failed);
                    }
                    match std::fs::symlink_metadata(candidate) {
                        Ok(_) => return Err(failed),
                        Err(cause) if cause.kind() != ErrorKind::NotFound => {
                            return Err(node_error(&cause, "lstat", Some(&named)));
                        }
                        Err(_) => candidate = candidate.parent().ok_or(failed)?,
                    }
                }
            }
        }
    }

    fn read(&self, state_dir: &Path) -> UnaryResult {
        let target = self.target()?;
        let absent = json!({
            "relativePath": target.relative,
            "contents": "",
            "byteLength": 0,
            "truncated": false,
            "exists": false,
        });
        let Some(real) = target.real else {
            return Ok(absent);
        };
        if paths::is_server_internal(state_dir, &real) {
            return Err(self.outside_root());
        }
        // Without O_NONBLOCK, opening a named pipe would wait for a writer.
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&real);
        let file = match opened {
            Ok(file) => file,
            Err(error) if self.may_be_absent(&error) => return Ok(absent),
            Err(error) => {
                let cause = node_error(&error, "open", Some(&real));
                return Err(self.operation("open", &real, &real, cause));
            }
        };
        let metadata = file.metadata().map_err(|error| {
            self.operation("stat", &real, &real, node_error(&error, "fstat", None))
        })?;
        if !metadata.is_file() {
            return Err(self.error(
                "path_not_file",
                json!({ "resolvedPath": real }),
                "WorkspacePathNotFileError",
                format!(
                    "Workspace path '{}' in '{}' is not a file: {real}",
                    self.path, self.cwd
                ),
            ));
        }
        let size = metadata.len();
        let truncated = size > MAX_BYTES;
        let mut bytes = Vec::with_capacity(size.min(MAX_BYTES) as usize);
        file.take(size.min(MAX_BYTES))
            .read_to_end(&mut bytes)
            .map_err(|error| {
                self.operation("read", &real, &real, node_error(&error, "read", None))
            })?;
        let contents = if self.base64 {
            STANDARD.encode(&bytes)
        } else {
            text(&bytes, truncated).ok_or_else(|| {
                self.error(
                    "binary_file",
                    json!({ "resolvedPath": real }),
                    "WorkspaceBinaryFileError",
                    format!(
                        "Workspace file '{}' in '{}' is binary and cannot be previewed as text.",
                        self.path, self.cwd
                    ),
                )
            })?
        };
        let mut answer = json!({
            "relativePath": target.relative,
            "contents": contents,
            "byteLength": if truncated { size } else { bytes.len() as u64 },
            "truncated": truncated,
        });
        if target.outside_root {
            answer["readOnly"] = true.into();
        }
        Ok(answer)
    }
}

/// What Node says when a file operation fails.
fn node_error(error: &std::io::Error, call: &str, file: Option<&str>) -> String {
    let reason = match error.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT: no such file or directory",
        Some(libc::ENOTDIR) => "ENOTDIR: not a directory",
        Some(libc::EACCES) => "EACCES: permission denied",
        Some(libc::EPERM) => "EPERM: operation not permitted",
        Some(libc::ELOOP) => "ELOOP: too many symbolic links encountered",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG: name too long",
        Some(libc::EISDIR) => "EISDIR: illegal operation on a directory",
        Some(libc::EMFILE) => "EMFILE: too many open files",
        Some(libc::EIO) => "EIO: i/o error",
        _ => "UNKNOWN: unknown error",
    };
    match file {
        Some(file) => format!("{reason}, {call} '{file}'"),
        None => format!("{reason}, {call}"),
    }
}

/// UTF-8 text without its byte order mark, or nothing when it is not text. A
/// character split by the read limit is dropped.
fn text(bytes: &[u8], truncated: bool) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    Some(text.strip_prefix('\u{feff}').unwrap_or(text).to_owned())
}

pub fn read(state_dir: &Path, payload: &Value) -> UnaryResult {
    check_payload("projects.readFile", payload)?;
    Request {
        cwd: trimmed(payload, &["cwd"])?,
        path: payload["relativePath"].as_str().unwrap_or_default(),
        allow_missing: payload["allowMissing"] == true,
        base64: payload["encoding"] == "base64",
    }
    .read(state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: String,
    }

    impl Fixture {
        /// `project/`, a folder beside it, and a state folder with a key and a database.
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(temp.path()).unwrap();
            for folder in ["project/sub", "outside", "state/secrets"] {
                fs::create_dir_all(root.join(folder)).unwrap();
            }
            for (file, contents) in [
                ("project/a.txt", "inside"),
                ("outside/b.txt", "outside"),
                ("state/secrets/key.bin", "secret"),
                ("state/statev2.sqlite", "rows"),
                ("state/statev2.sqlite-wal", "rows"),
                ("state/settings.json", "{}"),
            ] {
                fs::write(root.join(file), contents).unwrap();
            }
            Self {
                root: root.to_string_lossy().into_owned(),
                _temp: temp,
            }
        }

        fn at(&self, path: &str) -> String {
            format!("{}/{path}", self.root)
        }

        fn link(&self, from: &str, to: &str) {
            symlink(to, self.at(from)).unwrap();
        }

        fn read_with(&self, path: &str, more: Value) -> UnaryResult {
            let mut payload = json!({ "cwd": self.at("project"), "relativePath": path });
            payload
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().cloned().unwrap_or_default());
            read(Path::new(&self.at("state")), &payload)
        }

        fn read(&self, path: &str) -> UnaryResult {
            self.read_with(path, Value::Null)
        }

        fn failure(&self, path: &str) -> String {
            failure(self.read(path))
        }
    }

    fn failure(result: UnaryResult) -> String {
        match result {
            Err(Failure::Fail(error)) => error["failure"].as_str().unwrap().to_owned(),
            other => panic!("expected a typed failure, got {other:?}"),
        }
    }

    #[test]
    fn traversal_out_of_the_project_is_refused() {
        let fixture = Fixture::new();
        for path in [
            "../outside/b.txt",
            "sub/../../outside/b.txt",
            "./../outside/b.txt",
            "../project-other/a.txt",
            "../../../../../../../../etc/hosts",
            "..",
            ".",
            "sub/..",
            "//host/share",
            "\\\\host\\share",
        ] {
            assert_eq!(
                fixture.failure(path),
                "workspace_path_outside_root",
                "{path}"
            );
            // Allowing a missing file does not loosen the check.
            assert_eq!(
                failure(fixture.read_with(path, json!({ "allowMissing": true }))),
                "workspace_path_outside_root",
                "{path}"
            );
        }
        // Walking out and back in stays inside.
        assert_eq!(
            fixture.read("../project/sub/../a.txt").unwrap()["relativePath"],
            "a.txt"
        );
    }

    #[test]
    fn a_link_out_of_the_project_reads_but_only_to_look() {
        let fixture = Fixture::new();
        fixture.link("project/in.txt", "a.txt");
        fixture.link("project/out.txt", "../outside/b.txt");
        fixture.link("project/folder", "../outside");
        assert!(fixture.read("in.txt").unwrap().get("readOnly").is_none());
        for path in ["out.txt", "folder/b.txt"] {
            let answer = fixture.read(path).unwrap();
            assert_eq!(answer["contents"], "outside");
            assert_eq!(answer["readOnly"], true, "{path}");
        }
        // Following a folder link up with `..` is decided by the text alone.
        assert_eq!(
            fixture.failure("folder/../../outside/b.txt"),
            "workspace_path_outside_root"
        );
    }

    #[test]
    fn an_absolute_path_is_served_as_asked() {
        let fixture = Fixture::new();
        let path = fixture.at("outside/b.txt");
        let answer = fixture.read(&path).unwrap();
        assert_eq!(answer["relativePath"], path.as_str());
        assert_eq!(answer["contents"], "outside");
        assert!(answer.get("readOnly").is_none());
    }

    #[test]
    fn the_servers_own_state_is_never_served() {
        let fixture = Fixture::new();
        fixture.link("project/key", "../state/secrets/key.bin");
        fixture.link("project/secrets", "../state/secrets");
        fixture.link("project/state", "../state");
        for path in [
            fixture.at("state/secrets/key.bin"),
            fixture.at("state/secrets"),
            fixture.at("state/statev2.sqlite"),
            fixture.at("state/statev2.sqlite-wal"),
            fixture.at("outside/../state/statev2.sqlite"),
            "key".into(),
            "secrets/key.bin".into(),
            "state/statev2.sqlite".into(),
            "/dev/fd/0".into(),
        ] {
            assert_eq!(
                fixture.failure(&path),
                "workspace_path_outside_root",
                "{path}"
            );
        }
        // Other files beside them are readable, as in the original.
        assert!(fixture.read(&fixture.at("state/settings.json")).is_ok());
        assert!(fixture.read("state/settings.json").is_ok());
    }

    #[test]
    fn a_missing_file_is_an_answer_only_when_allowed() {
        let fixture = Fixture::new();
        fixture.link("project/dangling", "nowhere");
        fixture.link("project/loop", "loop");
        let allow = json!({ "allowMissing": true });
        for path in ["none.txt", "no/such/none.txt", "sub/none.txt"] {
            assert_eq!(fixture.failure(path), "operation_failed");
            let answer = fixture.read_with(path, allow.clone()).unwrap();
            assert_eq!(answer["exists"], false, "{path}");
        }
        for path in ["dangling", "dangling/x", "loop", "a.txt/x"] {
            assert_eq!(
                failure(fixture.read_with(path, allow.clone())),
                "operation_failed",
                "{path}"
            );
        }
    }

    #[test]
    fn only_regular_text_files_are_read_as_text() {
        let fixture = Fixture::new();
        fs::write(fixture.at("project/nul"), b"a\0b").unwrap();
        fs::write(fixture.at("project/latin1"), b"caf\xe9").unwrap();
        assert_eq!(fixture.failure("nul"), "binary_file");
        assert_eq!(fixture.failure("latin1"), "binary_file");
        assert_eq!(fixture.failure("sub"), "path_not_file");
        let answer = fixture
            .read_with("nul", json!({ "encoding": "base64" }))
            .unwrap();
        assert_eq!(answer["contents"], "YQBi");

        // A pipe with no writer must not hold the read.
        let made = std::process::Command::new("mkfifo")
            .arg(fixture.at("project/pipe"))
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(fixture.failure("pipe"), "path_not_file");
    }

    #[test]
    fn a_large_file_is_cut_between_characters() {
        let fixture = Fixture::new();
        let kept = "a".repeat(MAX_BYTES as usize - 1);
        fs::write(fixture.at("project/large"), format!("{kept}é")).unwrap();
        let answer = fixture.read("large").unwrap();
        assert_eq!(answer["truncated"], true);
        assert_eq!(answer["byteLength"], MAX_BYTES + 1);
        assert_eq!(answer["contents"], kept.as_str());
        // Broken text is still refused, cut or not.
        assert_eq!(text(b"\xe9a", true), None);
        assert_eq!(text(b"a\xc3", false), None);
        assert_eq!(text(b"\xef\xbb\xbfa", false).as_deref(), Some("a"));
    }
}
