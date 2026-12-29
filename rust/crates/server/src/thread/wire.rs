//! What of each record is sent to a client, ported from the original's
//! `WireProjection.ts`: long outputs, diffs and file lists are left out, marked
//! as such, and fetched when a reader opens them.

use serde_json::{Value, json};

use super::codec;
use super::output::{self, APP_KEY};
use super::rules::{RULES, limit, pattern};
use super::text::{self, letters, units};
use crate::contract_data::{is_js_space, js_trim};
use crate::shell::Object;

fn is_settled(status: &Value) -> bool {
    ["completed", "failed", "cancelled", "interrupted"]
        .iter()
        .any(|settled| status == settled)
}

fn is_blank(value: &Value) -> bool {
    js_trim(value.as_str().unwrap_or_default()).is_empty()
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Keeps a leading bold heading on its own line: clients read it as the title.
fn reasoning_preview(value: &str, most: usize) -> String {
    let Some(found) = pattern("HEADING").captures(value) else {
        return text::one_line(value, most);
    };
    let heading = &found[1];
    if units(heading) > most {
        return text::one_line(value, most);
    }
    let rest = &value[found[0].len()..];
    let remaining = most as i64 - units(heading) as i64 - 1;
    if remaining <= 1 {
        return if !js_trim(rest).is_empty() && remaining == 1 {
            format!("{heading}\n…")
        } else {
            heading.to_owned()
        };
    }
    let body = text::one_line(rest, remaining as usize);
    if body.is_empty() {
        heading.to_owned()
    } else {
        format!("{heading}\n{body}")
    }
}

/// Shortens a finished subagent's prompt and result, in a record or an item.
pub fn compact_subagent(subagent: &mut Value) {
    if !is_settled(&subagent["status"]) {
        return;
    }
    let answered = !is_blank(&subagent["result"])
        || subagent.get("progress").is_some_and(|text| !is_blank(text));
    let prompt = text_of(&subagent["prompt"]);
    let most = limit("COMPACT_SUBAGENT_PROMPT_PREVIEW_CHARS");
    let prompt = if !is_blank(&subagent["title"]) && answered {
        (!prompt.is_empty()).then(String::new)
    } else {
        (units(prompt) > most).then(|| text::one_line(prompt, most))
    };
    let most = limit("COMPACT_SUBAGENT_RESULT_PREVIEW_CHARS");
    // A failed one's result says what went wrong, and nothing else fetches it.
    let result = subagent["result"]
        .as_str()
        .filter(|result| subagent["status"] != "failed" && units(result) > most)
        .map(|result| {
            let unlinked =
                pattern("MARKDOWN_LINK").replace_all(result, |found: &regex::Captures| {
                    let kept = if found.get(2).is_some() { 1 } else { 0 };
                    found[kept].to_owned()
                });
            text::one_line(&unlinked, most)
        });
    if let Some(prompt) = prompt {
        subagent["prompt"] = prompt.into();
        subagent["promptOmitted"] = true.into();
    }
    if let Some(result) = result {
        subagent["result"] = result.into();
        subagent["resultOmitted"] = true.into();
    }
}

fn files_total(files: &Value) -> Value {
    let files = files.as_array().map_or(&[][..], Vec::as_slice);
    let sum = |key: &str| {
        files
            .iter()
            .filter_map(|file| file[key].as_i64())
            .sum::<i64>()
    };
    json!({
        "count": files.len(),
        "additions": sum("additions"),
        "deletions": sum("deletions"),
    })
}

fn file_count(value: &Value) -> usize {
    value["files"].as_array().map_or(0, Vec::len)
}

/// Leaves out a checkpoint's files, keeping their number. An item is marked; a
/// record is not.
pub fn omit_files(checkpoint: &mut Value, mark: bool) {
    if file_count(checkpoint) == 0 {
        return;
    }
    if checkpoint.get("filesTotal").is_none() {
        checkpoint["filesTotal"] = files_total(&checkpoint["files"]);
    }
    checkpoint["files"] = json!([]);
    if mark {
        checkpoint["filesOmitted"] = true.into();
    }
}

/// The shorter form of an item for a client that fetches the rest on demand.
pub fn compact_item(item: &mut Value) {
    match text_of(&item["type"]) {
        "reasoning" => {
            let text = text_of(&item["text"]);
            if item["streaming"] == true
                || !is_settled(&item["status"])
                || units(text) <= limit("COMPACT_REASONING_THRESHOLD_CHARS")
            {
                return;
            }
            let preview = reasoning_preview(text, limit("COMPACT_REASONING_PREVIEW_CHARS"));
            let marked = !preview.is_empty();
            item["text"] = preview.into();
            if marked {
                item["textOmitted"] = true.into();
            }
        }
        "subagent" => compact_subagent(item),
        "checkpoint" => omit_files(item, true),
        _ => {}
    }
}

/// `text` within `most` bytes. The marker counts, so cutting twice changes nothing.
fn truncated(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    let marker = &RULES.truncation_marker;
    let mut end = most.saturating_sub(marker.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &text[..end])
}

fn truncate(item: &mut Value, key: &str, most: usize) {
    if let Some(text) = item[key].as_str().filter(|text| text.len() > most) {
        item[key] = truncated(text, most).into();
    }
}

fn detail_bytes() -> usize {
    limit("MAX_DETAIL_STRING_BYTES")
}

/// A tool's input, or its first line when it is long.
fn summary(value: &Value) -> Value {
    let most = limit("MAX_DYNAMIC_VALUE_BYTES");
    let serialized = match value {
        Value::String(text) if units(text) > most => text.clone(),
        _ => {
            let json = value.to_string();
            if json.len() <= most {
                return value.clone();
            }
            value.as_str().map_or(json, str::to_owned)
        }
    };
    let start = serialized.trim_start_matches(is_js_space);
    if start.is_empty() {
        return json!({ "summary": "Large tool output", "truncated": true });
    }
    let (mut line, mut length, mut space) = (String::new(), 0, false);
    for c in start.chars().take_while(|c| *c != '\n') {
        if is_js_space(c) {
            space = true;
            continue;
        }
        if space {
            line.push(' ');
            length += 1;
        }
        line.push(c);
        length += c.len_utf16();
        space = false;
        if length > 160 {
            break;
        }
    }
    if length > 160 {
        line = format!("{}…", letters(&line, 159).trim_end_matches(is_js_space));
    }
    json!({ "summary": line, "truncated": true })
}

fn holds_something(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !js_trim(text).is_empty(),
        Some(Value::Array(list)) => !list.is_empty(),
        Some(Value::Object(object)) => !object.is_empty(),
        Some(_) => true,
    }
}

