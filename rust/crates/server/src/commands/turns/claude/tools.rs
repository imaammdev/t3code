//! Claude's tool calls as items of a thread.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::commands::thread;
use crate::contract_data::js_trim;

const SNIPPET: usize = 8000;
/// How much of a call's input is looked through while it is still written.
const SCANNED: usize = 2048;
const COMMANDS: [&str; 3] = ["command", "cmd", "script"];
const FILES: [&str; 5] = ["file_path", "notebook_path", "path", "filename", "fileName"];
const QUERIES: [&str; 6] = ["pattern", "query", "searchTerm", "regex", "grep", "needle"];
const GLOBS: [&str; 6] = [
    "glob",
    "globPattern",
    "glob_pattern",
    "include",
    "filePattern",
    "file_pattern",
];
const TARGETS: [&str; 6] = [
    "path",
    "target_directory",
    "targetDirectory",
    "directory",
    "cwd",
    "root",
];
const IMAGES: [&str; 15] = [
    "apng", "avif", "bmp", "gif", "ico", "heic", "heif", "jfif", "jpeg", "jpg", "png", "svg",
    "tif", "tiff", "webp",
];

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a valid pattern")
}

static MCP: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^mcp__(.+?)__(.+)$"));
static EXIT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:Error: )?Exit code ([0-9]{1,9})(?:\n|$)"));
static BLANKS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\s+"));
static LINKS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[_-]+"));
static FIELD: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?:[{,]\s*)"(file_path|notebook_path|path|filename|fileName|command|cmd|script|pattern|glob|query|url)"\s*:\s*"((?:[^"\\]|\\.)*)""#,
    )
});

/// What a tool gave back.
#[derive(Clone, Debug, Default)]
pub enum Output {
    #[default]
    None,
    Block(Value),
    /// The tool's own record of it, beside what Claude reads.
    Record {
        value: Value,
        text: Value,
    },
}

/// What is known of a call.
#[derive(Clone, Debug)]
pub struct Call {
    pub name: String,
    pub input: Value,
    pub output: Output,
    /// How the message that named the tool presents it.
    pub shown: Value,
}

/// The name of a tool without what its spelling adds.
fn plain(name: &str) -> String {
    let name = name.chars().filter(|sign| !" _-\t".contains(*sign));
    name.collect::<String>().to_lowercase()
}

/// What kind of item shows a tool, and what its use is asked for as.
pub fn kinds(name: &str) -> (&'static str, &'static str) {
    match &*plain(name) {
        "bash" | "powershell" => ("command_execution", "command"),
        "edit" | "multiedit" | "notebookedit" | "write" => ("file_change", "file-change"),
        "webfetch" | "websearch" => ("web_search", "command"),
        "glob" | "grep" | "ls" | "read" => ("dynamic_tool", "file-read"),
        _ => ("dynamic_tool", "command"),
    }
}

/// The first of some fields with a text that is not blank.
pub fn first(input: &Value, names: &[&str]) -> Option<String> {
    let mut texts = names.iter().filter_map(|name| input[*name].as_str());
    texts
        .find(|text| !js_trim(text).is_empty())
        .map(|text| js_trim(text).to_owned())
}

/// The first `length` of the units JavaScript counts.
pub fn cut(text: &str, length: usize) -> &str {
    let mut left = length;
    for (at, sign) in text.char_indices() {
        if sign.len_utf16() > left {
            return &text[..at];
        }
        left -= sign.len_utf16();
    }
    text
}

fn has_images(value: &Value) -> bool {
    let blocks = value.as_array().or_else(|| value["content"].as_array());
    let mut blocks = blocks.into_iter().flatten();
    blocks.any(|block| block["type"] == "image")
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// The text of a content block, or of each of several.
pub fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().filter_map(|block| block["text"].as_str());
            texts.collect::<Vec<_>>().join("\n")
        }
        Value::Null => String::new(),
        other => other["text"]
            .as_str()
            .map_or_else(|| other.to_string(), str::to_owned),
    }
}

