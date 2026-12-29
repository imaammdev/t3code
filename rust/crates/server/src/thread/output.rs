//! What of a tool's output a timeline row carries, ported from the original's
//! `toolOutput.ts`: the ids and results a client links to, never the text.

use serde_json::{Value, json};

use super::rules::{RULES, limit, pattern};
use super::text::{first_units, last_units, units};
use crate::contract_data::js_trim;
use crate::shell::{MAX_PARSED_BYTES, Object, t3_tool, unwrap_result};

pub const APP_KEY: &str = "t3McpApp";
const APP_SCHEME: &str = "ui://";
/// A page of a thread can hold more than other results.
const THREAD_READ_BYTES: usize = 128 * 1024;
const THREAD_ACTIONS: [&str; 4] = [
    "t3_thread_send",
    "t3_thread_send_attachments",
    "t3_thread_launch",
    "t3_thread_interrupt",
];
/// How much of each end of a command's output is searched for a failure.
const SEARCHED_UNITS: usize = 32_768;

fn bounded(value: &Value, most: usize) -> Option<&str> {
    value.as_str().filter(|text| units(text) <= most)
}

fn named(value: &Value, most: usize) -> Option<&str> {
    bounded(value, most).filter(|text| !js_trim(text).is_empty())
}

fn id(value: &Value) -> Option<&str> {
    named(value, limit("MAX_ID_LENGTH"))
}

/// All or nothing: a partial list would make a summary report wrong counts.
fn entries(value: &Value, read: impl Fn(&Value) -> Option<Value>) -> Option<Value> {
    let list = value.as_array()?;
    if list.len() > limit("MAX_PULL_REQUEST_ITEMS") {
        return None;
    }
    list.iter()
        .map(|entry| entry.is_object().then(|| read(entry)).flatten())
        .collect()
}

pub fn app_reference(value: &Value) -> Option<Value> {
    let name = |key: &str| named(&value[key], limit("MCP_MAX_NAME_LENGTH"));
    let uri = bounded(&value["resourceUri"], limit("MCP_MAX_RESOURCE_URI_LENGTH"))
        .filter(|uri| uri.starts_with(APP_SCHEME))?;
    let mut app = json!({
        "attachmentId": name("attachmentId")?,
        "server": name("server")?,
        "tool": name("tool")?,
        "resourceUri": uri,
    });
    let mut csp = Object::new();
    for key in [
        "connectDomains",
        "resourceDomains",
        "frameDomains",
        "baseUriDomains",
    ] {
        let domains: Vec<&str> = value["csp"][key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|domain| bounded(domain, limit("MCP_MAX_DOMAIN_LENGTH")))
            .filter(|domain| pattern("DOMAIN_PATTERN").is_match(domain))
            .take(limit("MCP_MAX_DOMAINS"))
            .collect();
        if !domains.is_empty() {
            csp.insert(key.into(), json!(domains));
        }
    }
    if !csp.is_empty() {
        app["csp"] = csp.into();
    }
    let permissions: Object = ["camera", "microphone", "geolocation", "clipboardWrite"]
        .into_iter()
        .filter(|key| value["permissions"][*key].is_object())
        .map(|key| (key.into(), json!({})))
        .collect();
    if !permissions.is_empty() {
        app["permissions"] = permissions.into();
    }
    if value["prefersBorder"].is_boolean() {
        app["prefersBorder"] = value["prefersBorder"].clone();
    }
    Some(app)
}

/// JavaScript's rounding, whose halves go up.
fn rounded(number: f64, least: usize, most: usize) -> u64 {
    (number + 0.5).floor().clamp(least as f64, most as f64) as u64
}

