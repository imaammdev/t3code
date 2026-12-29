//! What a thread's stream sends after its opening, in the forms its client
//! asked for. One encoder sees every item in order, the opening's included.

use std::collections::HashMap;

use serde_json::Value;

use super::bounded::Bodies;
use super::deltas::Deltas;
use super::memory::Memory;
use super::store::text;
use super::wire;
use crate::events::limits;
use crate::shell::ReadError;

/// Records the client holds, whose bodies an item need not repeat.
struct Bodied {
    messages: Memory<Value>,
    checkpoints: Memory<Value>,
    subagents: Memory<Value>,
}

/// Only the fields an item can repeat.
fn part(record: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .map(|field| ((*field).to_owned(), record[*field].clone()))
        .collect()
}

impl Bodied {
    fn new() -> Self {
        let memory = || Memory::new(limits().body_memory);
        Self {
            messages: memory(),
            checkpoints: memory(),
            subagents: memory(),
        }
    }

    fn keep(&mut self, list: &str, record: &Value) {
        let (memory, fields): (_, &[&str]) = match list {
            "messages" => (&mut self.messages, &["text"]),
            "checkpoints" => (&mut self.checkpoints, &["files"]),
            _ => (&mut self.subagents, &["prompt", "result"]),
        };
        memory.keep(text(&record["id"]), part(record, fields));
    }

    fn encode(&mut self, item: &mut Value) -> Result<(), String> {
        if item["kind"] == "text-delta" {
            if item["target"] == "message" {
                let id = text(&item["id"]);
                let grown = self
                    .messages
                    .get(id)
                    .map(|held| text(&held["text"]))
                    .filter(|held| item["offset"] == super::text::units(held))
                    .map(|held| format!("{held}{}", text(&item["chunk"])));
                match grown {
                    Some(grown) => self.messages.keep(id, serde_json::json!({ "text": grown })),
                    None => self.messages.drop(id),
                }
            }
            return Ok(());
        }
        let payload = &item["event"]["payload"];
        match text(&item["event"]["type"]) {
            "message.updated" => self.keep("messages", payload),
            "checkpoint.captured" => self.keep("checkpoints", payload),
            "subagent.updated" => {
                let blanked = self.subagents.get(text(&payload["id"])).and_then(|held| {
                    let mut blanked = payload.clone();
                    let mut repeats = false;
                    for (key, empty, mark) in [
                        ("prompt", Value::from(""), "promptOmitted"),
                        ("result", Value::Null, "resultOmitted"),
                    ] {
                        if payload[key] != empty && held[key] == payload[key] {
                            blanked[key] = empty;
                            blanked[mark] = true.into();
                            repeats = true;
                        }
                    }
                    repeats.then_some(blanked)
                });
                self.keep("subagents", payload);
                if let Some(blanked) = blanked {
                    item["event"]["payload"] = super::write("subagents", &blanked)?;
                }
            }
            "turn-item.updated" => {
                let index = |memory: &'_ Memory<Value>| -> HashMap<String, Value> {
                    let kept = memory.iter();
                    kept.map(|(id, record)| (id.to_owned(), record.clone()))
                        .collect()
                };
                // Only the kinds that repeat a record need the lookup.
                let blanked = match text(&payload["type"]) {
                    "user_message" | "assistant_message" => index(&self.messages),
                    "checkpoint" => index(&self.checkpoints),
                    "subagent" => index(&self.subagents),
                    _ => return Ok(()),
                };
                let held: HashMap<&str, &Value> = blanked
                    .iter()
                    .map(|(id, record)| (id.as_str(), record))
                    .collect();
                let bodies = Bodies {
                    messages: &held,
                    checkpoints: &held,
                    subagents: &held,
                };
                if let Some(blanked) = bodies.without_repeats(payload) {
                    item["event"]["payload"] = wire::write_item(&blanked)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn compact(item: &mut Value) -> Result<(), String> {
    let kind = text(&item["event"]["type"]);
    let is_item = kind == "turn-item.updated";
    if !is_item && kind != "subagent.updated" {
        return Ok(());
    }
    let mut payload = item["event"]["payload"].take();
    item["event"]["payload"] = if is_item {
        wire::compact_item(&mut payload);
        wire::write_item(&payload)?
    } else {
        wire::compact_subagent(&mut payload);
        super::write("subagents", &payload)?
    };
    Ok(())
}

pub(crate) struct Encoder {
    deltas: Option<Deltas>,
    compacts: bool,
    bodies: Option<Bodied>,
}

impl Encoder {
    pub fn new(payload: &Value) -> Self {
        let accepts = |flag: &str| payload[flag] == true;
        Self {
            deltas: accepts("acceptTextDeltas").then(Deltas::new),
            compacts: accepts("acceptCompactItemBodies"),
            bodies: accepts("acceptDedupedBodies").then(Bodied::new),
        }
    }

    /// Starts from the snapshot a client was sent, before its ids are shortened.
    pub fn seed(&mut self, projection: &Value, omits_shown: bool) {
        if let Some(deltas) = &mut self.deltas {
            deltas.seed(projection, omits_shown);
        }
        if let Some(bodies) = &mut self.bodies {
            for list in ["messages", "checkpoints", "subagents"] {
                let records = projection[list].as_array().map_or(&[][..], Vec::as_slice);
                let newest = records.len().saturating_sub(limits().body_memory);
                for record in &records[newest..] {
                    bodies.keep(list, record);
                }
            }
        }
    }

    pub fn encode(&mut self, items: Vec<Value>) -> Result<Vec<Value>, ReadError> {
        let mut items = match &mut self.deltas {
            Some(deltas) => deltas.encode(items),
            None => items,
        };
        for item in &mut items {
            let encoded = match self.compacts {
                true => compact(item),
                false => Ok(()),
            };
            encoded
                .and_then(|()| {
                    self.bodies
                        .as_mut()
                        .map_or(Ok(()), |bodies| bodies.encode(item))
                })
                .map_err(ReadError::Document)?;
        }
        Ok(items)
    }
}
