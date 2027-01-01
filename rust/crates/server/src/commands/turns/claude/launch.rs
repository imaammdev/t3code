//! How a conversation with Claude is opened: what the program is started with
//! and what it is told first.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::*;
use crate::paths;
use crate::providers::claude::args::{self, Flags};
use crate::providers::claude::catalog::Choice;
use crate::providers::claude::{DATA, Setup};

/// What the program may do by itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub mode: String,
    pub may_skip: bool,
}

impl Policy {
    pub fn of(thread: &Value, launch_args: &str) -> Self {
        let mut flags = args::flags(launch_args);
        let skips = args::take(&mut flags, "dangerously-skip-permissions").is_some();
        let named = args::take(&mut flags, "permission-mode").flatten();
        let own = match (&thread["interactionMode"], &thread["runtimeMode"]) {
            (plan, _) if plan == "plan" => "plan",
            (_, mode) => match thread::text(mode) {
                "approval-required" => "default",
                "auto-accept-edits" => "acceptEdits",
                "auto" => "auto",
                _ => "bypassPermissions",
            },
        };
        let mode = match named {
            Some(mode) => mode,
            None if skips => "bypassPermissions".to_owned(),
            None => own.to_owned(),
        };
        Self {
            may_skip: skips || own == "bypassPermissions",
            mode,
        }
    }
}

/// Everything that tells one start of the program from another.
pub struct Launch<'a> {
    pub setup: &'a Setup,
    pub policy: &'a Policy,
    pub choice: &'a Choice,
    pub cwd: &'a str,
    /// Where files that come with messages are kept.
    pub attachments: &'a str,
    pub native: &'a str,
    pub resumes: bool,
}

/// What the user's own words for the program hold, apart from the plain flags.
struct Own {
    flags: Flags,
    settings: Map<String, Value>,
    /// A file with settings, or something else that is no set of them.
    unread: Option<String>,
}

fn own(launch_args: &str, cwd: &str) -> Own {
    let mut flags = args::flags(launch_args);
    for name in [
        "add-dir",
        "plugin-dir",
        "permission-mode",
        "dangerously-skip-permissions",
        "append-system-prompt",
        "append-system-prompt-file",
    ] {
        args::take(&mut flags, name);
    }
    let given = args::take(&mut flags, "settings").flatten();
    let text = given
        .as_ref()
        .map(|given| match js_trim(given).starts_with('{') {
            true => given.clone(),
            false => {
                let file = paths::resolve(cwd, &paths::expand_home(given));
                std::fs::read_to_string(file).unwrap_or_default()
            }
        });
    let read = text.and_then(|text| serde_json::from_str::<Value>(&text).ok());
    match read {
        Some(Value::Object(settings)) => Own {
            flags,
            settings,
            unread: None,
        },
        _ => Own {
            flags,
            settings: Map::new(),
            unread: given,
        },
    }
}

impl Launch<'_> {
    pub fn args(&self) -> Vec<String> {
        let words = &self.setup.launch_args;
        let Own {
            mut flags,
            mut settings,
            unread,
        } = own(words, self.cwd);
        let shows = args::take(&mut flags, "thinking-display").flatten();
        let thinks = self.choice.settings["alwaysThinkingEnabled"] != false
            && settings.get("alwaysThinkingEnabled") != Some(&Value::Bool(false));
        let shows = shows.or_else(|| thinks.then(|| "summarized".to_owned()));
        let is_summarized = shows.as_deref() == Some("summarized");
        let mut args: Vec<String> = ["--output-format", "stream-json", "--verbose"]
            .into_iter()
            .chain(["--input-format", "stream-json"])
            .map(str::to_owned)
            .collect();
        let mut push = |arg: String| args.push(arg);
        if is_summarized {
            push("--thinking=adaptive".into());
            push("--thinking-display=summarized".into());
        }
        if let Some(effort) = &self.choice.effort {
            push(format!("--effort={effort}"));
        }
        push(format!("--model={}", self.choice.model));
        push("--permission-prompt-tool=stdio".into());
        if self.resumes {
            push(format!("--resume={}", self.native));
        }
        push("--tools=default".into());
        push(format!("--permission-mode={}", self.policy.mode));
        if self.policy.may_skip {
            push("--allow-dangerously-skip-permissions".into());
        }
        push("--include-partial-messages".into());
        let folders = args::values(words, "--add-dir", true);
        let own = folders.iter().map(String::as_str);
        for folder in [self.cwd, self.attachments].into_iter().chain(own) {
            push(format!("--add-dir={folder}"));
        }
        for plugin in args::values(words, "--plugin-dir", false) {
            push(format!("--plugin-dir={plugin}"));
        }
        if !self.resumes {
            push(format!("--session-id={}", self.native));
        }
        if let Some(shows) = shows {
            flags.push(("thinking-display".into(), Some(shows)));
        }
        for (name, value) in flags {
            match value {
                None => push(format!("--{name}")),
                Some(value) if value.len() > 1 && value.starts_with('-') => {
                    push(format!("--{name}={value}"));
                }
                Some(value) => {
                    push(format!("--{name}"));
                    push(value);
                }
            }
        }
        push("--settings".into());
        // A file the user names is read by the program itself when it cannot be read here.
        if let Some(unread) = unread {
            push(unread);
            return args;
        }
        let chosen = self.choice.settings.as_object().into_iter().flatten();
        settings.extend(chosen.map(|(name, value)| (name.clone(), value.clone())));
        let mut env = match settings.remove("env") {
            Some(Value::Object(env)) => env,
            _ => Map::new(),
        };
        if let Some(family) = &self.choice.pinned {
            let name = format!("ANTHROPIC_DEFAULT_{}_MODEL", family.to_uppercase());
            env.insert(name, family.as_str().into());
        }
        if let Some(at) = &self.setup.compact_at {
            if let Ok(at) = at.parse::<u64>() {
                settings.insert("autoCompactWindow".into(), at.into());
            }
            env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), at.as_str().into());
        }
        if !env.is_empty() {
            settings.insert("env".into(), env.into());
        }
        if is_summarized {
            settings.insert("showThinkingSummaries".into(), true.into());
        }
        match settings.is_empty() {
            true => drop(args.pop()),
            false => args.push(Value::Object(settings).to_string()),
        }
        args
    }

    pub fn env(&self, thread: &str) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1".to_owned()),
            ("CLAUDE_CODE_STARTUP_FAILURE_RESULTS", "1".to_owned()),
            ("CLAUDE_CODE_TASK_LIST_ID", thread.to_owned()),
            ("T3CODE_THREAD_ID", thread.to_owned()),
            ("T3CODE_CLAUDE_CLI", Uuid::new_v4().to_string()),
        ];
        let name = "MCP_CONNECTION_NONBLOCKING";
        if self.resumes && self.setup.variable(name).is_none() {
            env.push((name, "0".to_owned()));
        }
        env
    }

    /// The first call, which opens the conversation.
    pub fn hello(&self, title: &Value) -> Value {
        let mut flags = args::flags(&self.setup.launch_args);
        let file = args::take(&mut flags, "append-system-prompt-file").flatten();
        let file = file.and_then(|file| {
            let file = paths::resolve(self.cwd, &paths::expand_home(&file));
            let text = std::fs::read_to_string(Path::new(&file)).ok()?;
            Some(text.strip_suffix('\n').unwrap_or(&text).to_owned())
        });
        let text = args::take(&mut flags, "append-system-prompt").flatten();
        let told = Some(thread::text(&DATA["instructions"]).to_owned());
        let parts: Vec<String> = [told, file, text]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect();
        json!({
            "subtype": "initialize",
            "hooks": { "Stop": [{ "hookCallbackIds": ["hook_0"] }] },
            "appendSystemPrompt": parts.join("\n\n"),
            "title": title,
            "promptSuggestions": true,
            "supportedDialogKinds": ["resume_return"],
        })
    }
}