fn page_reference(value: &Value) -> Option<Value> {
    let attachment = value["attachmentId"]
        .as_str()
        .filter(|id| (1..=256).contains(&units(id)))?;
    let title = value["title"].as_str()?;
    let height = value["height"].as_f64()?;
    let least = limit("HTML_RENDER_MIN_HEIGHT");
    let title = first_units(js_trim(title), limit("HTML_RENDER_MAX_TITLE_LENGTH"));
    let mut page = json!({
        "attachmentId": attachment,
        "title": if title.is_empty() { "HTML" } else { title },
        "height": rounded(height, least, limit("HTML_RENDER_MAX_HEIGHT")),
    });
    let measured = value["heights"]
        .as_array()
        .filter(|list| (1..=limit("HTML_MAX_MEASURED_HEIGHTS")).contains(&list.len()));
    let heights: Option<Vec<(u64, u64)>> = measured.and_then(|list| {
        list.iter()
            .map(|entry| {
                let pair = entry.as_array().filter(|pair| pair.len() == 2)?;
                let width = pair[0]
                    .as_f64()
                    .filter(|width| width.fract() == 0.0 && (1.0..=10_000.0).contains(width))?;
                let height = pair[1].as_f64()?;
                let most = limit("HTML_RENDER_MAX_FIT_HEIGHT");
                Some((width as u64, rounded(height, least, most)))
            })
            .collect()
    });
    if let Some(mut heights) = heights {
        heights.sort_by_key(|(width, _)| *width);
        page["heights"] = json!(heights);
    }
    Some(page)
}

fn is_rolled_back(value: &Value) -> bool {
    value["status"] == "rolled_back"
}

/// The threads a batch call lists, unless one of them cannot be told.
fn threads(list: &[Value]) -> Option<Value> {
    if list.len() > limit("MAX_THREADS") {
        return None;
    }
    list.iter()
        .map(|entry| {
            let mut thread = Object::new();
            if let Some(id) = id(&entry["threadId"]) {
                thread.insert("threadId".into(), id.into());
            }
            if is_rolled_back(entry) {
                thread.insert("status".into(), "rolled_back".into());
            }
            (!thread.is_empty()).then_some(Value::Object(thread))
        })
        .collect()
}

pub fn compact(value: &Value, tool_name: Option<&str>) -> Option<Value> {
    let tool = tool_name.and_then(t3_tool);
    let reads_thread = tool == Some("t3_thread_read");
    let bytes = if reads_thread {
        THREAD_READ_BYTES
    } else {
        MAX_PARSED_BYTES
    };
    let result = unwrap_result(value, bytes);
    let mut output = Object::new();
    if result.failed {
        output.insert("isError".into(), true.into());
    }
    if let Some(data) = &result.data {
        read_data(data, tool, reads_thread && !result.failed, &mut output);
    }
    let oversized = |output: &Object| json!(output).to_string().len() > limit("MAX_METADATA_BYTES");
    if oversized(&output) {
        for key in ["threads", "threadId", "link", "status", "guides", "checks"] {
            output.shift_remove(key);
        }
        if output
            .get(APP_KEY)
            .is_some_and(|app| app.get("csp").is_some())
            && oversized(&output)
        {
            let app = output[APP_KEY].as_object_mut().expect("an app");
            app.shift_remove("csp");
        }
        if oversized(&output) {
            output.shift_remove(APP_KEY);
        }
        if reads_thread && output.contains_key("thread") && oversized(&output) {
            output["thread"] = json!({ "threadId": output["thread"]["threadId"] });
        }
    }
    (!output.is_empty()).then_some(Value::Object(output))
}