impl Output {
    pub fn value(&self) -> Option<Value> {
        let value = match self {
            Self::None => return None,
            Self::Block(value) => value.clone(),
            Self::Record { value, .. } if has_images(value) => value.clone(),
            Self::Record { value, text } if is_empty(value) => text.clone(),
            Self::Record { value, text } if has_images(text) => {
                json!({ "content": text, "structuredContent": value })
            }
            Self::Record { value, .. } => value.clone(),
        };
        Some(value).filter(|value| !value.is_null())
    }

    fn text(&self) -> String {
        match self.value() {
            Some(Value::String(text)) => text,
            Some(value) => value.to_string(),
            None => String::new(),
        }
    }

    fn of_command(&self) -> String {
        let value = self.value().unwrap_or_default();
        let (stdout, stderr) = (value["stdout"].as_str(), value["stderr"].as_str());
        if stdout.is_none() && stderr.is_none() {
            return self.text();
        }
        let shown = |stream: Option<&str>| {
            let text = stream.filter(|text| !js_trim(text).is_empty());
            text.unwrap_or_default().to_owned()
        };
        let (out, err) = (shown(stdout), shown(stderr));
        let between = !out.is_empty() && !err.is_empty() && !out.ends_with('\n');
        let text = format!("{out}{}{err}", if between { "\n" } else { "" });
        match self {
            Self::Record { text: told, .. } if text.is_empty() => text_of(told),
            _ => text,
        }
    }

    fn of_file_change(&self) -> String {
        let Self::Record { value, .. } = self else {
            return self.text();
        };
        let (Some(file), Some(hunks)) = (
            value["filePath"].as_str(),
            value["structuredPatch"].as_array(),
        ) else {
            return self.text();
        };
        let content = value["content"].as_str();
        let is_new = hunks.is_empty() && value["type"] == "create";
        match content.filter(|content| is_new && !content.is_empty()) {
            Some(content) => created(file, content),
            None if hunks.is_empty() => String::new(),
            None => {
                let name = quoted(file);
                format!(
                    "--- {name}\n+++ {name}\n{}",
                    hunks.iter().map(hunk).collect::<String>()
                )
            }
        }
    }

    fn of_web_fetch(&self) -> String {
        match self {
            Self::Record { value, text } if value.is_object() => match value["result"].as_str() {
                Some(result) => result.to_owned(),
                None if text.is_null() => self.text(),
                None => text_of(text),
            },
            _ => self.text(),
        }
    }
}

/// A file's name as git writes it where it holds signs of its own.
fn quoted(name: &str) -> String {
    match name.contains(['"', '\\']) || name.chars().any(char::is_control) {
        true => Value::from(name).to_string(),
        false => name.to_owned(),
    }
}

fn hunk(hunk: &Value) -> String {
    let side = |start: &str, lines: &str| {
        let (start, lines) = (
            hunk[start].as_i64().unwrap_or_default(),
            hunk[lines].as_i64().unwrap_or_default(),
        );
        format!("{},{lines}", if lines == 0 { start - 1 } else { start })
    };
    let lines = hunk["lines"].as_array().into_iter().flatten();
    let lines: String = lines
        .filter_map(Value::as_str)
        .map(|line| format!("{line}\n"))
        .collect();
    let (old, new) = (side("oldStart", "oldLines"), side("newStart", "newLines"));
    format!("@@ -{old} +{new} @@\n{lines}")
}

fn created(file: &str, content: &str) -> String {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut text = format!(
        "diff --git {} {}\nnew file mode 100644\n--- /dev/null\n+++ {}\n@@ -0,0 +1,{} @@\n",
        quoted(&format!("a/{file}")),
        quoted(&format!("b/{file}")),
        quoted(file),
        lines.len()
    );
    for line in lines {
        text.push('+');
        text.push_str(line);
    }
    if !content.ends_with('\n') {
        text.push_str("\n\\ No newline at end of file\n");
    }
    text
}

fn is_search(value: &Value) -> bool {
    value["query"].is_string()
        && value["results"].is_array()
        && value["durationSeconds"].is_number()
}