/// Whether the program can take up a choice while it runs.
pub fn can_switch(from: &Choice, to: &Choice) -> bool {
    let thinking = |choice: &Choice| choice.settings["alwaysThinkingEnabled"].clone();
    thinking(from) == thinking(to)
        && (to.effort.is_some() || from.effort.is_none())
        && from.pinned == to.pinned
}

/// The settings that change with a choice.
pub fn flag_settings(choice: &Choice) -> Value {
    let mut settings = json!({});
    if let Some(effort) = &choice.effort {
        settings["effortLevel"] = effort.as_str().into();
    }
    for name in ["fastMode", "ultracode"] {
        settings[name] = choice.settings[name].clone();
    }
    settings
}

/// A message as it is sent, with an effort that is asked for in words.
pub fn worded(text: &str, effort: Option<&str>) -> String {
    let text = js_trim(text);
    let asks = effort == Some("ultrathink")
        && !text.is_empty()
        && !super::super::steer::is_slash_command(text)
        && !text.starts_with("Ultrathink:");
    match asks {
        true => format!("Ultrathink:\n{text}"),
        false => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_of(launch_args: &str, mode: &str) -> Vec<String> {
        let setup = Setup::of(&json!({ "config": {
            "launchArgs": launch_args, "homePath": "/nowhere", "autoCompactWindow": "150000",
        }}));
        let choice = Choice {
            model: "claude-sonnet-5".into(),
            effort: Some("high".into()),
            prompt_effort: None,
            settings: json!({}),
            pinned: None,
        };
        let thread = json!({ "runtimeMode": mode, "interactionMode": "default" });
        let launch = Launch {
            setup: &setup,
            policy: &Policy::of(&thread, launch_args),
            choice: &choice,
            cwd: "/work",
            attachments: "/files",
            native: "one",
            resumes: false,
        };
        launch.args()
    }

    #[test]
    fn what_the_user_adds_goes_along() {
        let args = args_of(r#"--add-dir /more --chrome --settings '{"a":1}'"#, "auto");
        let has = |arg: &str| args.iter().any(|known| known == arg);
        assert!(has("--add-dir=/more") && has("--chrome") && has("--permission-mode=auto"));
        assert!(!has("--allow-dangerously-skip-permissions"));
        assert_eq!(
            args.last().expect("settings"),
            r#"{"a":1,"autoCompactWindow":150000,"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"150000"},"showThinkingSummaries":true}"#
        );
    }

    #[test]
    fn a_mode_the_user_names_counts() {
        let args = args_of("--dangerously-skip-permissions", "approval-required");
        assert!(args.contains(&"--permission-mode=bypassPermissions".to_owned()));
        assert!(args.contains(&"--allow-dangerously-skip-permissions".to_owned()));
        assert_eq!(worded(" go ", Some("ultrathink")), "Ultrathink:\ngo");
        assert_eq!(worded("/compact", Some("ultrathink")), "/compact");
    }
}