fn cap_files(checkpoint: &mut Value) {
    let most = limit("MAX_WIRE_CHECKPOINT_FILES");
    if file_count(checkpoint) <= most || checkpoint.get("filesTotal").is_some() {
        return;
    }
    checkpoint["filesTotal"] = files_total(&checkpoint["files"]);
    if let Some(files) = checkpoint["files"].as_array_mut() {
        files.truncate(most);
    }
}

/// Only a server that rewinds to one of these correctly may say it is there.
pub fn project_checkpoint(checkpoint: &mut Value) {
    cap_files(checkpoint);
    if checkpoint["appRunOrdinal"].is_null()
        && checkpoint["runId"].is_null()
        && checkpoint["ordinalWithinScope"].as_i64() > Some(0)
    {
        checkpoint["conversationOnly"] = true.into();
    }
}

fn remove(item: &mut Value, keys: &[&str]) {
    if let Some(item) = item.as_object_mut() {
        for key in keys {
            item.shift_remove(*key);
        }
    }
}

/// An item as every client is sent it.
pub fn project_item(item: &mut Value) {
    match text_of(&item["type"]) {
        "notification"
            if is_command(item)
                && item["detail"]
                    .as_str()
                    .is_some_and(|text| text.len() > detail_bytes()) =>
        {
            truncate(item, "detail", detail_bytes());
            item["detailTruncated"] = true.into();
        }
        "checkpoint" => cap_files(item),
        "handoff" => remove(item, &["summary"]),
        "command_execution" => {
            let failed = output::command_failed(item);
            let omitted = !is_blank(&item["output"]) || item.get("savedOutputPath").is_some();
            remove(item, &["output", "savedOutputPath"]);
            if failed {
                item["outputIndicatesFailure"] = true.into();
            }
            if omitted {
                item["outputOmitted"] = true.into();
            }
        }
        "file_change" => {
            remove(item, &["oldStr", "newStr"]);
            if item["status"] == "failed" && !is_blank(&item["diffStr"]) {
                truncate(item, "diffStr", detail_bytes());
            } else {
                remove(item, &["diffStr"]);
            }
        }
        "subagent" => {
            for key in ["prompt", "progress", "result"] {
                truncate(item, key, detail_bytes());
            }
        }
        "dynamic_tool" => {
            let raw = item.get("output").cloned();
            let output = raw
                .as_ref()
                .and_then(|raw| output::compact(raw, item["toolName"].as_str()));
            remove(item, &["output"]);
            if let Some(input) = item.get("input") {
                item["input"] = summary(input);
            }
            if let Some(output) = output {
                item["output"] = output;
            }
            if holds_something(raw.as_ref()) || item["outputExpired"] == true {
                item["outputOmitted"] = true.into();
            }
        }
        _ => {}
    }
}