fn normal(text: &str) -> Option<String> {
    let text = BLANKS.replace_all(js_trim(text), " ").into_owned();
    (!text.is_empty() && text.encode_utf16().count() <= 160).then_some(text)
}

/// The title, icon and source of a tool of a server.
fn presented(name: &str, shown: &Value) -> Value {
    let name = match name.strip_prefix("mcp__claude_ai_") {
        Some(rest) => format!("mcp__{rest}"),
        None => name.to_owned(),
    };
    let parts = MCP.captures(&name);
    let part = |at: usize| normal(parts.as_ref()?.get(at)?.as_str());
    let of = |field: &str| shown[field].as_str().and_then(normal);
    let (server, tool) = (part(1).or_else(|| of("server_display_name")), part(2));
    let title = of("display_name").or_else(|| {
        let tool = tool.filter(|_| server.is_some())?;
        normal(&LINKS.replace_all(&tool, " "))
    });
    let mut presented = json!({});
    if let Some(title) = title {
        presented["title"] = title.into();
    }
    let Some(server) = server else {
        return presented;
    };
    let icon = shown["icon_url"].as_str().filter(|url| {
        url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "https" | "http"))
    });
    let icon = icon.map(|url| json!({ "_tag": "themed-logo", "logoUrl": url }));
    let own = normal(&LINKS.replace_all(&server, " ")).unwrap_or_else(|| server.clone());
    let mut source = json!({
        "key": format!("mcp:{}", server.to_lowercase()),
        "name": of("server_display_name").unwrap_or(own),
        "kind": "integration",
    });
    if let Some(icon) = icon {
        presented["toolIcon"] = icon.clone();
        source["icon"] = icon;
    }
    presented["toolSource"] = source;
    presented
}

fn search_title(input: &Value) -> Option<String> {
    let target = first(input, &TARGETS);
    let target = target.and_then(|target| {
        let mut parts = target.rsplit(['/', '\\']);
        parts
            .find(|part| !part.is_empty() && *part != ".")
            .map(str::to_owned)
    });
    let (query, glob) = (first(input, &QUERIES), first(input, &GLOBS));
    match (query, glob, target) {
        (Some(query), glob, target) => match target.or(glob) {
            Some(scope) => Some(format!("Searched {query} in {scope}")),
            None => Some(format!("Searched {query}")),
        },
        (None, Some(glob), Some(target)) => Some(format!("Searched files {glob} in {target}")),
        (None, Some(glob), None) => Some(format!("Searched files {glob}")),
        (None, None, Some(target)) => Some(format!("Searched in {target}")),
        (None, None, None) => None,
    }
}

impl Call {
    pub fn new(name: &str, input: Value) -> Self {
        Self {
            name: name.to_owned(),
            input,
            output: Output::None,
            shown: Value::Null,
        }
    }

    pub fn file(&self) -> Option<String> {
        first(&self.input, &FILES)
    }

