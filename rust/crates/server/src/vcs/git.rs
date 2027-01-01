//! Runs git the way the original server does.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

/// Ends a read that waits on a dead mount or a hung filter.
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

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

#[derive(Debug, Default)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    /// More was printed than was asked for.
    pub truncated: bool,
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

/// Failures the original tells apart by what git printed.
struct Rules {
    reasons: Vec<(Regex, String)>,
    checkout: Vec<(Regex, String)>,
    pull: Vec<(Regex, String)>,
    fetch: Vec<(Regex, String)>,
    ref_lock: Vec<(Regex, String)>,
    ref_move: Vec<(Regex, String)>,
    details: Value,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let git: Value = serde_json::from_str(contract::GIT_JSON).expect("git.json parses");
    let rules = |name: &str| {
        let text = |rule: &Value, field: &str| rule[field].as_str().unwrap_or_default().to_owned();
        let rules = git[name].as_array().into_iter().flatten();
        rules
            .map(|rule| {
                let flags = text(rule, "flags");
                let pattern = RegexBuilder::new(&text(rule, "pattern"))
                    .case_insensitive(flags.contains('i'))
                    .multi_line(flags.contains('m'))
                    .build()
                    .expect("a valid pattern");
                (pattern, text(rule, "value"))
            })
            .collect()
    };
    Rules {
        reasons: rules("reasons"),
        checkout: rules("checkout"),
        pull: rules("pull"),
        fetch: rules("fetch"),
        ref_lock: rules("refLock"),
        ref_move: rules("refMove"),
        details: git["reasonDetails"].clone(),
    }
});

pub enum Rule {
    Checkout,
    Pull,
    Fetch,
    RefLock,
    RefMove,
}

/// The message for a failure git printed, if it is a known one.
pub fn told(rule: Rule, stderr: &str) -> Option<&'static str> {
    let rules = match rule {
        Rule::Checkout => &RULES.checkout,
        Rule::Pull => &RULES.pull,
        Rule::Fetch => &RULES.fetch,
        Rule::RefLock => &RULES.ref_lock,
        Rule::RefMove => &RULES.ref_move,
    };
    let found = rules.iter().find(|(pattern, _)| pattern.is_match(stderr));
    found.map(|(_, message)| message.as_str())
}

pub fn reason_detail(reason: &str) -> Option<&'static str> {
    RULES.details[reason].as_str()
}

/// Why git refused, told from its own messages and not from a hook's.
pub fn reason(stderr: &str) -> Option<&'static str> {
    static COLOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("\u{1b}\\[[0-9;]*m").expect("a valid pattern"));
    static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:fatal|error):|^!\s|^\s+!\s",
            r"|(?i:Permission denied \((?:publickey|password|keyboard-interactive)",
            r"|Permission denied, please try again|Host key verification failed)",
        ))
        .expect("a valid pattern")
    });
    static NO_COMMIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?im)^error: .+(?:, not a commit|expected commit type)")
            .expect("a valid pattern")
    });
    let plain = COLOR.replace_all(stderr, "");
    let lines: Vec<&str> = plain
        .lines()
        .filter(|line| !line.starts_with("remote:") && DIAGNOSTIC.is_match(line))
        .collect();
    let said = lines.join("\n");
    if said.is_empty() {
        return None;
    }
    let lower = said.to_lowercase();
    if lower.contains("not a git repository")
        || lower.contains("gitfile does not point to a valid repository")
    {
        return Some("not_a_repository");
    }
    let mut reasons = RULES.reasons.iter();
    let found = reasons.find(|(pattern, reason)| {
        pattern.is_match(&said) && !(reason == "ref_not_found" && NO_COMMIT.is_match(&said))
    });
    found.map(|(_, reason)| reason.as_str())
}

/// The error for a command that failed, with what can be done about it.
pub fn failed(
    operation: &str,
    cwd: &str,
    args: &[&str],
    output: &Output,
    detail: Option<&str>,
) -> GitError {
    let reason = reason(&output.stderr);
    let known = reason.and_then(|reason| RULES.details[reason].as_str());
    let detail = detail
        .or(known)
        .unwrap_or("Git command exited with a non-zero status.");
    let mut failure = refused(operation, cwd, args, output, detail);
    if let (Some(reason), Some(fields)) = (reason, failure.error.as_object_mut()) {
        fields.insert("reason".into(), reason.into());
    }
    failure
}