/// Stored, a command's notification still has its older name.
fn is_command(item: &Value) -> bool {
    let kind = &item["source"]["kind"];
    kind == "command" || kind == "background_command"
}

/// An item in the contract's order. The original sets a subagent's progress
/// even when it has none, which goes over the wire as null.
pub fn write_item(item: &Value) -> Result<Value, String> {
    if item["type"] == "subagent" && item.get("progress").is_none() {
        let mut item = item.clone();
        item["progress"] = Value::Null;
        return codec::write("turnItems", &item);
    }
    codec::write("turnItems", item)
}

/// Only the delivery's status is a client's business.
pub fn project_handoff(handoff: &mut Value) {
    remove(handoff, &["history", "bodyOmitted"]);
    handoff["summaryText"] = "".into();
    if let Some(delivery) = handoff.get("delivery") {
        handoff["delivery"] = json!({
            "nativeThreadId": delivery["nativeThreadId"],
            "status": delivery["status"],
            "itemIds": [],
        });
    }
}

fn on_demand_bytes() -> usize {
    limit("MAX_ON_DEMAND_BYTES")
}

fn bounded(value: &Value) -> Value {
    let most = on_demand_bytes();
    if let Some(text) = value.as_str() {
        return truncated(text, most).into();
    }
    let json = value.to_string();
    if json.len() <= most {
        value.clone()
    } else {
        truncated(&json, most).into()
    }
}

/// Text cut short still says which images there are, so a client can load them.
fn bounded_result(output: &Value) -> Value {
    let omitted = output::without_image_data(output);
    let bounded = bounded(&omitted);
    if !bounded.is_string() || omitted.is_string() {
        return bounded;
    }
    let images = output::image_types(&omitted);
    if images.is_empty() {
        return bounded;
    }
    let images = images
        .into_iter()
        .map(|mime| json!({ "type": "image", "mimeType": mime }));
    std::iter::once(json!({ "type": "text", "text": bounded }))
        .chain(images)
        .collect()
}

fn bounded_output(output: &Value) -> Value {
    if let (Some(result), Some(app)) = (
        output.get("result"),
        output.get(APP_KEY).and_then(output::app_reference),
    ) {
        return json!({ APP_KEY: app, "result": bounded_app_result(result) });
    }
    bounded_result(output)
}

