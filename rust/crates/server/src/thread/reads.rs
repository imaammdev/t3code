//! The reads a client makes beside an open thread: one item whole, the names of
//! other threads, and some of a thread's records.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::bounded;
use super::rules::{RULES, pattern};
use super::store::{self, Projection, Reader, ThreadError, Window, decoded, text};
use super::wire;
use crate::contract_data::js_trim;
use crate::shell::{Object, ReadError, with_placeholders};

/// The start of the command a notice names, when the notice cut it short.
fn cut_command(notice: &Value) -> Option<String> {
    let source = &notice["source"];
    let count = &source["commandCount"];
    if source["kind"] != "command" || !(count.is_null() || *count == 1) {
        return None;
    }
    let found = pattern("SINGLE_COMMAND").captures(text(&notice["summary"]))?;
    let command = found.get(2)?.as_str();
    // Notices from before the count existed show only in words that they name several.
    if count.is_null() && pattern("MULTI_COMMAND_NOTIFICATION_JOINER").is_match(command) {
        return None;
    }
    let start = command.strip_suffix('\u{2026}')?;
    (!start.is_empty()).then(|| start.to_owned())
}

/// `orchestration.getTurnItem`: an item with all it holds, for its open card.
pub fn turn_item(connection: &Connection, thread: &str, id: &str) -> Result<Value, ThreadError> {
    let mut reader = Reader::new(connection, thread);
    let Some(row) = reader
        .bind("itemId", id)
        .rows("turnItem")?
        .into_iter()
        .next()
    else {
        return Ok(json!({ "item": null }));
    };
    let mut item = decoded("turnItems", &row["payload_json"])?;
    let is_bare = item["type"] == "notification"
        && js_trim(text(&item["detail"])).is_empty()
        && !item["runId"].is_null();
    if let Some(start) = is_bare.then(|| cut_command(&item)).flatten() {
        reader
            .bind("runId", item["runId"].clone())
            .bind("itemOrdinal", item["ordinal"].clone())
            .bind("providerThreadId", item["providerThreadId"].clone())
            .bind("commandPrefix", start);
        // The notice does not say which command. Only one that starts so can be meant.
        if let [command] = reader.rows("commandWithPrefix")?.as_slice() {
            item["detail"] = command["command"].clone();
        }
    }
    if wire::is_expired(&item) {
        return Ok(json!({ "item": null }));
    }
    let item = wire::detail(item);
    let written = wire::write_item(&item)
        .map_err(|reason| ReadError::Document(format!("item {id}: {reason}")))?;
    Ok(json!({ "item": written }))
}

fn named(connection: &Connection, query: &str, ids: &Value) -> Result<Vec<Object>, ReadError> {
    let ids: Vec<&Value> = ids.as_array().into_iter().flatten().collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = with_placeholders(&store::query(query).sql, ids.len());
    Ok(crate::shell::rows(connection, &sql, &ids)?)
}

/// `orchestration.getThreadTitles`.
pub fn titles(connection: &Connection, ids: &Value) -> Result<Value, ReadError> {
    let rows = named(connection, "titles", ids)?;
    let titles = rows
        .iter()
        .map(|row| (text(&row["thread_id"]).to_owned(), row["title"].clone()));
    Ok(Value::Object(titles.collect()))
}

/// `orchestration.getThreadLinkMetadata`.
pub fn link_metadata(connection: &Connection, ids: &Value) -> Result<Value, ReadError> {
    let rows = named(connection, "linkMetadata", ids)?;
    let links = rows.iter().map(|row| {
        let link = json!({ "title": row["title"], "projectId": row["project_id"] });
        (text(&row["thread_id"]).to_owned(), link)
    });
    Ok(Value::Object(links.collect()))
}

/// `orchestration.getThreadProjection`: the newest part of a thread, or only
/// the records asked for.
pub fn projection(connection: &Connection, payload: &Value) -> Result<Value, ThreadError> {
    let thread = text(&payload["threadId"]);
    let prune_messages = payload["acceptPrunedOffWindowMessages"] == true;
    let omit_files = payload["omitCheckpointFiles"] == true;
    let fields = payload["fields"].as_array();
    let asks = |name: &str| fields.is_some_and(|fields| fields.iter().any(|field| field == name));
    let slice = |projection: &mut Projection| {
        projection.records.retain(|name, _| asks(name));
        if let (Some(wanted), Some(subagents)) = (
            payload["subagentId"].as_str(),
            projection.records.get_mut("subagents"),
        ) {
            subagents.retain(|subagent| subagent["id"] == wanted);
        }
        if !asks("turnItems") {
            projection.turn_items.clear();
        }
        projection.visible.clear();
    };
    // Messages and items are read only through the window, which bounds them.
    if let Some(fields) = fields.filter(|_| !asks("turnItems") && !asks("messages")) {
        let names = fields.iter().filter_map(Value::as_str);
        let subagent = payload["subagentId"].as_str();
        let mut records = store::records(connection, thread, names, subagent)?;
        slice(&mut records);
        if omit_files {
            records.omit_files();
        }
        records.project();
        return Ok(records.encode()?);
    }
    let window = Window {
        row_limit: RULES.snapshot_row_limit,
        prune_messages,
        ..Window::default()
    };
    let mut read = store::snapshot_window(connection, thread, &window, false)?;
    read.projection.project();
    if omit_files {
        read.projection.omit_files();
    }
    let mut bounded = bounded::bound(read, prune_messages).projection;
    if fields.is_some() {
        slice(&mut bounded);
    }
    Ok(bounded.encode()?)
}