#[derive(Default)]
pub struct Input<'a> {
    pub stdin: Option<String>,
    pub index: Option<&'a Path>,
    pub timeout: Option<Duration>,
    /// Keeps this many bytes of what git prints and ends it there.
    pub keep: Option<usize>,
    pub env: &'a [(&'a str, &'a str)],
    pub watch: Option<&'a Watch<'a>>,
}

/// Someone who follows a program while it runs and may end it.
pub struct Watch<'a> {
    pub stop: &'a AtomicBool,
    /// Told each line of the program's progress.
    pub line: &'a (dyn Fn(&str) + Sync),
}

/// Why a program gave no answer.
pub enum Stopped {
    NotStarted(std::io::Error),
    TimedOut,
    TooMuch,
    /// Whoever watched it ended it.
    Ended,
}

/// Runs a program to its end, or to the first limit it reaches.
pub fn execute(
    command: &mut Command,
    stdin: Option<String>,
    timeout: Duration,
    keep: Option<usize>,
) -> Result<Output, Stopped> {
    execute_watched(command, stdin, timeout, keep, None)
}

fn execute_watched(
    command: &mut Command,
    stdin: Option<String>,
    timeout: Duration,
    keep: Option<usize>,
    watch: Option<&Watch<'_>>,
) -> Result<Output, Stopped> {
    if watch.is_some() {
        // A group of its own, so that its hooks can be ended with it.
        command.process_group(0);
    }
    let is_stopped = || watch.is_some_and(|watch| watch.stop.load(Relaxed));
    let mut child = command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(Stopped::NotStarted)?;
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(stdout), Some(stderr)) = (pipes.1, pipes.2) else {
        return Err(Stopped::TimedOut);
    };
    let deadline = Instant::now() + timeout;
    let enough = AtomicBool::new(false);
    let (stdout, stderr, code) = std::thread::scope(|scope| {
        let stdout = scope.spawn(|| match watch {
            Some(watch) => read_lines(stdout, watch.line),
            None => read(stdout, keep, &enough),
        });
        let stderr = scope.spawn(|| match watch {
            Some(watch) => read_lines(stderr, watch.line),
            None => read(stderr, keep, &AtomicBool::new(false)),
        });
        if let (Some(mut pipe), Some(text)) = (pipes.0, stdin) {
            // git may exit before it has read everything.
            scope.spawn(move || drop(pipe.write_all(text.as_bytes())));
        }
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if enough.load(Relaxed) => {
                    end(&mut child);
                    break Some(0);
                }
                Ok(None) if is_stopped() => {
                    end_group(&mut child);
                    break None;
                }
                Ok(None) if Instant::now() < deadline => {}
                _ => {
                    end(&mut child);
                    break None;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        (stdout.join().ok(), stderr.join().ok(), code)
    });
    let code = code.ok_or_else(|| match is_stopped() {
        true => Stopped::Ended,
        false => Stopped::TimedOut,
    })?;
    let (Some(Some(stdout)), Some(Some(stderr))) = (stdout, stderr) else {
        return Err(Stopped::TooMuch);
    };
    Ok(Output {
        code: if stdout.1 { 0 } else { code },
        truncated: stdout.1,
        stdout: stdout.0,
        stderr: stderr.0,
    })
}

/// Ends a program that has a group of its own, and what it started.
fn end_group(child: &mut Child) {
    let group = -(child.id() as libc::pid_t);
    // SAFETY: the child has not been waited for, so the group is still its own.
    unsafe { libc::kill(group, libc::SIGTERM) };
    end(child);
    // SAFETY: whoever is left of the group still holds its id.
    unsafe { libc::kill(group, libc::SIGKILL) };
}

/// The same as `read` for what is followed line by line. A line of progress
/// ends with a carriage return. What is too much is followed but not kept.
fn read_lines(mut pipe: impl Read, line: &dyn Fn(&str)) -> Option<(String, bool)> {
    let (mut kept, mut open) = (Vec::new(), Vec::new());
    let mut chunk = [0; 8192];
    loop {
        let count = pipe.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        let bytes = &chunk[..count];
        let room = MAX_OUTPUT_BYTES.saturating_sub(kept.len());
        kept.extend_from_slice(&bytes[..count.min(room)]);
        for byte in bytes {
            match byte {
                b'\r' | b'\n' => line(&String::from_utf8_lossy(&std::mem::take(&mut open))),
                byte if open.len() < 64 * 1024 => open.push(*byte),
                _ => {}
            }
        }
    }
    if !open.is_empty() {
        line(&String::from_utf8_lossy(&open));
    }
    Some((text(&kept, true), false))
}