    /// What an item says of the call beside what every item does.
    pub fn describe(&self, status: &str) -> Value {
        let (name, input) = (plain(&self.name), &self.input);
        let presented = presented(&self.name, &self.shown);
        let read = first(input, &["file_path", "path"]).filter(|_| name == "read");
        let skill = first(input, &["skill"]).filter(|_| name == "skill");
        let title = match (&read, &*name) {
            (Some(file), _) => Some(format!("Read {file}")),
            (None, "grep" | "glob" | "ls") => search_title(input),
            _ => skill.map(|skill| format!("Skill: {skill}")),
        };
        let title = title.map_or_else(|| presented["title"].clone(), Value::from);
        let is_bare = status == "running" && is_empty(input);
        let (kind, _) = kinds(&self.name);
        let mut item = json!({ "title": title, "type": kind });
        let text = match kind {
            "command_execution" => self.output.of_command(),
            "file_change" => self.output.of_file_change(),
            _ if name == "webfetch" => self.output.of_web_fetch(),
            _ => self.output.text(),
        };
        match kind {
            "command_execution" => {
                item["input"] = match first(input, &COMMANDS) {
                    Some(command) => command.into(),
                    None if is_bare => "".into(),
                    None => format!("{}: {input}", self.name).into(),
                };
                let about = input["description"].as_str();
                if let Some(about) = about.filter(|about| !js_trim(about).is_empty()) {
                    item["description"] = about.into();
                }
                if let Output::Record { value, .. } = &self.output {
                    let (path, size) = (
                        value["persistedOutputPath"].as_str(),
                        value["persistedOutputSize"].as_u64(),
                    );
                    let shown = value["stdout"].as_str().unwrap_or_default().len() as u64;
                    let path = path.filter(|path| !js_trim(path).is_empty());
                    if size.is_none_or(|size| size > shown) && (path.is_some() || size.is_some()) {
                        item["savedOutputPath"] = path.into();
                    }
                }
                if !text.is_empty() {
                    item["output"] = text.as_str().into();
                }
                let code = EXIT.captures(&text).filter(|_| status == "failed");
                if let Some(code) = code.and_then(|code| code[1].parse::<u64>().ok()) {
                    item["exitCode"] = code.into();
                }
            }
            "file_change" => {
                item["fileName"] = match self.file() {
                    Some(file) => file.into(),
                    None if is_bare => "file".into(),
                    None => format!("{} result", self.name).into(),
                };
                let kind = match &self.output {
                    Output::Record { value, .. } => thread::text(&value["type"]),
                    _ => "",
                };
                let operation = match (&*name, kind) {
                    ("write", "create") => Some("create"),
                    ("write", "update") => Some("edit"),
                    ("write", _) => None,
                    _ => Some("edit"),
                };
                if let Some(operation) = operation {
                    item["operation"] = operation.into();
                }
                if !text.is_empty() {
                    item["diffStr"] = text.into();
                }
            }
            "web_search" => {
                let found = self.output.value().filter(is_search);
                let asked = first(input, &["query", "url", "pattern"]);
                let asked = asked.or_else(|| {
                    let query = found.as_ref()?["query"].as_str()?;
                    (!js_trim(query).is_empty()).then(|| query.to_owned())
                });
                if let Some(asked) = asked {
                    item["patterns"] = json!([asked]);
                }
                let results = found.as_ref().and_then(|found| found["results"].as_array());
                let results = results.into_iter().flatten();
                let results = results.filter_map(|result| result["content"].as_array());
                let results: Vec<Value> = results
                    .flatten()
                    .map(|page| json!({ "title": page["title"], "url": page["url"] }))
                    .collect();
                if !results.is_empty() {
                    item["results"] = results.into();
                } else if (name == "webfetch" || status == "failed") && !js_trim(&text).is_empty() {
                    let mut result = json!({});
                    if let Some(url) = first(input, &["url"]) {
                        result["url"] = url.into();
                    }
                    result["snippet"] = cut(&text, SNIPPET).into();
                    item["results"] = json!([result]);
                }
            }
            _ => {
                for field in ["toolIcon", "toolSource"] {
                    if let Some(value) = presented.get(field) {
                        item[field] = value.clone();
                    }
                }
                item["toolName"] = self.name.as_str().into();
                let image = read.filter(|file| {
                    let end = file.rsplit_once('.').map(|(_, end)| end.to_lowercase());
                    end.is_some_and(|end| IMAGES.contains(&&*end))
                });
                if let Some(image) = image {
                    item["viewedImagePath"] = image.into();
                }
                item["input"] = input.clone();
                if let Some(output) = self.output.value() {
                    item["output"] = output;
                }
            }
        }
        item
    }

    /// What its use is asked for with when Claude does not say.
    pub fn summary(&self) -> String {
        let named = first(&self.input, &COMMANDS)
            .or_else(|| first(&self.input, &["file_path", "path", "filename", "fileName"]));
        let text = named.unwrap_or_else(|| {
            let whole = self.input.to_string();
            match cut(&whole, 400).len() == whole.len() {
                true => whole,
                false => format!("{}...", cut(&whole, 397)),
            }
        });
        let text = if text.ends_with("...") {
            &text
        } else {
            cut(&text, 400)
        };
        format!("{}: {text}", self.name)
    }
}