/// The app itself reads this, so it stays an object: only text is cut.
fn bounded_app_result(result: &Value) -> Value {
    let most = on_demand_bytes();
    if result.to_string().len() <= most && result.as_str().is_none_or(|text| text.len() <= most) {
        return result.clone();
    }
    let Some(content) = result["content"].as_array() else {
        return bounded_result(result);
    };
    let mut rest = result.as_object().cloned().unwrap_or_default();
    rest.shift_remove("content");
    rest.insert("content".into(), json!([]));
    let used = Value::Object(rest.clone()).to_string().len();
    if used > most {
        let text = format!("Tool result is too large to show here (over {most} bytes).");
        return json!({ "content": [{ "type": "text", "text": text }], "isError": true });
    }
    let mut remaining = most - used;
    let mut kept: Vec<Value> = Vec::new();
    for block in content {
        let block = output::without_image_data(&json!([block]))[0].take();
        // A comma separates every block after the first.
        let Some(room) = remaining.checked_sub(usize::from(!kept.is_empty())) else {
            break;
        };
        remaining = room;
        let bytes = block.to_string().len();
        if bytes <= remaining {
            kept.push(block);
            remaining -= bytes;
            continue;
        }
        if block["type"] == "text"
            && let Some(text) = block["text"].as_str()
        {
            // Escaping can grow text sixfold: look for the longest cut that fits.
            let (mut low, mut high) = (RULES.truncation_marker.len(), remaining.min(text.len()));
            let mut fitting = None;
            while low <= high {
                let middle = (low + high) / 2;
                let mut cut = block.clone();
                cut["text"] = truncated(text, middle).into();
                if cut.to_string().len() <= remaining {
                    fitting = Some(cut);
                    low = middle + 1;
                } else {
                    high = middle - 1;
                }
            }
            kept.extend(fitting);
        }
        break;
    }
    rest["content"] = kept.into();
    rest.into()
}

/// Retention deleted what this item's reader asks for.
pub fn is_expired(item: &Value) -> bool {
    item["type"] == "dynamic_tool" && item["outputExpired"] == true
}

/// The original sets these fields whether or not the item has them.
fn unset_as_null(item: &mut Value, key: &str) {
    if item.get(key).is_none() {
        item[key] = Value::Null;
    }
}

/// An item as a reader who opened it is sent it.
pub fn detail(mut item: Value) -> Value {
    let most = on_demand_bytes();
    match text_of(&item["type"]) {
        "notification" if is_command(&item) => truncate(&mut item, "detail", most),
        "command_execution" => {
            truncate(&mut item, "input", most);
            truncate(&mut item, "output", most);
            unset_as_null(&mut item, "output");
        }
        "dynamic_tool" => {
            if let Some(input) = item.get("input") {
                item["input"] = bounded(input);
            }
            if let Some(output) = item.get("output") {
                item["output"] = bounded_output(output);
            }
            unset_as_null(&mut item, "output");
        }
        "reasoning" => remove(&mut item, &["textOmitted"]),
        "checkpoint" => remove(&mut item, &["filesOmitted"]),
        "subagent" => {
            remove(&mut item, &["promptOmitted", "resultOmitted"]);
            for key in ["prompt", "progress", "result"] {
                truncate(&mut item, key, most);
            }
        }
        "file_change" => {
            let mut kept: Object = Object::new();
            let whole = !is_blank(&item["diffStr"]);
            for key in ["diffStr", "oldStr", "newStr"] {
                if let Some(text) = item[key].as_str().filter(|_| key == "diffStr" || !whole) {
                    kept.insert(key.into(), truncated(text, most).into());
                }
            }
            project_item(&mut item);
            for (key, text) in kept {
                item[key] = text;
            }
        }
        "handoff" => project_item(&mut item),
        _ => {}
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::CASES;

    #[test]
    fn items_shorten_as_in_the_original() {
        for case in CASES["items"].as_array().unwrap() {
            let sent = |item: Value| write_item(&item).unwrap().to_string();
            let stored = || codec::read("turnItems", &case["item"]).unwrap();
            let mut item = stored();
            project_item(&mut item);
            assert_eq!(
                sent(item.clone()),
                case["projected"].to_string(),
                "{}",
                case["item"]
            );
            compact_item(&mut item);
            assert_eq!(
                sent(item),
                case["compacted"].to_string(),
                "{}",
                case["item"]
            );
            match &case["detail"] {
                Value::Null => assert!(is_expired(&stored())),
                wanted => assert_eq!(
                    sent(detail(stored())),
                    wanted.to_string(),
                    "{}",
                    case["item"]
                ),
            }
        }
    }
}