/// Asks a program to end, so that git removes its locks, then makes it.
pub(super) fn end(child: &mut Child) {
    // SAFETY: the child has not been waited for, so the id is still its own.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Everything a pipe holds, or nothing when it is too much. The rest is still
/// drained, so the program can end.
fn read(mut pipe: impl Read, keep: Option<usize>, enough: &AtomicBool) -> Option<(String, bool)> {
    let limit = keep.unwrap_or(MAX_OUTPUT_BYTES);
    let mut bytes = Vec::new();
    let mut head = pipe.by_ref().take(limit as u64 + 1);
    head.read_to_end(&mut bytes).ok()?;
    let more = bytes.len() > limit;
    if more {
        enough.store(keep.is_some(), Relaxed);
        std::io::copy(&mut pipe, &mut std::io::sink()).ok()?;
        keep?;
        bytes.truncate(limit);
    }
    Some((text(&bytes, more), more))
}

/// What git printed. A cut can fall inside a letter, which is then left out.
pub(super) fn text(bytes: &[u8], cut: bool) -> String {
    let whole = match std::str::from_utf8(bytes) {
        Err(error) if cut && error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    };
    String::from_utf8_lossy(whole).into_owned()
}

pub struct Git<'a> {
    pub cwd: &'a str,
    /// Repositories around the server's own files are not looked for.
    pub ceiling: Option<&'a Path>,
}

impl Git<'_> {
    /// The same repository, seen from another of its folders.
    pub fn at<'a>(&'a self, cwd: &'a str) -> Git<'a> {
        Git {
            cwd,
            ceiling: self.ceiling,
        }
    }

    pub(super) fn command(&self, args: &[&str]) -> Command {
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
        if let Some(ceiling) = self.ceiling {
            let mut ceilings = ceiling.to_string_lossy().into_owned();
            if let Some(more) = inherited("GIT_CEILING_DIRECTORIES").filter(|more| !more.is_empty())
            {
                ceilings = format!("{ceilings}:{more}");
            }
            command.env("GIT_CEILING_DIRECTORIES", ceilings);
        }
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
        command.envs(input.env.iter().copied());
        let timeout = input.timeout.unwrap_or(TIMEOUT);
        let done = execute_watched(&mut command, input.stdin, timeout, input.keep, input.watch);
        done.map_err(|stopped| {
            let (detail, missing_folder) = match stopped {
                Stopped::NotStarted(cause) => (
                    "Failed to spawn Git process.",
                    matches!(cause.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                        && !Path::new(self.cwd).is_dir(),
                ),
                Stopped::TimedOut => ("Git command timed out.", false),
                Stopped::TooMuch => ("Git output exceeded its limit.", false),
                Stopped::Ended => ("Git command was stopped.", false),
            };
            let mut failure = error(operation, self.cwd, detail);
            if let Some(fields) = failure.error.as_object_mut() {
                fields.insert("argumentCount".into(), args.len().into());
            }
            GitError {
                missing_folder,
                ..failure
            }
        })
    }

    /// Runs git and takes any exit but 0 for a failure.
    pub fn check(&self, operation: &str, args: &[&str]) -> Result<Output, GitError> {
        self.check_with(operation, args, Input::default(), None)
    }

    pub fn check_with(
        &self,
        operation: &str,
        args: &[&str],
        input: Input<'_>,
        detail: Option<&str>,
    ) -> Result<Output, GitError> {
        let output = self.run_with(operation, args, input)?;
        if output.ok() {
            Ok(output)
        } else {
            Err(failed(operation, self.cwd, args, &output, detail))
        }
    }

    /// Whether a command that only answers yes or no says yes.
    pub fn is(&self, operation: &str, args: &[&str]) -> Result<bool, GitError> {
        Ok(self.run(operation, args)?.ok())
    }
}

/// Trims what git pads its lines with, and no other whitespace a name may hold.
pub fn trim(text: &str) -> &str {
    text.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}'))
}