/// The field that says most of a call, once its unfinished input has it.
pub enum Streamed {
    Field(Value),
    /// There is no use in looking on.
    Nothing,
    Unfinished,
}

pub fn streamed(input: &str, piece: &str) -> Streamed {
    let is_outermost = |offset: usize| {
        let (mut depth, mut in_text, mut escaped) = (0, false, false);
        for byte in &input.as_bytes()[..=offset] {
            match (in_text, byte) {
                (true, _) if escaped => escaped = false,
                (true, b'\\') => escaped = true,
                (_, b'"') => in_text = !in_text,
                (false, b'{' | b'[') => depth += 1,
                (false, b'}' | b']') => depth -= 1,
                _ => {}
            }
        }
        !in_text && depth == 1
    };
    if piece.contains('"') {
        for found in FIELD.captures_iter(input) {
            let at = found.get(0).map_or(0, |whole| whole.start());
            let text = serde_json::from_str::<String>(&format!("\"{}\"", &found[2]));
            if let Ok(text) = text
                && is_outermost(at)
                && !js_trim(&text).is_empty()
            {
                let mut fields = json!({});
                fields[&found[1]] = text.into();
                return Streamed::Field(fields);
            }
        }
    }
    match input.encode_utf16().count() >= SCANNED {
        true => Streamed::Nothing,
        false => Streamed::Unfinished,
    }
}

