//! Runs git the way the original server does.

use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Ends a read that waits on a dead mount or a hung filter.
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Variables that would point git at another repository than the folder's own.
const REDIRECTS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

/// A folder in a project can pose as a bare repository whose config runs
/// commands, so only a named one is opened. A read starts no clean-up either.
const CONFIG: [(&str, &str); 4] = [
    ("safe.bareRepository", "explicit"),
    ("maintenance.auto", "false"),
    ("gc.auto", "0"),
    ("fetch.hideRefs", "worktrees"),
];

/// Keeps a repository's own config from naming a program to run during a read.
pub const HARDENED: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// A `GitCommandError` as clients read it.
#[derive(Debug)]
pub struct GitError {
    pub error: Value,
    /// The folder git was to run in does not exist.
    pub missing_folder: bool,
}

pub fn error(operation: &str, cwd: &str, detail: &str) -> GitError {
    GitError {
        error: json!({
            "_tag": "GitCommandError",
            "operation": operation,
            "command": "git",
            "cwd": cwd,
            "detail": detail,
        }),
        missing_folder: false,
    }
}

/// The error for a command that ran and said no.
pub fn refused(
    operation: &str,
    cwd: &str,
    args: &[&str],
    output: &Output,
    detail: &str,
) -> GitError {
    let length = |text: &str| text.encode_utf16().count();
    GitError {
        error: json!({
            "_tag": "GitCommandError",
            "operation": operation,
            "command": "git",
            "cwd": cwd,
            "argumentCount": args.len(),
            "exitCode": output.code,
            "stdoutLength": length(&output.stdout),
            "stderrLength": length(&output.stderr),
            "detail": detail,
        }),
        missing_folder: false,
    }
}

#[derive(Default)]
pub struct Input<'a> {
    pub stdin: Option<String>,
    pub index: Option<&'a Path>,
}

pub struct Git<'a> {
    pub cwd: &'a str,
    /// Repositories around the server's own files are not looked for.
    pub ceiling: &'a Path,
}

impl Git<'_> {
    /// The same repository, seen from another of its folders.
    pub fn at<'a>(&'a self, cwd: &'a str) -> Git<'a> {
        Git {
            cwd,
            ceiling: self.ceiling,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.args(args).current_dir(self.cwd);
        for name in REDIRECTS {
            command.env_remove(name);
        }
        if args.first() == Some(&"config") {
            command.env_remove("GIT_CONFIG");
        }
        let inherited = |name: &str| std::env::var(name).ok();
        let first: usize = inherited("GIT_CONFIG_COUNT")
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
        for (index, (key, value)) in CONFIG.iter().enumerate() {
            let index = first + index;
            command.env(format!("GIT_CONFIG_KEY_{index}"), key);
            command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
        command.env("GIT_CONFIG_COUNT", (first + CONFIG.len()).to_string());
        let mut ceilings = self.ceiling.to_string_lossy().into_owned();
        if let Some(more) = inherited("GIT_CEILING_DIRECTORIES").filter(|more| !more.is_empty()) {
            ceilings = format!("{ceilings}:{more}");
        }
        command.env("GIT_CEILING_DIRECTORIES", ceilings);
        command.env("GIT_OPTIONAL_LOCKS", "0");
        // Answers are told apart by their text, so it must not be translated.
        command.env("LANGUAGE", "C");
        command
    }

    pub fn run(&self, operation: &str, args: &[&str]) -> Result<Output, GitError> {
        self.run_with(operation, args, Input::default())
    }

    pub fn run_with(
        &self,
        operation: &str,
        args: &[&str],
        input: Input<'_>,
    ) -> Result<Output, GitError> {
        let mut command = self.command(args);
        if let Some(index) = input.index {
            command.env("GIT_INDEX_FILE", index);
        }
        let stdin = if input.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let started = command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = started.map_err(|cause| GitError {
            missing_folder: matches!(cause.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                && !Path::new(self.cwd).is_dir(),
            ..error(operation, self.cwd, "Failed to start git.")
        })?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdout), Some(stderr)) = (pipes.1, pipes.2) else {
            return Err(error(operation, self.cwd, "Failed to read from git."));
        };
        let deadline = Instant::now() + TIMEOUT;
        let (stdout, stderr, code) = std::thread::scope(|scope| {
            let stdout = scope.spawn(|| read(stdout));
            let stderr = scope.spawn(|| read(stderr));
            if let (Some(mut pipe), Some(text)) = (pipes.0, input.stdin) {
                // git may exit before it has read everything.
                scope.spawn(move || drop(pipe.write_all(text.as_bytes())));
            }
            let code = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status.code(),
                    Ok(None) if Instant::now() < deadline => {}
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            (
                stdout.join().unwrap_or(None),
                stderr.join().unwrap_or(None),
                code,
            )
        });
        let Some(code) = code else {
            return Err(error(operation, self.cwd, "git did not finish."));
        };
        match (stdout, stderr) {
            (Some(stdout), Some(stderr)) => Ok(Output {
                code,
                stdout,
                stderr,
            }),
            _ => Err(error(
                operation,
                self.cwd,
                "git printed more than can be read.",
            )),
        }
    }

    /// Whether a command that only answers yes or no says yes.
    pub fn is(&self, operation: &str, args: &[&str]) -> Result<bool, GitError> {
        Ok(self.run(operation, args)?.ok())
    }
}

/// Everything a pipe holds, or nothing when it is too much. The rest is still
/// drained, so the program can end.
fn read(mut pipe: impl Read) -> Option<String> {
    let mut bytes = Vec::new();
    pipe.by_ref()
        .take(MAX_OUTPUT_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let more = std::io::copy(&mut pipe, &mut std::io::sink()).ok()?;
    (more == 0).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// Trims what git pads its lines with, and no other whitespace a name may hold.
pub fn trim(text: &str) -> &str {
    text.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}'))
}
