//! An agent's tool calls, as items of a thread.

use super::*;

/// What is known of a call, with an update to it.
pub fn merge(known: &mut Value, update: &Value) {
    for (name, value) in update.as_object().into_iter().flatten() {
        if name != "sessionUpdate" && !value.is_null() {
            known[name] = value.clone();
        }
    }
}

fn first<'a>(value: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let mut found = names.iter().map(|name| &value[*name]);
    found.find(|value| !value.is_null())
}

/// The text a tool's output holds, in one of the shapes agents send it in.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let parts: Vec<String> = parts.iter().filter_map(text_of).collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(_) => {
            if let Some(text) = text_of(&value["output_for_prompt"]) {
                return Some(text);
            }
            let streams: Vec<String> = ["stdout", "stderr"]
                .iter()
                .filter_map(|name| value[*name].as_str())
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .collect();
            if !streams.is_empty() {
                return Some(streams.join("\n"));
            }
            let names = [
                "output",
                "combinedOutput",
                "combined_output",
                "content",
                "text",
                "message",
            ];
            names.iter().find_map(|name| text_of(&value[*name]))
        }
        _ => None,
    }
}

fn visible(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

pub fn status(call: &Value) -> &'static str {
    match thread::text(&call["status"]) {
        "completed" => "completed",
        "failed" => "failed",
        "pending" => "pending",
        _ => "running",
    }
}

fn path(call: &Value) -> Option<&str> {
    let places = call["locations"].as_array().into_iter().flatten();
    let mut places = places.filter_map(|place| place["path"].as_str());
    let input = || first(&call["rawInput"], &["path", "filePath", "file_path"])?.as_str();
    places.find(|path| !js_trim(path).is_empty()).or_else(input)
}

/// What an item says of its call, besides when it ran and where it belongs.
pub fn describe(call: &Value) -> Value {
    let (input, output) = (&call["rawInput"], &call["rawOutput"]);
    let ended = matches!(status(call), "completed" | "failed");
    match thread::text(&call["kind"]) {
        "execute" => {
            let command = input["command"].as_str().or_else(|| call["title"].as_str());
            let mut item = json!({
                "title": "Ran command",
                "type": "command_execution",
                "input": command.unwrap_or_default(),
            });
            let shown = visible(text_of(output)).or_else(|| visible(text_of(&call["content"])));
            if let Some(shown) = shown {
                item["output"] = shown.into();
            }
            let code = first(output, &["exitCode", "exit_code", "code"]).and_then(Value::as_i64);
            if let (Some(code), true) = (code, ended) {
                item["exitCode"] = code.into();
            }
            item
        }
        "edit" | "delete" | "move" => edit(call),
        "read" => {
            let path = path(call).map(js_trim).filter(|path| !path.is_empty());
            let title = path.map_or("Read file".to_owned(), |path| format!("Read {path}"));
            generic(call, &title, "Read")
        }
        _ => {
            let title = call["title"].as_str().unwrap_or("Tool call");
            generic(call, title, title)
        }
    }
}

fn generic(call: &Value, title: &str, tool: &str) -> Value {
    let input = match call["rawInput"].is_null() {
        true => json!({}),
        false => call["rawInput"].clone(),
    };
    let mut item = json!({
        "title": title,
        "type": "dynamic_tool",
        "toolName": tool,
        "input": input,
    });
    if let Some(output) = first(call, &["rawOutput", "content"]) {
        item["output"] = output.clone();
    }
    item
}

fn edit(call: &Value) -> Value {
    let parts = call["content"].as_array().into_iter().flatten();
    let changes: Vec<&Value> = parts.filter(|part| part["type"] == "diff").collect();
    let name = path(call).or_else(|| changes.first().and_then(|change| change["path"].as_str()));
    let mut item = json!({
        "title": "Changed files",
        "type": "file_change",
        "fileName": name.unwrap_or("file"),
    });
    let patches: Vec<String> = (changes.iter())
        .filter_map(|change| {
            let text = |name: &str| change[name].as_str();
            diff::patch(text("path")?, text("oldText"), text("newText")?)
        })
        .collect();
    match (patches.is_empty(), visible(text_of(&call["rawOutput"]))) {
        (false, _) => item["diffStr"] = patches.join("\n").into(),
        (true, Some(text)) => item["diffStr"] = text.into(),
        _ => {}
    }
    if let [change] = changes[..]
        && change["path"].as_str() == name
    {
        let is_new = change["oldText"].is_null();
        item["operation"] = if is_new { "create" } else { "edit" }.into();
    }
    item
}

/// What kind of permission a call needs.
pub fn request_kind(call: &Value) -> &'static str {
    match thread::text(&call["kind"]) {
        "read" | "search" | "fetch" => "file-read",
        "edit" | "delete" | "move" => "file-change",
        _ => "command",
    }
}

/// The agent's own name for an answer, if it offers one.
pub fn option_for<'a>(options: &'a Value, decision: &str) -> Option<&'a str> {
    let kinds: &[&str] = match decision {
        "accept" => &["allow_once"],
        "acceptForSession" | "acceptAlways" => &["allow_always", "allow_once"],
        "decline" => &["reject_once"],
        _ => &[],
    };
    kinds.iter().find_map(|kind| {
        let mut options = options.as_array().into_iter().flatten();
        let found = options.find(|option| option["kind"] == *kind)?;
        found["optionId"].as_str()
    })
}

/// A form's questions, when this server can ask them: single choices.
pub fn questions(params: &Value) -> Option<Vec<Value>> {
    let fields = params["requestedSchema"]["properties"].as_object()?;
    fields
        .iter()
        .map(|(id, field)| {
            let choices = field["oneOf"].as_array().or(field["enum"].as_array())?;
            let options: Vec<Value> = (choices.iter())
                .map(|choice| match choice.as_str() {
                    Some(value) => json!({ "label": value, "description": value, "value": value }),
                    None => {
                        let label = first(choice, &["title", "const"]);
                        let about = first(choice, &["description", "title", "const"]);
                        json!({ "label": label, "description": about, "value": choice["const"] })
                    }
                })
                .collect();
            let title = first(field, &["title"])
                .cloned()
                .unwrap_or(id.as_str().into());
            let asked = first(field, &["description"]).cloned();
            Some(json!({
                "id": id,
                "header": title,
                "question": asked.unwrap_or_else(|| params["message"].clone()),
                "options": options,
                "allowCustomAnswer": false,
            }))
        })
        .collect()
}