fn read_data(data: &Value, tool: Option<&str>, names_thread: bool, output: &mut Object) {
    let mut set = |key: &str, value: Value| output.insert(key.into(), value);
    for key in ["threadId", "messageId", "taskId", "scheduledTaskId"] {
        if let Some(id) = id(&data[key]) {
            set(key, id.into());
        }
    }
    if tool.is_some_and(|tool| THREAD_ACTIONS.contains(&tool))
        && let Some(link) = bounded(&data["link"], 2048)
    {
        set("link", link.into());
    }
    if is_rolled_back(data) {
        set("status", "rolled_back".into());
    }
    for key in ["linkedCount", "unlinkedCount"] {
        let safe = |count: f64| count.fract() == 0.0 && count.abs() < 9_007_199_254_740_992.0;
        if data[key].as_f64().is_some_and(safe) {
            set(key, data[key].clone());
        }
    }
    for key in ["created", "watching"] {
        if data[key].is_boolean() {
            set(key, data[key].clone());
        }
    }
    if ["open", "closed", "merged"]
        .iter()
        .any(|state| data["state"] == *state)
    {
        set("state", data["state"].clone());
    }
    let guides = entries(&data["guides"], |entry| {
        let outcome = entry["outcome"].as_str()?;
        ["started", "running", "failed"]
            .contains(&outcome)
            .then(|| json!({ "outcome": outcome }))
    });
    if let Some(guides) = guides {
        set("guides", guides);
    }
    let checks = entries(&data["checks"], |entry| {
        Some(json!({ "rerun": entry["rerun"].as_bool()? }))
    });
    if let Some(checks) = checks {
        set("checks", checks);
    }
    if let Some(message) = named(&data["sentMessage"], limit("SEND_TO_USER_MAX_LENGTH")) {
        set("sentMessage", message.into());
    }
    let widget = match data["widget"].is_object() {
        true => &data["widget"]["id"],
        false => &data["homeWidgetId"],
    };
    if let Some(widget) = id(widget) {
        set("homeWidgetId", widget.into());
    }
    if let Some(page) = page_reference(&data["htmlRender"]) {
        set("htmlRender", page);
    }
    if let Some(app) = app_reference(&data[APP_KEY]) {
        set(APP_KEY, app);
    }
    if let Some(id) = id(&data["thread"]["threadId"]) {
        let mut thread = json!({ "threadId": id });
        if names_thread {
            let title = js_trim(data["thread"]["title"].as_str().unwrap_or_default());
            if (1..=1024).contains(&units(title)) {
                thread["title"] = title.into();
            }
            if let Some(link) = bounded(&data["thread"]["link"], 2048) {
                thread["link"] = link.into();
            }
        }
        set("thread", thread);
    }
    if let Some(list) = data["threads"].as_array() {
        match threads(list) {
            Some(threads) => {
                set("threads", threads);
            }
            None => {
                output.shift_remove("threadId");
                output.shift_remove("status");
            }
        }
    }
}

fn text_says_failed(text: &str) -> bool {
    let says = |at: usize| RULES.failure_patterns[at].is_match(text);
    says(0) || (says(1) && says(2)) || (says(3) && says(4)) || says(5) || says(6) || says(7)
}

/// Whether a command failed. A reported exit code outranks text in its output.
pub fn command_failed(command: &Value) -> bool {
    if let Some(code) = command.get("exitCode") {
        return code.as_f64() != Some(0.0);
    }
    let output = command["output"].as_str().unwrap_or_default();
    command["outputIndicatesFailure"] == true
        || text_says_failed(first_units(output, SEARCHED_UNITS))
        || (units(output) > SEARCHED_UNITS && text_says_failed(last_units(output, SEARCHED_UNITS)))
}

/// An image block's type and data. Raster types only: an agent's SVG or HTML
/// is never shown in line.
fn image(block: &Value) -> Option<(String, bool)> {
    if block["type"] != "image" {
        return None;
    }
    let source = &block["source"];
    let (mime, data) = if source.is_object() {
        if source["type"] != "base64" {
            return None;
        }
        (&source["media_type"], &source["data"])
    } else {
        (&block["mimeType"], &block["data"])
    };
    let mime = mime.as_str()?.to_lowercase();
    RULES
        .image_mime_types
        .contains(&mime)
        .then(|| (mime, data.is_string()))
}

fn without_image(block: &Value) -> Value {
    match image(block) {
        Some((mime, true)) => json!({ "type": "image", "mimeType": mime }),
        _ => block.clone(),
    }
}

pub fn without_image_data(value: &Value) -> Value {
    match value {
        Value::Array(blocks) => blocks.iter().map(without_image).collect(),
        Value::Object(object) if value["content"].is_array() => {
            let mut object = object.clone();
            object["content"] = without_image_data(&value["content"]);
            object.into()
        }
        _ => without_image(value),
    }
}

const MAX_IMAGES: usize = 8;

/// The types of a result's images, in the order clients ask for them.
pub fn image_types(value: &Value) -> Vec<String> {
    let one = std::slice::from_ref(value);
    let blocks = value
        .as_array()
        .or_else(|| value["content"].as_array())
        .map_or(one, Vec::as_slice);
    blocks
        .iter()
        .filter_map(image)
        .map(|(mime, _)| mime)
        .take(MAX_IMAGES)
        .collect()
}