/// What Claude asks the user, as a thread shows it.
pub fn questions(input: &Value) -> Vec<Value> {
    let trimmed = |value: &Value| value.as_str().map(js_trim).unwrap_or_default().to_owned();
    let list = input["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate();
    list.filter_map(|(at, asked)| {
        let question = trimmed(&asked["question"]);
        if question.is_empty() {
            return None;
        }
        let header = match trimmed(&asked["header"]) {
            header if header.is_empty() => format!("Question {}", at + 1),
            header => header,
        };
        let options = asked["options"].as_array().into_iter().flatten();
        let options: Vec<Value> = options
            .filter_map(|option| {
                let label = trimmed(&option["label"]);
                let about = match trimmed(&option["description"]) {
                    about if about.is_empty() => label.clone(),
                    about => about,
                };
                let mut shown = json!({ "label": label, "description": about });
                if option["preview"].is_string() {
                    shown["preview"] = option["preview"].clone();
                }
                (!label.is_empty()).then_some(shown)
            })
            .collect();
        Some(json!({
            "id": question,
            "header": header,
            "question": question,
            "options": options,
            "multiSelect": asked["multiSelect"] == true,
        }))
    })
    .collect()
}

/// What Claude is told the user answered.
pub fn answers(given: &Value) -> Value {
    let given = given.as_object().into_iter().flatten();
    let told = given.map(|(question, answer)| {
        let answer = match answer {
            Value::Array(parts) => {
                let parts = parts.iter().map(text_of).collect::<Vec<_>>();
                Value::from(parts.join(", "))
            }
            answer => answer.clone(),
        };
        (question.clone(), answer)
    });
    Value::Object(told.collect())
}

/// The steps of a list Claude writes whole.
pub fn todos(input: &Value) -> Vec<Value> {
    let list = input["todos"].as_array().into_iter().flatten().enumerate();
    list.filter_map(|(at, todo)| {
        let text = js_trim(todo["content"].as_str().unwrap_or_default());
        let status = match thread::text(&todo["status"]) {
            "completed" => "completed",
            "in_progress" => "running",
            _ => "pending",
        };
        let step = json!({ "id": format!("todo-{at}"), "text": text, "status": status });
        (!text.is_empty()).then_some(step)
    })
    .collect()
}

static CREATED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^Task #(\S+) created successfully(?:: (.*))?"));

/// What a finished call does to the list Claude keeps one step at a time.
/// Whether it did something.
pub fn change_tasks(steps: &mut Vec<Value>, call: &Call) -> bool {
    let output = call.output.value().unwrap_or_default();
    let text = text_of(&output);
    let id_of = |value: &Value| match value {
        Value::String(id) => id.clone(),
        value => value.to_string(),
    };
    let status_of = |status: &Value| match thread::text(status) {
        "completed" => "completed",
        "in_progress" => "running",
        _ => "pending",
    };
    match &*call.name {
        "TaskCreate" => {
            let told = CREATED.captures(&text);
            let id = match &output["task"]["id"] {
                Value::Null => told.as_ref().map(|told| told[1].to_owned()),
                id => Some(id_of(id)),
            };
            let subject = output["task"]["subject"].as_str().map(str::to_owned);
            let subject = subject.or_else(|| first(&call.input, &["subject"]));
            let (Some(id), Some(subject)) = (id, subject) else {
                return false;
            };
            let id = format!("task-{id}");
            steps.retain(|step| step["id"] != *id);
            steps.push(json!({ "id": id, "text": subject, "status": "pending" }));
            true
        }
        "TaskUpdate" => {
            let was_refused = output["success"] == false
                || (output.is_string() && !text.starts_with("Updated task #"));
            let id = format!("task-{}", id_of(&call.input["taskId"]));
            let at = steps.iter().position(|step| step["id"] == *id);
            let Some(at) = at.filter(|_| !was_refused) else {
                return false;
            };
            if call.input["status"] == "deleted" {
                steps.remove(at);
                return true;
            }
            if call.input["status"].is_string() {
                steps[at]["status"] = status_of(&call.input["status"]).into();
            }
            if let Some(subject) = first(&call.input, &["subject"]) {
                steps[at]["text"] = subject.into();
            }
            true
        }
        "TaskList" => {
            let Some(tasks) = output["tasks"].as_array() else {
                return false;
            };
            *steps = tasks
                .iter()
                .map(|task| {
                    json!({
                        "id": format!("task-{}", id_of(&task["id"])),
                        "text": task["subject"],
                        "status": status_of(&task["status"]),
                    })
                })
                .collect();
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_are_described_by_what_they_do() {
        let mut call = Call::new("Bash", json!({}));
        assert_eq!(call.describe("running")["input"], "");
        call.input = json!({ "command": "ls", "description": "Lists" });
        call.output = Output::Record {
            value: json!({ "stdout": "", "stderr": "" }),
            text: json!("Exit code 2\nno"),
        };
        let item = call.describe("failed");
        assert_eq!(
            (&item["output"], &item["exitCode"]),
            (&json!("Exit code 2\nno"), &json!(2))
        );
        let item = Call::new("mcp__my_helper__look-up", json!({})).describe("running");
        assert_eq!(item["title"], "look up");
        assert_eq!(item["toolSource"]["name"], "my helper");
        let item = Call::new("Grep", json!({ "pattern": "a", "path": "/x/src/" }));
        assert_eq!(item.describe("running")["title"], "Searched a in src");
    }

    #[test]
    fn a_new_file_is_shown_as_git_shows_one() {
        let value = json!({
            "type": "create", "filePath": "/a b.txt", "content": "one\ntwo", "structuredPatch": [],
        });
        let output = Output::Record {
            value,
            text: Value::Null,
        };
        assert_eq!(
            output.of_file_change(),
            "diff --git a//a b.txt b//a b.txt\nnew file mode 100644\n--- /dev/null\n+++ /a b.txt\n\
             @@ -0,0 +1,2 @@\n+one\n+two\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn unfinished_input_gives_its_first_outer_field() {
        let input = r#"{"options":{"path":"no"},"command":"ls \"a\"","#;
        let Streamed::Field(field) = streamed(input, "\"") else {
            panic!("no field");
        };
        assert_eq!(field, json!({ "command": "ls \"a\"" }));
        assert!(matches!(
            streamed(r#"{"command":"ls"#, "\""),
            Streamed::Unfinished
        ));
    }
}
