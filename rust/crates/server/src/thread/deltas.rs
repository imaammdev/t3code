//! Sends the text a reply grew by instead of all of it again, to a client that
//! can add it to what it holds.

use serde_json::{Value, json};

use super::memory::Memory;
use super::store::text;
use super::text::units;
use crate::events::limits;

/// The records a client holds that are still being written.
pub(crate) struct Deltas {
    messages: Memory<Value>,
    items: Memory<Value>,
    plans: Memory<Value>,
}

/// How a record grew.
struct Growth {
    offset: usize,
    chunk: String,
    done: bool,
}

fn is_prose(item: &Value) -> bool {
    matches!(
        text(&item["type"]),
        "assistant_message" | "reasoning" | "proposed_plan"
    )
}

fn is_open_plan(plan: &Value) -> bool {
    plan["kind"] == "proposed_plan" && (plan["status"] == "draft" || plan["status"] == "active")
}

fn is_growing(item: &Value) -> bool {
    is_prose(item) && item["streaming"] == true && item["status"] == "running"
}

fn text_field(item: &Value) -> &'static str {
    match item["type"] == "proposed_plan" {
        true => "markdown",
        false => "text",
    }
}

/// Whether two records agree on everything but the fields named.
fn agree_except(left: &Value, right: &Value, fields: &[&str]) -> bool {
    let (Some(left), Some(right)) = (left.as_object(), right.as_object()) else {
        return false;
    };
    left.len() == right.len()
        && left.iter().all(|(key, value)| {
            fields.contains(&key.as_str()) || right.get(key).is_some_and(|other| other == value)
        })
        && right
            .keys()
            .all(|key| fields.contains(&key.as_str()) || left.contains_key(key))
}

fn grown(previous: &Value, next: &Value, field: &str, done: bool) -> Option<Growth> {
    let held = text(&previous[field]);
    let chunk = text(&next[field]).strip_prefix(held)?;
    Some(Growth {
        offset: units(held),
        chunk: chunk.to_owned(),
        done,
    })
}

fn message_growth(previous: Option<&Value>, next: &Value) -> Option<Growth> {
    let previous = previous?;
    (previous["streaming"] == true
        && agree_except(previous, next, &["text", "updatedAt", "streaming"]))
    .then(|| grown(previous, next, "text", next["streaming"] != true))?
}

fn item_growth(previous: Option<&Value>, next: &Value) -> Option<Growth> {
    let previous = previous?;
    if !is_growing(previous)
        || !is_prose(next)
        || previous["type"] != next["type"]
        || (next["type"] == "assistant_message" && next["textOmitted"] == true)
    {
        return None;
    }
    let done = next["streaming"] != true;
    let fits = match done {
        true => next["status"] == "completed" && next["completedAt"] == next["updatedAt"],
        false => next["status"] == "running" && next["completedAt"] == previous["completedAt"],
    };
    let field = text_field(next);
    let settles = [field, "updatedAt", "streaming", "status", "completedAt"];
    (fits && agree_except(previous, next, &settles)).then(|| grown(previous, next, field, done))?
}

fn plan_growth(previous: Option<&Value>, next: &Value) -> Option<Growth> {
    let previous = previous?;
    (is_open_plan(next) && agree_except(previous, next, &["markdown"]))
        .then(|| grown(previous, next, "markdown", false))?
}

/// The item that shows a message or a plan again, when it is the next event.
fn mirror<'a>(item: &Value, next: Option<&'a Value>, kind: &str, key: &str) -> Option<&'a Value> {
    let next = next.filter(|next| next["kind"] == "event")?;
    let (event, after) = (&item["event"], &next["event"]);
    let payload = &after["payload"];
    (after["type"] == "turn-item.updated"
        && after["threadId"] == event["threadId"]
        && next["sequence"].as_i64() >= item["sequence"].as_i64()
        && payload["type"] == kind
        && payload[key] == event["payload"]["id"])
        .then_some(next)
}

impl Deltas {
    pub fn new() -> Self {
        let memory = || Memory::new(limits().delta_memory);
        Self {
            messages: memory(),
            items: memory(),
            plans: memory(),
        }
    }

    fn clear(&mut self) {
        self.messages.clear();
        self.items.clear();
        self.plans.clear();
    }

    /// Starts from the records of a snapshot, before its ids are shortened.
    pub fn seed(&mut self, projection: &Value, omits_shown: bool) {
        self.clear();
        let list = |name: &str| projection[name].as_array().into_iter().flatten();
        for message in list("messages").filter(|message| message["streaming"] == true) {
            self.messages.keep(text(&message["id"]), message.clone());
        }
        for plan in list("plans").filter(|plan| is_open_plan(plan)) {
            self.plans.keep(text(&plan["id"]), plan.clone());
        }
        let shown = list("visibleTurnItems")
            .filter(|row| {
                omits_shown
                    && (row["visibility"] == "local"
                        || row["sourceThreadId"] == projection["thread"]["id"])
            })
            .map(|row| &row["item"]);
        for item in list("turnItems")
            .chain(shown)
            .filter(|item| is_growing(item))
        {
            let mut item = item.clone();
            if item["type"] == "assistant_message" && item["textOmitted"] == true {
                let Some(message) =
                    list("messages").find(|message| message["id"] == item["messageId"])
                else {
                    continue;
                };
                item["text"] = message["text"].clone();
                if let Some(fields) = item.as_object_mut() {
                    fields.shift_remove("textOmitted");
                }
            }
            let id = text(&item["id"]).to_owned();
            self.items.keep(&id, item);
        }
    }

    fn record_message(&mut self, message: &Value) {
        let id = text(&message["id"]);
        match message["streaming"] == true {
            true => self.messages.keep(id, message.clone()),
            false => self.messages.drop(id),
        }
    }

    fn record_item(&mut self, item: &Value) {
        let id = text(&item["id"]);
        let is_blanked = item["type"] == "assistant_message" && item["textOmitted"] == true;
        match is_growing(item) && !is_blanked {
            true => self.items.keep(id, item.clone()),
            false => self.items.drop(id),
        }
    }

    fn record_plan(&mut self, plan: &Value) {
        let id = text(&plan["id"]);
        match is_open_plan(plan) {
            true => self.plans.keep(id, plan.clone()),
            false => self.plans.drop(id),
        }
    }

    fn growth_of(&self, item: &Value) -> Option<Growth> {
        let payload = &item["event"]["payload"];
        item_growth(self.items.get(text(&payload["id"])), payload)
    }

    /// Replaces the updates that only add text.
    pub fn encode(&mut self, items: Vec<Value>) -> Vec<Value> {
        let mut sent = Vec::with_capacity(items.len());
        let mut at = 0;
        while at < items.len() {
            let item = &items[at];
            at += 1;
            let event = &item["event"];
            let payload = &event["payload"];
            let id = text(&payload["id"]);
            let (target, growth, mirrored) = match text(&event["type"]) {
                "message.updated" => (
                    "message",
                    message_growth(self.messages.get(id), payload),
                    mirror(item, items.get(at), "assistant_message", "messageId"),
                ),
                "plan.updated" => (
                    "plan",
                    plan_growth(self.plans.get(id), payload),
                    mirror(item, items.get(at), "proposed_plan", "planId"),
                ),
                "turn-item.updated" => ("turn-item", self.growth_of(item), None),
                kind => {
                    if kind == "thread.deleted" {
                        self.clear();
                    }
                    sent.push(item.clone());
                    continue;
                }
            };
            let mirrored = growth.as_ref().zip(mirrored).filter(|(growth, mirrored)| {
                self.growth_of(mirrored).is_some_and(|same| {
                    same.offset == growth.offset
                        && same.chunk == growth.chunk
                        && same.done == growth.done
                })
            });
            let mirrored = mirrored.map(|(_, mirrored)| mirrored);
            match target {
                "message" => self.record_message(payload),
                "plan" => self.record_plan(payload),
                _ => self.record_item(payload),
            }
            let Some(growth) = growth else {
                sent.push(item.clone());
                continue;
            };
            let mut delta = json!({
                "kind": "text-delta",
                "sequence": mirrored.unwrap_or(item)["sequence"],
                "target": target,
                "id": id,
            });
            if let Some(mirrored) = mirrored {
                self.record_item(&mirrored["event"]["payload"]);
                delta["mirrorItemId"] = mirrored["event"]["payload"]["id"].clone();
                at += 1;
            }
            let occurred = &mirrored.unwrap_or(item)["event"]["occurredAt"];
            delta["offset"] = growth.offset.into();
            delta["chunk"] = growth.chunk.into();
            delta["occurredAt"] = occurred.clone();
            // A plan has no such time of its own.
            let updated = match target {
                "plan" => occurred,
                _ => &payload["updatedAt"],
            };
            if updated != occurred {
                delta["updatedAt"] = updated.clone();
            }
            if let Some(mirrored) = mirrored
                && mirrored["event"]["payload"]["updatedAt"] != *updated
            {
                delta["mirrorUpdatedAt"] = mirrored["event"]["payload"]["updatedAt"].clone();
            }
            if growth.done {
                delta["done"] = true.into();
            }
            sent.push(delta);
        }
        sent
    }
}
